//! Grouping: who the faces nobody was sure about belong to.
//!
//! The vision stage assigns a face only when its known neighbors agree
//! (vision::decide). Everything else waits here, unassigned. Every few
//! minutes, when new faces arrived:
//!
//!   1. each waiting face is compared with every known face, the very faces
//!      the vision stage compares with (vision::known_faces_sql), and
//!      assigned the same way: by now there may be more to compare with than
//!      when it was found. All of them, not a sample: a sample of each
//!      person's largest, surest faces was all recent photos (higher
//!      resolution, wider faces), and a childhood face, which reaches its
//!      person only through their faces of the years in between, found none
//!      of those and was gathered into a second, unnamed person
//!   2. the faces still waiting are linked to each other where they are
//!      mutually among each other's ten closest and similar enough to be one
//!      person; every linked group of at least three becomes a new
//!      (unnamed) person, for the owner to name
//!
//! The same for animals, per species. Nothing here ever moves a face that
//! already has a person.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use atlas_core::vector::dot;
use pgvector::Vector;

use crate::Worker;
use crate::vision::{
    self, ASSIGN_ANIMAL, ASSIGN_FACE, ASSIGN_MARGIN, ASSIGN_POOR_FACE, ASSIGN_SMALL_FACE,
    MIN_CLARITY_ASSIGN, MIN_CLARITY_GROUP, MIN_SCORE_GROUP, MIN_WIDTH_GROUP, MODEL, SMALL_FACE,
};

const EVERY: Duration = Duration::from_secs(5 * 60);
const NEIGHBORS: usize = 10;
/// Two waiting faces this similar may be one person ...
const LINK_FACE: f32 = 0.45;
const LINK_ANIMAL: f32 = 0.55;
/// A new group of faces must hold together: its faces at least this alike
/// to their mean on average. Every named person does (lowest 0.47,
/// 2026-11-08); groups chained from cartoons, skulls and motion blur did
/// not (0.30 to 0.38).
const MIN_COHESION: f32 = 0.45;
/// ... and this many linked make one.
const MIN_GROUP: usize = 3;

#[derive(Default, PartialEq, Eq, Clone, Copy)]
struct Watermark {
    max_face_id: i64,
    named_persons: i64,
    merged_persons: i64,
    hidden_persons: i64,
    unassigned_faces: i64,
}

pub async fn run(worker: Arc<Worker>) {
    let mut last_seen = Watermark::default();
    loop {
        tokio::time::sleep(EVERY).await;
        let current = match watermark(&worker).await {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("grouping: {e:#}");
                continue;
            }
        };
        if current == last_seen {
            continue;
        }
        match pass(&worker).await {
            Ok((assigned, created)) => {
                last_seen = watermark(&worker).await.unwrap_or(current);
                if assigned + created > 0 {
                    tracing::info!(
                        "grouping: {assigned} faces assigned, {created} new people and pets"
                    );
                }
            }
            Err(e) => tracing::warn!("grouping: {e:#}"),
        }
    }
}

const WATERMARK_SQL: &str = "WITH p AS (
    SELECT count(*) FILTER (WHERE display_name IS NOT NULL AND merged_into IS NULL) AS named,
           count(*) FILTER (WHERE merged_into IS NOT NULL) AS merged,
           count(*) FILTER (WHERE hidden) AS hidden
    FROM persons
)
SELECT (SELECT coalesce(max(id), 0) FROM faces),
       p.named,
       p.merged,
       p.hidden,
       (SELECT count(*) FROM faces WHERE person_id IS NULL)
FROM p";

async fn watermark(worker: &Worker) -> Result<Watermark> {
    let c = worker.pool.get().await?;
    let row = c.query_one(WATERMARK_SQL, &[]).await?;
    Ok(Watermark {
        max_face_id: row.get(0),
        named_persons: row.get(1),
        merged_persons: row.get(2),
        hidden_persons: row.get(3),
        unassigned_faces: row.get(4),
    })
}

struct Item {
    id: i64,
    vector: Vec<f32>,
    width: f32,
    /// clear and sure enough to found a new person
    founder: bool,
    /// people it must never join (faces.vetoed)
    vetoed: Vec<i64>,
}

/// One pass over people and every species; (faces assigned, people made).
pub async fn pass(worker: &Worker) -> Result<(usize, usize)> {
    let (mut assigned, mut created) = (0, 0);
    let c = worker.pool.get().await?;
    let kinds: Vec<String> = c
        .query(
            "SELECT DISTINCT kind FROM faces WHERE person_id IS NULL",
            &[],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    drop(c);
    for kind in kinds {
        let (a, n) = group_kind(worker, &kind).await?;
        assigned += a;
        created += n;
    }
    Ok((assigned, created))
}

async fn group_kind(worker: &Worker, kind: &str) -> Result<(usize, usize)> {
    let face = kind == "person";
    let column = if face { "embedding" } else { "look" };
    // faces: the current recognizer's, clear enough to be named at all
    let model_filter = if face {
        format!("AND f.model = '{MODEL}' AND coalesce(f.clarity, 0) >= {MIN_CLARITY_ASSIGN}")
    } else {
        String::new()
    };
    let c = worker.pool.get().await?;
    // every known face: for people the vision stage's own candidates
    let known_rows = if face {
        c.query(
            &format!(
                "SELECT f.person_id, f.embedding, {} FROM faces f
                 JOIN persons p ON p.id = f.person_id
                 WHERE {} AND f.embedding IS NOT NULL",
                vision::named_clear_sql(),
                vision::known_faces_sql()
            ),
            &[],
        )
        .await?
    } else {
        c.query(
            "SELECT f.person_id, f.look, false FROM faces f
             JOIN persons p ON p.id = f.person_id AND p.merged_into IS NULL
             -- a dog never joins a cat
             WHERE f.kind = $1 AND p.kind = $1 AND f.look IS NOT NULL",
            &[&kind],
        )
        .await?
    };
    let known: Vec<(i64, Vec<f32>)> = known_rows
        .iter()
        .map(|r| (r.get(0), r.get::<_, Vector>(1).to_vec()))
        .collect();
    // faces that are no founders only join someone named, judged against
    // their clear faces (vision::founder)
    let named: Vec<(i64, Vec<f32>)> = known_rows
        .iter()
        .filter(|r| r.get::<_, bool>(2))
        .map(|r| (r.get(0), r.get::<_, Vector>(1).to_vec()))
        .collect();
    let waiting: Vec<Item> = c
        .query(
            &format!(
                "SELECT f.id, f.{column}, coalesce(f.width_px, 0),
                        coalesce(f.clarity, 99) >= {MIN_CLARITY_GROUP} AND coalesce(f.quality, 0) >= {MIN_SCORE_GROUP}
                          AND coalesce(f.width_px, 0) >= {MIN_WIDTH_GROUP},
                        f.vetoed
                 FROM faces f
                 WHERE f.kind = $1 AND f.person_id IS NULL AND f.{column} IS NOT NULL {model_filter}"
            ),
            &[&kind],
        )
        .await?
        .iter()
        .map(|r| Item { id: r.get(0), vector: r.get::<_, Vector>(1).to_vec(), width: r.get(2), founder: r.get(3), vetoed: r.get(4) })
        .collect();
    // Release the DB connection before CPU-bound clustering so the pool and
    // Tokio worker threads stay free.
    drop(c);
    if waiting.is_empty() {
        return Ok((0, 0));
    }

    let (assignments, assigned, new_groups) = tokio::task::spawn_blocking(move || {
        // 1. by now someone may be recognizable
        let decisions: Vec<Option<i64>> = {
            let (known, named) = (&known, &named);
            parallel_map(&waiting, |item| {
                let candidates = if face && !item.founder { named } else { known };
                let mut neighbors: Vec<(i64, f32)> = candidates
                    .iter()
                    .filter(|(p, _)| !item.vetoed.contains(p))
                    .map(|(p, v)| (*p, dot(&item.vector, v)))
                    .collect();
                let k = neighbors.len().min(40);
                if k == 0 {
                    return None;
                }
                neighbors.select_nth_unstable_by(k - 1, |a, b| b.1.total_cmp(&a.1));
                neighbors.truncate(k);
                let threshold = if !face {
                    ASSIGN_ANIMAL
                } else if !item.founder {
                    ASSIGN_POOR_FACE
                } else if item.width < SMALL_FACE {
                    ASSIGN_SMALL_FACE
                } else {
                    ASSIGN_FACE
                };
                vision::decide(&neighbors, threshold, ASSIGN_MARGIN)
            })
        };
        let mut assignments: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut rest = Vec::new();
        for (item, decision) in waiting.into_iter().zip(decisions) {
            match decision {
                Some(person) => assignments.entry(person).or_default().push(item.id),
                None => rest.push(item),
            }
        }
        let assigned: usize = assignments.values().map(Vec::len).sum();

        // 2. the rest among themselves: only faces clear enough found someone
        let link = if face { LINK_FACE } else { LINK_ANIMAL };
        rest.retain(|item| !face || item.founder);
        let new_groups: Vec<Vec<i64>> = gather(&rest, link)
            .into_iter()
            .filter(|g| !face || cohesion(&rest, g) >= MIN_COHESION)
            .map(|g| g.into_iter().map(|i| rest[i].id).collect())
            .collect();
        (assignments, assigned, new_groups)
    })
    .await?;

    if assignments.is_empty() && new_groups.is_empty() {
        return Ok((0, 0));
    }

    let mut c = worker.pool.get().await?;
    let tx = c.transaction().await?;
    let mut touched: Vec<i64> = Vec::new();
    for (person, faces) in &assignments {
        attach(&tx, *person, faces).await?;
        touched.push(*person);
    }
    for faces in &new_groups {
        let person: i64 = tx
            .query_one(
                "INSERT INTO persons (kind) VALUES ($1) RETURNING id",
                &[&kind],
            )
            .await?
            .get(0);
        attach(&tx, person, faces).await?;
        touched.push(person);
    }
    vision::refresh_people(&tx, &touched).await?;
    tx.commit().await?;
    Ok((assigned, new_groups.len()))
}

/// Faces go to a person: their rows, the graph, a cover if there is none.
async fn attach(tx: &tokio_postgres::Transaction<'_>, person: i64, faces: &[i64]) -> Result<()> {
    // Guard against concurrent merge while clustering ran off-connection.
    let target = tx
        .query_opt(
            "SELECT merged_into FROM persons WHERE id = $1 FOR SHARE",
            &[&person],
        )
        .await?;
    let Some(row) = target else {
        return Ok(());
    };
    if row.get::<_, Option<i64>>(0).is_some() {
        return Ok(());
    }
    tx.execute(
        "UPDATE faces SET person_id = $1
         WHERE id = ANY($2) AND person_id IS NULL AND NOT ($1 = ANY(vetoed))",
        &[&person, &faces],
    )
    .await?;
    tx.execute(
        "INSERT INTO edges (src_type, src_id, rel, dst_type, dst_id, confidence)
         SELECT DISTINCT 'asset', asset_id, 'depicts', 'person', $1::text, 1.0
         FROM faces WHERE id = ANY($2) AND person_id = $3
         ON CONFLICT DO NOTHING",
        &[&person.to_string(), &faces, &person],
    )
    .await?;
    tx.execute(
        "UPDATE persons SET cover_face_id = (
             SELECT id FROM faces
             WHERE id = ANY($2) AND person_id = $1
             ORDER BY quality * width_px DESC NULLS LAST LIMIT 1)
         WHERE id = $1 AND cover_face_id IS NULL",
        &[&person, &faces],
    )
    .await?;
    Ok(())
}

/// Groups (indices into `items`) of at least [`MIN_GROUP`] linked by mutual
/// closeness: a and b are linked when each is among the other's ten closest
/// and they are at least `link` alike. Mutual links keep a chain of
/// look-alikes from joining two people through a third.
fn gather(items: &[Item], link: f32) -> Vec<Vec<usize>> {
    let n = items.len();
    if n < MIN_GROUP {
        return Vec::new();
    }
    let indices: Vec<usize> = (0..n).collect();
    let closest: Vec<Vec<usize>> = parallel_map(&indices, |&i| {
        let mut sims: Vec<(usize, f32)> = (0..n)
            .filter(|&j| j != i)
            .map(|j| (j, dot(&items[i].vector, &items[j].vector)))
            .filter(|&(_, s)| s >= link)
            .collect();
        sims.sort_by(|a, b| b.1.total_cmp(&a.1));
        sims.truncate(NEIGHBORS);
        sims.into_iter().map(|(j, _)| j).collect()
    });
    let mut parent: Vec<usize> = (0..n).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..n {
        for &j in &closest[i] {
            if closest[j].contains(&i) {
                let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                if a != b {
                    parent[a] = b;
                }
            }
        }
    }
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        let r = root(&mut parent, i);
        groups.entry(r).or_default().push(i);
    }
    let mut out: Vec<Vec<usize>> = groups
        .into_values()
        .filter(|g| g.len() >= MIN_GROUP)
        .collect();
    out.sort_by_key(|g| std::cmp::Reverse(g.len()));
    out
}

/// How alike a group's vectors are to their mean, on average.
fn cohesion(items: &[Item], group: &[usize]) -> f32 {
    let dim = items[group[0]].vector.len();
    let mut mean = vec![0f32; dim];
    for &i in group {
        for (m, v) in mean.iter_mut().zip(&items[i].vector) {
            *m += v;
        }
    }
    let norm = mean.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    mean.iter_mut().for_each(|x| *x /= norm);
    group
        .iter()
        .map(|&i| dot(&items[i].vector, &mean))
        .sum::<f32>()
        / group.len() as f32
}

/// `f` over `items` on every core, results in order.
fn parallel_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let chunk = items.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let f = &f;
        let handles: Vec<_> = items
            .chunks(chunk)
            .map(|part| scope.spawn(move || part.iter().map(f).collect::<Vec<R>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("grouping worker panicked"))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cohesion_tells_one_face_from_a_chain() {
        let item = |v: Vec<f32>| Item {
            id: 0,
            vector: v,
            width: 50.0,
            founder: true,
            vetoed: Vec::new(),
        };
        let same = vec![item(unit(0.0)), item(unit(0.1)), item(unit(0.2))];
        assert!(cohesion(&same, &[0, 1, 2]) > 0.95);
        let spread = vec![item(unit(0.0)), item(unit(2.0)), item(unit(4.0))];
        assert!(cohesion(&spread, &[0, 1, 2]) < MIN_COHESION);
    }

    fn unit(angle: f32) -> Vec<f32> {
        vec![angle.cos(), angle.sin()]
    }

    #[test]
    fn mutual_neighbors_form_groups_of_three_or_more() {
        // three close together, two others close together, one alone
        let items: Vec<Item> = [0.0, 0.05, 0.1, 2.0, 2.05, 4.0]
            .iter()
            .enumerate()
            .map(|(i, &a)| Item {
                id: i as i64,
                vector: unit(a),
                width: 50.0,
                founder: true,
                vetoed: Vec::new(),
            })
            .collect();
        let groups = gather(&items, 0.9);
        assert_eq!(groups.len(), 1);
        let mut g = groups[0].clone();
        g.sort();
        assert_eq!(g, vec![0, 1, 2]);
    }

    #[test]
    fn watermark_sql_scans_persons_once() {
        assert_eq!(WATERMARK_SQL.matches("FROM persons").count(), 1);
        assert_eq!(WATERMARK_SQL.matches("FILTER (WHERE ").count(), 3);
    }
}
