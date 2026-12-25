//! The hourly upkeep of people.

use std::collections::HashMap;
use std::path::Path;

use crate::photos::VISIBLE;
use crate::{ApiError, ApiResult, App};

fn has_crop(faces_dir: &Path, id: i64) -> bool {
    faces_dir.join(format!("{id}.webp")).is_file()
}

/// Returns `(person_id, current_cover)` for every person whose cover is
/// missing, hidden, or has no crop file on disk.
fn find_needing_cover(
    faces_dir: &Path,
    people: &[(i64, Option<i64>, bool)],
) -> Vec<(i64, Option<i64>)> {
    people
        .iter()
        .filter_map(|&(person, cover, visible)| {
            if visible && cover.is_some_and(|id| has_crop(faces_dir, id)) {
                None
            } else {
                Some((person, cover))
            }
        })
        .collect()
}

/// Picks the first candidate face with an existing crop file on disk for each
/// person in `needing_cover`, skipping no-ops where the chosen face is already
/// the person's current cover (and leaving people with no existing crop file
/// untouched). `candidates` must be ordered best-first per person.
fn pick_cover_updates(
    faces_dir: &Path,
    needing_cover: &[(i64, Option<i64>)],
    candidates: &[(i64, i64)],
) -> (Vec<i64>, Vec<i64>) {
    let mut current_covers: HashMap<i64, Option<i64>> = needing_cover.iter().copied().collect();
    let mut update_ids = Vec::new();
    let mut update_faces = Vec::new();
    for &(person, face) in candidates {
        let Some(&old_cover) = current_covers.get(&person) else {
            continue;
        };
        if has_crop(faces_dir, face) {
            current_covers.remove(&person);
            if Some(face) != old_cover {
                update_ids.push(person);
                update_faces.push(face);
            }
        }
    }
    (update_ids, update_faces)
}

/// Keeps every person showable, run hourly: unnamed people left without
/// faces are removed (a named person is never removed: their name is the
/// owner's work, and a re-run of the vision stage may leave them without
/// faces for a moment), and a person whose cover is missing, hidden (archived, locked,
/// trashed) or has no crop on disk gets their best visible face instead.
/// A cover the owner chose stays while it is visible. Returns (removed,
/// covers set).
pub async fn tidy(app: &App) -> ApiResult<(u64, usize)> {
    let c = app.pool.get().await?;
    let removed = c
        .execute(
            "DELETE FROM persons p
             WHERE p.merged_into IS NULL
               AND p.display_name IS NULL
               AND NOT EXISTS (SELECT 1 FROM faces WHERE person_id = p.id)
               AND NOT EXISTS (SELECT 1 FROM persons m WHERE m.merged_into = p.id)
               AND NOT EXISTS (SELECT 1 FROM edges WHERE dst_type = 'person' AND dst_id = p.id::text)",
            &[],
        )
        .await?;
    let rows = c
        .query(
            &format!(
                "SELECT p.id, p.cover_face_id,
                        EXISTS (SELECT 1 FROM faces f JOIN assets ON assets.id = f.asset_id
                                WHERE f.id = p.cover_face_id AND {VISIBLE})
                 FROM persons p
                 WHERE p.merged_into IS NULL"
            ),
            &[],
        )
        .await?;
    let people: Vec<(i64, Option<i64>, bool)> = rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();

    let faces = app.cfg.faces_dir();
    let faces_for_check = faces.clone();
    let needing_cover =
        tokio::task::spawn_blocking(move || find_needing_cover(&faces_for_check, &people))
            .await
            .map_err(|e| ApiError::Internal(anyhow::anyhow!("people tidy cover check: {e}")))?;
    if needing_cover.is_empty() {
        return Ok((removed, 0));
    }

    let person_ids: Vec<i64> = needing_cover.iter().map(|&(id, _)| id).collect();
    // the sharpest, largest faces first
    let candidate_rows = c
        .query(
            &format!(
                "SELECT person_id, id FROM (
                     SELECT f.person_id, f.id,
                            ROW_NUMBER() OVER (
                                PARTITION BY f.person_id
                                ORDER BY coalesce(f.quality, 0) * (f.bbox[3] - f.bbox[1]) * (f.bbox[4] - f.bbox[2]) DESC NULLS LAST
                            ) AS rn
                     FROM faces f
                     JOIN assets ON assets.id = f.asset_id
                     WHERE f.person_id = ANY($1) AND {VISIBLE}
                 ) ranked
                 WHERE rn <= 20
                 ORDER BY person_id, rn"
            ),
            &[&person_ids],
        )
        .await?;
    let candidates: Vec<(i64, i64)> = candidate_rows
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    let (update_ids, update_faces) = tokio::task::spawn_blocking(move || {
        pick_cover_updates(&faces, &needing_cover, &candidates)
    })
    .await
    .map_err(|e| ApiError::Internal(anyhow::anyhow!("people tidy cover pick: {e}")))?;
    if update_ids.is_empty() {
        return Ok((removed, 0));
    }

    let set = c
        .execute(
            "UPDATE persons
             SET cover_face_id = u.face_id
             FROM unnest($1::bigint[], $2::bigint[]) AS u(id, face_id)
             WHERE persons.id = u.id",
            &[&update_ids, &update_faces],
        )
        .await?;
    Ok((removed, set as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "atlas-tidy-test-{}-{}-{n}",
                std::process::id(),
                name
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn touch_crop(&self, face_id: i64) {
            std::fs::write(self.0.join(format!("{face_id}.webp")), b"webp").unwrap();
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn find_needing_cover_skips_visible_existing_and_flags_missing_or_hidden() {
        let dir = TestDir::new("needing");
        dir.touch_crop(10);
        dir.touch_crop(30);

        let people = vec![
            (1, Some(10), true),  // visible + crop exists -> keep
            (2, None, true),      // no cover -> needs replacement
            (3, Some(20), true),  // visible + crop missing -> needs replacement
            (4, Some(30), false), // hidden + crop exists -> needs replacement
            (5, None, false),     // hidden + no cover -> needs replacement
        ];

        assert_eq!(
            find_needing_cover(&dir.0, &people),
            vec![(2, None), (3, Some(20)), (4, Some(30)), (5, None)]
        );
    }

    #[test]
    fn pick_cover_updates_selects_first_existing_skips_missing_and_noops() {
        let dir = TestDir::new("pick");
        dir.touch_crop(101);
        dir.touch_crop(102);
        dir.touch_crop(202);
        dir.touch_crop(401);
        dir.touch_crop(402);

        let needing = vec![
            (1, None),      // picks highest-ranked existing crop (101)
            (2, Some(200)), // 201 missing on disk, falls back to 2nd candidate (202)
            (3, Some(300)), // no candidate crops exist on disk -> untouched
            (4, Some(401)), // best existing crop equals old_cover -> no-op
            (5, None),      // zero candidates -> untouched
        ];

        let candidates = vec![
            (1, 101),
            (1, 102),
            (2, 201),
            (2, 202),
            (3, 301),
            (3, 302),
            (4, 401),
            (4, 402),
        ];

        let (ids, faces) = pick_cover_updates(&dir.0, &needing, &candidates);
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(faces, vec![101, 202]);
    }
}
