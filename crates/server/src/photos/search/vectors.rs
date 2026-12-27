//! Every asset embedding in one contiguous block of memory.
//!
//! Semantic search is an exact scan: the query vector against every asset
//! vector, no approximate index and no recall gap. Postgres can do that scan
//! too, but each vector sits out of line in TOAST, so the database spends its
//! time fetching 8 KB per row. Held here as one `n x 2048` matrix the same
//! scan is a few milliseconds and never leaves the CPU cache's happy path.
//!
//! The matrix is loaded once and then follows the table incrementally: rows
//! carry `updated_at`, Postgres announces writes, and a refresh pulls only
//! what is newer than the last load. Deleted assets are dropped by the
//! caller's join against the visible set, so a stale row can never surface.
//!
//! Stills and clips are scored against their own kind, each with its own
//! question (see [`Questions`]): the two sit at different distances from any
//! text (with the previous model clips had 0.28 against 0.17 mean similarity
//! for the same query), and one scale for both put one kind in front of
//! better hits of the other. The scale is robust, median and median absolute
//! deviation, so a concept a fifth of the library shows (selfies) does not
//! widen its own yardstick until none of its photos stands out.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use atlas_core::vector::{dot, normalize};
use chrono::{DateTime, Utc};
use deadpool_postgres::Pool;
use tokio::sync::RwLock;

pub use atlas_core::EMBED_DIM as DIM;

/// Below this many vectors a kind is scored on the scale of the whole
/// library: its own median and spread would be noise.
const MIN_KIND: usize = 50;

/// One asset a search found.
pub struct Hit {
    pub id: String,
    /// cosine similarity to the query's question for its kind
    pub similarity: f32,
    /// robust z-score within its kind: how many spreads it lies above the
    /// kind's median similarity for this query
    pub z: f32,
    /// the z-score the best of its kind reaches by chance alone, and the one
    /// that about two unrelated vectors of its kind still exceed; both grow
    /// with the number of vectors
    pub chance_best: f32,
    pub chance_tail: f32,
}

/// A search as the model embeds it: once as the question for stills and
/// once for clips (unit vectors).
pub struct Questions {
    pub still: Vec<f32>,
    pub clip: Vec<f32>,
}

#[derive(Default)]
struct Matrix {
    ids: Vec<String>,
    /// per row: a clip (true) or a still
    video: Vec<bool>,
    rows: HashMap<String, usize>,
    data: Vec<f32>,
    loaded_until: Option<DateTime<Utc>>,
}

pub struct VectorIndex {
    matrix: RwLock<Matrix>,
    stale: AtomicBool,
}

impl Default for VectorIndex {
    fn default() -> Self {
        VectorIndex {
            matrix: RwLock::default(),
            stale: AtomicBool::new(true),
        }
    }
}

impl VectorIndex {
    /// The embeddings table changed; refresh before the next search.
    pub fn mark_stale(&self) {
        self.stale.store(true, Ordering::SeqCst);
    }

    async fn refresh(&self, pool: &Pool) -> Result<()> {
        if !self.stale.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let since = self.matrix.read().await.loaded_until;
        let loaded = match load_newer(pool, since).await {
            Ok(rows) => rows,
            Err(e) => {
                self.stale.store(true, Ordering::SeqCst);
                return Err(e);
            }
        };
        let mut matrix = self.matrix.write().await;
        let before = matrix.ids.len();
        for (id, video, values, updated_at) in loaded {
            match matrix.rows.get(&id) {
                Some(&at) => matrix.data[at * DIM..(at + 1) * DIM].copy_from_slice(&values),
                None => {
                    let idx = matrix.ids.len();
                    matrix.rows.insert(id.clone(), idx);
                    matrix.ids.push(id);
                    matrix.video.push(video);
                    matrix.data.extend_from_slice(&values);
                }
            }
            matrix.loaded_until = Some(updated_at);
        }
        if matrix.ids.len() != before {
            tracing::info!(
                "vector index: {} assets ({} new) in {:?}",
                matrix.ids.len(),
                matrix.ids.len() - before,
                started.elapsed()
            );
        }
        Ok(())
    }

    /// The `limit` assets that stand out most, best first. Raw similarities
    /// are not comparable across queries (a vague query sits close to
    /// everything) nor across kinds; the z-score says how much an asset
    /// stands out among its kind for this one.
    pub async fn search(
        self: &Arc<Self>,
        pool: &Pool,
        query: Arc<Questions>,
        limit: usize,
    ) -> Result<Vec<Hit>> {
        self.refresh(pool).await?;
        let index = self.clone();
        Ok(tokio::task::spawn_blocking(move || {
            let matrix = index.matrix.blocking_read();
            let scored = matrix.score(&query);
            let limit = limit.min(scored.scores.len());
            if limit == 0 {
                return Vec::new();
            }
            let kind_of = |row: usize| scored.kind(matrix.video[row]);
            let mut ranked: Vec<(usize, f32)> = scored
                .scores
                .iter()
                .enumerate()
                .map(|(row, &s)| (row, kind_of(row).z(s)))
                .collect();
            ranked.select_nth_unstable_by(limit - 1, |a, b| b.1.total_cmp(&a.1));
            ranked.truncate(limit);
            ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
            ranked
                .into_iter()
                .map(|(row, z)| {
                    let kind = kind_of(row);
                    Hit {
                        id: matrix.ids[row].clone(),
                        similarity: scored.scores[row],
                        z,
                        chance_best: chance(kind.n, 0.5),
                        chance_tail: chance(kind.n, 2.0),
                    }
                })
                .collect()
        })
        .await?)
    }

    /// How much each of `ids` stands out for the query (z within its kind,
    /// on the scale of the whole library, so a subset ranks the way the
    /// library would). Assets without a vector are left out.
    pub async fn scores(
        self: &Arc<Self>,
        pool: &Pool,
        query: Arc<Questions>,
        ids: Vec<String>,
    ) -> Result<HashMap<String, f32>> {
        self.refresh(pool).await?;
        let index = self.clone();
        Ok(tokio::task::spawn_blocking(move || {
            let matrix = index.matrix.blocking_read();
            let scored = matrix.score(&query);
            ids.into_iter()
                .filter_map(|id| {
                    let row = *matrix.rows.get(&id)?;
                    Some((id, scored.kind(matrix.video[row]).z(scored.scores[row])))
                })
                .collect()
        })
        .await?)
    }

    /// Scores multiple queries in a single cache-hot sweep over the embedding
    /// matrix, resolving each candidate ID's row index once and returning one
    /// `Vec<Option<f32>>` aligned with `ids` per query (no per-query `HashMap`
    /// or `String` key clones).
    pub async fn scores_batch(
        self: &Arc<Self>,
        pool: &Pool,
        queries: Vec<Arc<Questions>>,
        ids: Arc<[String]>,
    ) -> Result<Vec<Vec<Option<f32>>>> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        self.refresh(pool).await?;
        let index = self.clone();
        Ok(tokio::task::spawn_blocking(move || {
            let matrix = index.matrix.blocking_read();
            let scored_all = matrix.score_many(&queries);
            let rows: Vec<Option<usize>> =
                ids.iter().map(|id| matrix.rows.get(id).copied()).collect();
            scored_all
                .into_iter()
                .map(|scored| {
                    rows.iter()
                        .map(|&row_opt| {
                            let row = row_opt?;
                            Some(scored.kind(matrix.video[row]).z(scored.scores[row]))
                        })
                        .collect()
                })
                .collect()
        })
        .await?)
    }

    pub async fn len(&self) -> usize {
        self.matrix.read().await.ids.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Finds the `limit` assets whose embedding is closest to `asset_id` (excluding itself).
    pub async fn similar(
        self: &Arc<Self>,
        pool: &Pool,
        asset_id: &str,
        limit: usize,
    ) -> Result<Vec<Hit>> {
        self.refresh(pool).await?;
        let target_id = asset_id.to_string();
        let index = self.clone();
        Ok(tokio::task::spawn_blocking(move || {
            let matrix = index.matrix.blocking_read();
            let Some(&target_row) = matrix.rows.get(&target_id) else {
                return Vec::new();
            };
            let target_vec = matrix.data[target_row * DIM..(target_row + 1) * DIM].to_vec();
            let q = Questions {
                still: target_vec.clone(),
                clip: target_vec,
            };
            let scored = matrix.score(&q);
            let mut ranked: Vec<(usize, f32)> = scored
                .scores
                .iter()
                .enumerate()
                .filter(|(row, _)| *row != target_row)
                .map(|(row, &s)| (row, scored.kind(matrix.video[row]).z(s)))
                .collect();
            let take = limit.min(ranked.len());
            if take == 0 {
                return Vec::new();
            }
            ranked.select_nth_unstable_by(take - 1, |a, b| b.1.total_cmp(&a.1));
            ranked.truncate(take);
            ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
            ranked
                .into_iter()
                .map(|(row, z)| {
                    let kind = scored.kind(matrix.video[row]);
                    Hit {
                        id: matrix.ids[row].clone(),
                        similarity: scored.scores[row],
                        z,
                        chance_best: chance(kind.n, 0.5),
                        chance_tail: chance(kind.n, 2.0),
                    }
                })
                .collect()
        })
        .await?)
    }
}

impl Matrix {
    /// Every row against the question of its kind, and each kind's scale.
    fn score(&self, query: &Questions) -> Scored {
        let mut still_scores = Vec::with_capacity(self.ids.len());
        let mut clip_scores = Vec::with_capacity(self.ids.len() / 4);
        let scores: Vec<f32> = self
            .data
            .as_chunks::<DIM>()
            .0
            .iter()
            .zip(&self.video)
            .map(|(row, &video)| {
                let s = dot(row, if video { &query.clip } else { &query.still });
                if video {
                    clip_scores.push(s);
                } else {
                    still_scores.push(s);
                }
                s
            })
            .collect();
        Self::finish_scored(scores, still_scores, clip_scores)
    }

    /// Evaluates `queries` in a single cache-hot pass over `self.data` so each
    /// 8 KB asset vector is streamed from memory once instead of `queries.len()` times.
    fn score_many(&self, queries: &[Arc<Questions>]) -> Vec<Scored> {
        let k = queries.len();
        if k == 0 {
            return Vec::new();
        }
        if k == 1 {
            return vec![self.score(&queries[0])];
        }
        let n = self.ids.len();
        let mut all_scores: Vec<Vec<f32>> = (0..k).map(|_| Vec::with_capacity(n)).collect();
        let mut still_scores: Vec<Vec<f32>> = (0..k).map(|_| Vec::with_capacity(n)).collect();
        let mut clip_scores: Vec<Vec<f32>> = (0..k).map(|_| Vec::with_capacity(n / 4)).collect();

        for (row, &video) in self.data.as_chunks::<DIM>().0.iter().zip(&self.video) {
            for qi in 0..k {
                let q = &queries[qi];
                let s = dot(row, if video { &q.clip } else { &q.still });
                all_scores[qi].push(s);
                if video {
                    clip_scores[qi].push(s);
                } else {
                    still_scores[qi].push(s);
                }
            }
        }

        all_scores
            .into_iter()
            .zip(still_scores)
            .zip(clip_scores)
            .map(|((scores, stills), clips)| Self::finish_scored(scores, stills, clips))
            .collect()
    }

    fn finish_scored(scores: Vec<f32>, still_scores: Vec<f32>, clip_scores: Vec<f32>) -> Scored {
        let need_fallback = still_scores.len() < MIN_KIND || clip_scores.len() < MIN_KIND;
        let fallback = need_fallback.then(|| Scale::of(scores.clone()));
        let stills = if still_scores.len() >= MIN_KIND {
            Scale::of(still_scores)
        } else {
            fallback.unwrap()
        };
        let clips = if clip_scores.len() >= MIN_KIND {
            Scale::of(clip_scores)
        } else {
            fallback.unwrap()
        };
        Scored {
            scores,
            stills,
            clips,
        }
    }
}

/// One query's similarity per row, and the scale of each kind.
struct Scored {
    scores: Vec<f32>,
    stills: Scale,
    clips: Scale,
}

impl Scored {
    fn kind(&self, video: bool) -> &Scale {
        if video { &self.clips } else { &self.stills }
    }
}

/// Median and spread of a set of similarities; the spread is the median
/// absolute deviation, scaled (x 1.4826) to equal the standard deviation of
/// normal data.
#[derive(Clone, Copy)]
struct Scale {
    n: usize,
    median: f32,
    spread: f32,
}

impl Scale {
    fn of(mut scores: Vec<f32>) -> Scale {
        let n = scores.len();
        if n == 0 {
            return Scale {
                n,
                median: 0.0,
                spread: 1.0,
            };
        }
        let median = middle(&mut scores);
        scores.iter_mut().for_each(|s| *s = (*s - median).abs());
        Scale {
            n,
            median,
            spread: (1.4826 * middle(&mut scores)).max(1e-6),
        }
    }

    fn z(&self, score: f32) -> f32 {
        (score - self.median) / self.spread
    }
}

fn middle(values: &mut [f32]) -> f32 {
    let mid = values.len() / 2;
    *values.select_nth_unstable_by(mid, f32::total_cmp).1
}

/// The z-score that about `k` of `n` vectors unrelated to the query still
/// exceed: the normal tail `Q(t) = k / n`, solved with `Q(t) ≈ φ(t) / t`.
fn chance(n: usize, k: f32) -> f32 {
    let l = (n as f32 / (k * (2.0 * std::f32::consts::PI).sqrt())).ln();
    if l <= 0.0 {
        return 0.0;
    }
    (2.0 * l - (2.0 * l).ln()).max(0.0).sqrt()
}

async fn load_newer(
    pool: &Pool,
    since: Option<DateTime<Utc>>,
) -> Result<Vec<(String, bool, Vec<f32>, DateTime<Utc>)>> {
    let c = pool.get().await?;
    // strictly-newer would miss rows written in the same microsecond as the
    // last one seen; >= re-reads at most that one instant, and the row map
    // makes re-reading harmless
    let rows = c
        .query(
            "SELECT e.owner_id, e.vec, e.updated_at, a.type = 'video'
               FROM embeddings e JOIN assets a ON a.id = e.owner_id
              WHERE e.owner_type = 'asset' AND e.model = $1 AND ($2::timestamptz IS NULL OR e.updated_at >= $2)
              ORDER BY e.updated_at",
            &[&atlas_core::EMBED_MODEL, &since],
        )
        .await?;
    drop(c);
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.get(0);
        let vec: pgvector::Vector = row.get(1);
        let mut values = vec.to_vec();
        if values.len() != DIM {
            continue;
        }
        normalize(&mut values);
        out.push((id, row.get(3), values, row.get(2)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kind_too_small_for_its_own_scale_uses_the_librarys() {
        // 60 stills along one axis, 3 clips along another
        let mut matrix = Matrix::default();
        for i in 0..63 {
            let video = i >= 60;
            let mut row = vec![0f32; DIM];
            row[usize::from(video)] = 1.0;
            row[2] = (i % 7) as f32 * 0.1;
            normalize(&mut row);
            matrix.rows.insert(i.to_string(), matrix.ids.len());
            matrix.ids.push(i.to_string());
            matrix.video.push(video);
            matrix.data.extend_from_slice(&row);
        }
        let mut still = vec![0f32; DIM];
        still[0] = 1.0;
        let query = Questions {
            clip: still.clone(),
            still,
        };
        let scored = matrix.score(&query);
        assert_eq!(scored.scores.len(), 63);
        assert_eq!(
            scored.stills.n, 60,
            "enough stills for a scale of their own"
        );
        assert_eq!(
            scored.clips.n, 63,
            "three clips are measured against everything"
        );
        assert!(!std::ptr::eq(scored.kind(true), scored.kind(false)));
    }

    #[test]
    fn the_scale_ignores_a_cluster_of_matches() {
        // 80 unrelated scores around 0.2, 20 matches far above
        let mut scores: Vec<f32> = (0..80)
            .map(|i| 0.2 + (i % 9) as f32 * 0.005 - 0.02)
            .collect();
        scores.extend([0.5f32; 20]);
        let scale = Scale::of(scores);
        assert_eq!(scale.n, 100);
        assert!(
            (scale.median - 0.2).abs() < 0.011,
            "median {}",
            scale.median
        );
        assert!(
            scale.z(0.5) > 10.0,
            "the matches stand out: {}",
            scale.z(0.5)
        );
    }

    #[test]
    fn chance_levels_follow_the_normal_tail() {
        // exact normal quantiles: Q^-1(2/800) = 2.81, Q^-1(2/19700) = 3.72
        assert!(
            (chance(800, 2.0) - 2.81).abs() < 0.03,
            "{}",
            chance(800, 2.0)
        );
        assert!(
            (chance(19_700, 2.0) - 3.72).abs() < 0.03,
            "{}",
            chance(19_700, 2.0)
        );
        assert!(chance(19_700, 0.5) > chance(800, 0.5));
        assert_eq!(chance(1, 2.0), 0.0);
    }

    #[test]
    fn score_many_matches_individual_scores_and_handles_missing_ids() {
        let mut matrix = Matrix::default();
        for i in 0..160 {
            let video = i % 3 == 0;
            let mut row = vec![0f32; DIM];
            row[i % 16] = 1.0;
            row[(i * 7 + 3) % 64] = 0.35;
            normalize(&mut row);
            let id = format!("asset-{i:05}");
            matrix.rows.insert(id.clone(), matrix.ids.len());
            matrix.ids.push(id);
            matrix.video.push(video);
            matrix.data.extend_from_slice(&row);
        }

        let make_q = |axis_a: usize, axis_b: usize| {
            let mut still = vec![0f32; DIM];
            still[axis_a] = 1.0;
            let mut clip = vec![0f32; DIM];
            clip[axis_b] = 1.0;
            Arc::new(Questions { still, clip })
        };
        let queries = vec![make_q(0, 1), make_q(3, 5), make_q(7, 11)];
        let batch = matrix.score_many(&queries);
        assert_eq!(batch.len(), 3);

        for (qi, q) in queries.iter().enumerate() {
            let single = matrix.score(q);
            assert_eq!(batch[qi].scores, single.scores);
            assert_eq!(batch[qi].stills.n, single.stills.n);
            assert_eq!(batch[qi].clips.n, single.clips.n);
            assert!((batch[qi].stills.median - single.stills.median).abs() < 1e-6);
            assert!((batch[qi].stills.spread - single.stills.spread).abs() < 1e-6);
            assert!((batch[qi].clips.median - single.clips.median).abs() < 1e-6);
            assert!((batch[qi].clips.spread - single.clips.spread).abs() < 1e-6);
        }
    }

    #[test]
    #[ignore = "manual 30k/100k runtime benchmark"]
    fn bench_cover_scoring_30k_and_100k() {
        for n in [30_000usize, 100_000usize] {
            let mut matrix = Matrix {
                ids: Vec::with_capacity(n),
                video: Vec::with_capacity(n),
                rows: HashMap::with_capacity(n),
                data: Vec::with_capacity(n * DIM),
                loaded_until: None,
            };
            for i in 0..n {
                let id = format!("{i:064x}");
                matrix.rows.insert(id.clone(), i);
                matrix.ids.push(id);
                matrix.video.push(i % 5 == 0);
                for d in 0..DIM {
                    matrix.data.push(((i + d) % 31) as f32 * 0.01);
                }
            }
            let ids: Vec<String> = matrix.ids.clone();
            let ids_arc: Arc<[String]> = ids.clone().into();
            let make_q = |k: usize| {
                let mut still = vec![0.02f32; DIM];
                still[k] = 1.0;
                normalize(&mut still);
                let mut clip = still.clone();
                clip[k + 1] = 0.8;
                normalize(&mut clip);
                Arc::new(Questions { still, clip })
            };
            let qs = vec![make_q(0), make_q(3), make_q(7)];

            // Legacy path: 3x ids.clone(), 3x score() with unconditional `all = Scale::of(scores.clone())`,
            // 3x HashMap<String, f32> build + lookup.
            let t0 = std::time::Instant::now();
            let mut legacy_maps = Vec::with_capacity(3);
            for q in &qs {
                let cloned_ids = ids.clone();
                let scores: Vec<f32> = matrix
                    .data
                    .as_chunks::<DIM>()
                    .0
                    .iter()
                    .zip(&matrix.video)
                    .map(|(row, &video)| dot(row, if video { &q.clip } else { &q.still }))
                    .collect();
                let all = Scale::of(scores.clone());
                let scale = |video: bool| {
                    let kind = Scale::of(
                        scores
                            .iter()
                            .zip(&matrix.video)
                            .filter(|(_, v)| **v == video)
                            .map(|(s, _)| *s)
                            .collect(),
                    );
                    if kind.n >= MIN_KIND { kind } else { all }
                };
                let (stills, clips) = (scale(false), scale(true));
                let scored = Scored {
                    scores,
                    stills,
                    clips,
                };
                let map: HashMap<String, f32> = cloned_ids
                    .into_iter()
                    .filter_map(|id| {
                        let row = *matrix.rows.get(&id)?;
                        Some((id, scored.kind(matrix.video[row]).z(scored.scores[row])))
                    })
                    .collect();
                legacy_maps.push(map);
            }
            let mut legacy_sum = 0.0f32;
            for id in &ids {
                legacy_sum += legacy_maps[0][id] + legacy_maps[1][id] - legacy_maps[2][id];
            }
            let legacy_ms = t0.elapsed().as_secs_f64() * 1000.0;

            // New path: 1x row lookup, 1x score_many() pass, 0 HashMap allocations.
            let t1 = std::time::Instant::now();
            let scored_all = matrix.score_many(&qs);
            let rows: Vec<Option<usize>> = ids_arc
                .iter()
                .map(|id| matrix.rows.get(id).copied())
                .collect();
            let batch_out: Vec<Vec<Option<f32>>> = scored_all
                .into_iter()
                .map(|scored| {
                    rows.iter()
                        .map(|&r| {
                            let row = r?;
                            Some(scored.kind(matrix.video[row]).z(scored.scores[row]))
                        })
                        .collect()
                })
                .collect();
            let mut fast_sum = 0.0f32;
            assert!(batch_out.iter().all(|scores| scores.len() == n));
            for ((a, b), c) in batch_out[0].iter().zip(&batch_out[1]).zip(&batch_out[2]) {
                fast_sum += a.unwrap() + b.unwrap() - c.unwrap();
            }
            let fast_ms = t1.elapsed().as_secs_f64() * 1000.0;
            assert!((legacy_sum - fast_sum).abs() < 1e-2);
            println!(
                "BENCH_COVERS n={n}: legacy={legacy_ms:.2}ms -> fast={fast_ms:.2}ms ({:.2}x)",
                legacy_ms / fast_ms
            );
        }
    }
    #[tokio::test]
    async fn batches_keep_candidate_order_and_match_individual_scores() {
        // Use a populated in-memory index and exercise the real async API.
        // An unconfigured pool makes any unexpected database access fail.
        let pool = Pool::builder(deadpool_postgres::Manager::new(
            tokio_postgres::Config::new(),
            tokio_postgres::NoTls,
        ))
        .max_size(1)
        .build()
        .unwrap();

        for (stills, clips) in [
            (0usize, 0usize),
            (49, 49),
            (49, 50),
            (50, 49),
            (50, 50),
            (0, 100),
            (150, 0),
            (500, 300),
        ] {
            let mut matrix = Matrix::default();
            for i in 0..stills + clips {
                let key = format!("item-{i}");
                matrix.ids.push(key.clone());
                matrix.rows.insert(key, i);
                matrix.video.push(i >= stills);
                let mut row = vec![0.0f32; DIM];
                for (j, value) in row.iter_mut().take(16).enumerate() {
                    *value = (((i + 9) * (j + 3)) % 17) as f32;
                }
                normalize(&mut row);
                matrix.data.extend_from_slice(&row);
            }
            let index = Arc::new(VectorIndex {
                matrix: RwLock::new(matrix),
                stale: AtomicBool::new(false),
            });
            let ids: Arc<[String]> = [
                "item-1", "unknown", "item-1", "item-50", "item-300", "item-0",
            ]
            .map(String::from)
            .into();
            for n in [0, 1, 3] {
                let qs = (0..n)
                    .map(|q| {
                        let mut still = vec![0f32; DIM];
                        still[q] = 1.0;
                        let mut clip = vec![0f32; DIM];
                        clip[q + 4] = 1.0;
                        Arc::new(Questions { still, clip })
                    })
                    .collect::<Vec<_>>();
                let batch = index
                    .scores_batch(&pool, qs.clone(), ids.clone())
                    .await
                    .unwrap();
                assert_eq!(batch.len(), n);
                for (q, result) in qs.into_iter().zip(batch) {
                    let expected = index.scores(&pool, q, ids.to_vec()).await.unwrap();
                    assert_eq!(
                        result,
                        ids.iter()
                            .map(|id| expected.get(id).copied())
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }
}
