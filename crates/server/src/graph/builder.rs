//! Graph computation and idempotent Postgres upsert routines.
//!
//! Computes:
//!   1. `life_events` clusters + `in_event` edges
//!   2. `person_connections` + `co_appears_with` edges
//!   3. `mentions` edges from `asset_text` (OCR) and optional `asset_transcripts`
//!   4. `near_duplicate` edges from 5-minute windows with `wemm2b` cosine >= 0.94

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use anyhow::Result;
use chrono::{DateTime, Utc};
use deadpool_postgres::Pool;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{REL_CO_APPEARS, REL_IN_EVENT, REL_MENTIONS, REL_NEAR_DUPLICATE};
use crate::photos::VISIBLE;

/// Maximum time gap between consecutive assets in the same life event (6 hours).
pub const EVENT_MAX_TIME_GAP_SECS: i64 = 6 * 3600;
/// Maximum GPS jump between geolocated assets in the same life event (25 km).
pub const EVENT_MAX_GPS_JUMP_KM: f64 = 25.0;
/// Minimum number of assets required to keep a life event cluster.
pub const EVENT_MIN_ASSETS: usize = 3;

/// Maximum capture-time difference for near-duplicate detection (5 minutes).
pub const NEAR_DUP_MAX_GAP_SECS: i64 = 5 * 60;
/// Minimum `wemm2b` cosine similarity for near-duplicate edges.
pub const NEAR_DUP_MIN_SIMILARITY: f32 = 0.94;

/// Minimum character length for name tokens used in mention matching.
pub const MIN_MENTION_NAME_CHARS: usize = 3;

const TOP_PLACES_LIMIT: usize = 5;

#[derive(Debug, Clone, Default, Serialize)]
pub struct GraphStats {
    pub edges_by_rel: BTreeMap<String, i64>,
    pub total_edges: i64,
    pub total_life_events: i64,
    pub total_person_connections: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RebuildReport {
    pub stats: GraphStats,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct EventAssetInput {
    pub id: String,
    pub taken_at: DateTime<Utc>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub favorite: bool,
    pub place_id: Option<String>,
    pub place_name: Option<String>,
    pub people_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltLifeEvent {
    pub id: String,
    pub title: String,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub place_id: Option<String>,
    pub cover_asset_id: Option<String>,
    pub asset_count: i32,
    pub people_ids: Vec<i64>,
    pub summary: String,
    pub asset_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AssetPeopleInput {
    pub asset_id: String,
    pub taken_at: Option<DateTime<Utc>>,
    pub place_name: Option<String>,
    pub people_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuiltPersonConnection {
    pub person_a: i64,
    pub person_b: i64,
    pub shared_assets: i32,
    pub shared_events: i32,
    pub first_seen: Option<DateTime<Utc>>,
    pub last_seen: Option<DateTime<Utc>>,
    pub top_places: Vec<String>,
    pub score: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MentionMatch {
    pub person_id: i64,
    pub confidence: f32,
    pub matched: String,
}

#[derive(Debug, Clone)]
pub struct EmbedAssetInput {
    pub id: String,
    pub taken_at: DateTime<Utc>,
    pub vec: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NearDuplicatePair {
    pub src_id: String,
    pub dst_id: String,
    pub similarity: f32,
    pub delta_seconds: f64,
}

/// Great-circle distance in kilometers between two WGS-84 coordinates.
pub fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_KM: f64 = 6371.0088;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let lat1_rad = lat1.to_radians();
    let lat2_rad = lat2.to_radians();

    let a =
        (dlat / 2.0).sin().powi(2) + lat1_rad.cos() * lat2_rad.cos() * (dlon / 2.0).sin().powi(2);
    let c = 2.0 * a.clamp(0.0, 1.0).sqrt().asin();
    EARTH_RADIUS_KM * c
}

/// Groups chronologically ordered assets into life events separated by either
/// a time gap > 6 hours or a GPS jump > 25 km, keeping clusters with >= 3 assets.
pub fn cluster_life_events(assets: &[EventAssetInput]) -> Vec<BuiltLifeEvent> {
    if assets.len() < EVENT_MIN_ASSETS {
        return Vec::new();
    }

    let mut ordered: Vec<&EventAssetInput> = assets.iter().collect();
    ordered.sort_by(|a, b| a.taken_at.cmp(&b.taken_at).then_with(|| a.id.cmp(&b.id)));

    let mut clusters: Vec<Vec<&EventAssetInput>> = Vec::new();
    let mut current: Vec<&EventAssetInput> = Vec::new();
    let mut last_geo: Option<(f64, f64)> = None;

    for asset in ordered {
        let split = if let Some(prev) = current.last() {
            let gap_secs = asset
                .taken_at
                .signed_duration_since(prev.taken_at)
                .num_seconds();
            let geo_jump = match (last_geo, asset.lat, asset.lon) {
                (Some((plat, plon)), Some(lat), Some(lon)) => {
                    haversine_km(plat, plon, lat, lon) > EVENT_MAX_GPS_JUMP_KM
                }
                _ => false,
            };
            gap_secs > EVENT_MAX_TIME_GAP_SECS || geo_jump
        } else {
            false
        };

        if split {
            if current.len() >= EVENT_MIN_ASSETS {
                clusters.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            last_geo = None;
        }

        if let (Some(lat), Some(lon)) = (asset.lat, asset.lon) {
            last_geo = Some((lat, lon));
        }
        current.push(asset);
    }

    if current.len() >= EVENT_MIN_ASSETS {
        clusters.push(current);
    }

    clusters
        .into_iter()
        .map(|cluster| finalize_life_event(&cluster))
        .collect()
}

fn finalize_life_event(cluster: &[&EventAssetInput]) -> BuiltLifeEvent {
    let first = cluster[0];
    let last = cluster[cluster.len() - 1];
    let start_at = first.taken_at;
    let end_at = last.taken_at;

    // Deterministic event ID derived from cluster boundary and start timestamp.
    let mut hasher = Sha256::new();
    hasher.update(first.id.as_bytes());
    hasher.update(b":");
    hasher.update(last.id.as_bytes());
    hasher.update(b":");
    hasher.update(start_at.timestamp().to_le_bytes());
    let digest = hasher.finalize();
    let short_hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    let id = format!("evt_{}_{}", start_at.format("%Y%m%d"), short_hex);

    // Dominant place by frequency (tie-break by place_id ascending).
    let mut place_counts: HashMap<String, (usize, Option<String>)> = HashMap::new();
    for item in cluster {
        if let Some(pid) = &item.place_id {
            let entry = place_counts
                .entry(pid.clone())
                .or_insert_with(|| (0, item.place_name.clone()));
            entry.0 += 1;
            if entry.1.is_none() && item.place_name.is_some() {
                entry.1 = item.place_name.clone();
            }
        }
    }
    let dominant_place =
        place_counts
            .into_iter()
            .max_by(|(id_a, (cnt_a, _)), (id_b, (cnt_b, _))| {
                cnt_a.cmp(cnt_b).then_with(|| id_b.cmp(id_a))
            });
    let (place_id, place_name) = match dominant_place {
        Some((pid, (_, pname))) => (Some(pid), pname),
        None => (None, None),
    };

    let month_year = start_at.format("%B %Y").to_string();
    let title = match place_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => format!("{name} · {month_year}"),
        None => format!("Memories · {month_year}"),
    };

    // Cover asset: favorite with people > any favorite > middle with people > middle.
    let cover_asset_id = cluster
        .iter()
        .find(|a| a.favorite && !a.people_ids.is_empty())
        .or_else(|| cluster.iter().find(|a| a.favorite))
        .or_else(|| {
            let mid = cluster.len() / 2;
            if !cluster[mid].people_ids.is_empty() {
                Some(&cluster[mid])
            } else {
                cluster.iter().find(|a| !a.people_ids.is_empty())
            }
        })
        .map(|a| a.id.clone())
        .or_else(|| Some(cluster[cluster.len() / 2].id.clone()));

    // Distinct people ordered by frequency descending, then id ascending.
    let mut person_counts: HashMap<i64, usize> = HashMap::new();
    for item in cluster {
        let mut seen_in_asset: HashSet<i64> = HashSet::new();
        for &pid in &item.people_ids {
            if seen_in_asset.insert(pid) {
                *person_counts.entry(pid).or_insert(0) += 1;
            }
        }
    }
    let mut people_ranked: Vec<(i64, usize)> = person_counts.into_iter().collect();
    people_ranked
        .sort_by(|(id_a, cnt_a), (id_b, cnt_b)| cnt_b.cmp(cnt_a).then_with(|| id_a.cmp(id_b)));
    let people_ids: Vec<i64> = people_ranked.into_iter().map(|(pid, _)| pid).collect();

    let asset_count = cluster.len() as i32;
    let summary = build_event_summary(asset_count, place_name.as_deref(), people_ids.len());
    let asset_ids = cluster.iter().map(|a| a.id.clone()).collect();

    BuiltLifeEvent {
        id,
        title,
        start_at,
        end_at,
        place_id,
        cover_asset_id,
        asset_count,
        people_ids,
        summary,
        asset_ids,
    }
}

fn build_event_summary(asset_count: i32, place_name: Option<&str>, people_count: usize) -> String {
    let mut summary = format!("{asset_count} items");
    if let Some(name) = place_name.map(str::trim).filter(|s| !s.is_empty()) {
        summary.push_str(" in ");
        summary.push_str(name);
    }
    if people_count == 1 {
        summary.push_str(" with 1 person");
    } else if people_count > 1 {
        summary.push_str(&format!(" with {people_count} people"));
    }
    summary
}

/// Computes a normalized affinity score in `[0.0, 1.0]` combining Ochiai
/// co-occurrence similarity with log-scaled shared volume.
pub fn compute_affinity_score(
    shared_assets: u32,
    shared_events: u32,
    person_a_assets: u32,
    person_b_assets: u32,
    max_interaction: f64,
) -> f32 {
    if shared_assets == 0 && shared_events == 0 {
        return 0.0;
    }
    let ochiai = if person_a_assets > 0 && person_b_assets > 0 {
        let denom = (f64::from(person_a_assets) * f64::from(person_b_assets)).sqrt();
        if denom > 0.0 {
            (f64::from(shared_assets) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        }
    } else {
        0.0
    };
    let interaction = f64::from(shared_assets) + 2.0 * f64::from(shared_events);
    let volume = if max_interaction > 0.0 {
        ((1.0 + interaction).ln() / (1.0 + max_interaction).ln()).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (0.5 * ochiai + 0.5 * volume).clamp(0.0, 1.0) as f32
}

#[derive(Default)]
struct PairAccumulator {
    shared_assets: u32,
    shared_events: u32,
    first_seen: Option<DateTime<Utc>>,
    last_seen: Option<DateTime<Utc>>,
    places: HashMap<String, u32>,
}

/// Computes canonical `(person_a < person_b)` connections from shared assets
/// and enriches them with shared life-event counts and normalized scores.
pub fn build_person_connections(
    assets: &[AssetPeopleInput],
    events: &[BuiltLifeEvent],
) -> Vec<BuiltPersonConnection> {
    let mut person_asset_totals: HashMap<i64, u32> = HashMap::new();
    let mut pairs: HashMap<(i64, i64), PairAccumulator> = HashMap::new();

    for asset in assets {
        let mut unique: Vec<i64> = asset.people_ids.clone();
        unique.sort_unstable();
        unique.dedup();

        for &pid in &unique {
            *person_asset_totals.entry(pid).or_insert(0) += 1;
        }
        if unique.len() < 2 {
            continue;
        }

        for i in 0..unique.len() {
            for j in (i + 1)..unique.len() {
                let key = (unique[i], unique[j]);
                let entry = pairs.entry(key).or_default();
                entry.shared_assets += 1;
                if let Some(ts) = asset.taken_at {
                    entry.first_seen = Some(match entry.first_seen {
                        Some(cur) => cur.min(ts),
                        None => ts,
                    });
                    entry.last_seen = Some(match entry.last_seen {
                        Some(cur) => cur.max(ts),
                        None => ts,
                    });
                }
                if let Some(place) = asset
                    .place_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    *entry.places.entry(place.to_string()).or_insert(0) += 1;
                }
            }
        }
    }

    // Enrich existing shared-asset connections with shared life-event counts.
    for event in events {
        let mut unique = event.people_ids.clone();
        unique.sort_unstable();
        unique.dedup();
        for i in 0..unique.len() {
            for j in (i + 1)..unique.len() {
                if let Some(entry) = pairs.get_mut(&(unique[i], unique[j])) {
                    entry.shared_events += 1;
                }
            }
        }
    }

    let max_interaction = pairs
        .values()
        .map(|p| f64::from(p.shared_assets) + 2.0 * f64::from(p.shared_events))
        .fold(0.0_f64, f64::max);

    let mut result: Vec<BuiltPersonConnection> = pairs
        .into_iter()
        .map(|((person_a, person_b), acc)| {
            let mut place_list: Vec<(String, u32)> = acc.places.into_iter().collect();
            place_list.sort_by(|(name_a, cnt_a), (name_b, cnt_b)| {
                cnt_b.cmp(cnt_a).then_with(|| name_a.cmp(name_b))
            });
            let top_places: Vec<String> = place_list
                .into_iter()
                .take(TOP_PLACES_LIMIT)
                .map(|(name, _)| name)
                .collect();

            let score = compute_affinity_score(
                acc.shared_assets,
                acc.shared_events,
                person_asset_totals.get(&person_a).copied().unwrap_or(0),
                person_asset_totals.get(&person_b).copied().unwrap_or(0),
                max_interaction,
            );

            BuiltPersonConnection {
                person_a,
                person_b,
                shared_assets: acc.shared_assets as i32,
                shared_events: acc.shared_events as i32,
                first_seen: acc.first_seen,
                last_seen: acc.last_seen,
                top_places,
                score,
            }
        })
        .collect();

    result.sort_by(|a, b| {
        a.person_a
            .cmp(&b.person_a)
            .then_with(|| a.person_b.cmp(&b.person_b))
    });
    result
}

/// Index for fast word-boundary matching of full names and unambiguous single
/// names in OCR text and audio transcripts.
pub struct MentionIndex {
    full_names: HashMap<Vec<String>, Vec<(i64, String)>>,
    unique_tokens: HashMap<String, (i64, String)>,
    max_words: usize,
}

impl MentionIndex {
    pub fn from_persons(persons: &[(i64, String)]) -> Self {
        let mut full_names: HashMap<Vec<String>, Vec<(i64, String)>> = HashMap::new();
        let mut token_owners: HashMap<String, HashSet<i64>> = HashMap::new();
        let mut token_labels: HashMap<(String, i64), String> = HashMap::new();
        let mut max_words = 1usize;

        for (person_id, display_name) in persons {
            let trimmed = display_name.trim();
            if trimmed.chars().count() < MIN_MENTION_NAME_CHARS {
                continue;
            }
            let tokens: Vec<String> = tokenize_words(trimmed)
                .into_iter()
                .map(|(w, _, _)| w)
                .collect();
            if tokens.is_empty() {
                continue;
            }

            if tokens.len() >= 2 {
                max_words = max_words.max(tokens.len());
                full_names
                    .entry(tokens.clone())
                    .or_default()
                    .push((*person_id, trimmed.to_string()));
            }

            for token in tokens {
                if token.chars().count() < MIN_MENTION_NAME_CHARS {
                    continue;
                }
                token_owners
                    .entry(token.clone())
                    .or_default()
                    .insert(*person_id);
                token_labels
                    .entry((token, *person_id))
                    .or_insert_with(|| trimmed.to_string());
            }
        }

        let mut unique_tokens = HashMap::new();
        for (token, owners) in token_owners {
            if owners.len() == 1
                && let Some(&pid) = owners.iter().next()
            {
                let label = token_labels
                    .remove(&(token.clone(), pid))
                    .unwrap_or_else(|| token.clone());
                unique_tokens.insert(token, (pid, label));
            }
        }

        Self {
            full_names,
            unique_tokens,
            max_words,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.full_names.is_empty() && self.unique_tokens.is_empty()
    }

    /// Finds all named persons mentioned in `text` on Unicode word boundaries.
    pub fn find_mentions(&self, text: &str) -> Vec<MentionMatch> {
        if self.is_empty() || text.trim().is_empty() {
            return Vec::new();
        }
        let spans = tokenize_words(text);
        if spans.is_empty() {
            return Vec::new();
        }

        let mut best: HashMap<i64, MentionMatch> = HashMap::new();

        // 1. Multi-word full names (adjacent tokens separated only by whitespace).
        if self.max_words >= 2 && spans.len() >= 2 {
            for start in 0..spans.len() {
                let mut seq: Vec<String> = Vec::with_capacity(self.max_words);
                seq.push(spans[start].0.clone());
                for end in (start + 1)..spans.len().min(start + self.max_words) {
                    let gap = &text[spans[end - 1].2..spans[end].1];
                    if !gap.chars().all(char::is_whitespace) {
                        break;
                    }
                    seq.push(spans[end].0.clone());
                    if let Some(matches) = self.full_names.get(&seq) {
                        for (pid, label) in matches {
                            best.insert(
                                *pid,
                                MentionMatch {
                                    person_id: *pid,
                                    confidence: 1.0,
                                    matched: label.clone(),
                                },
                            );
                        }
                    }
                }
            }
        }

        // 2. Unambiguous single-word tokens (>= 3 chars).
        for (word, _, _) in &spans {
            if let Some((pid, label)) = self.unique_tokens.get(word) {
                best.entry(*pid).or_insert_with(|| MentionMatch {
                    person_id: *pid,
                    confidence: 0.9,
                    matched: label.clone(),
                });
            }
        }

        let mut out: Vec<MentionMatch> = best.into_values().collect();
        out.sort_by_key(|m| m.person_id);
        out
    }
}

/// Splits `text` into lowercase alphanumeric word tokens with their byte spans.
fn tokenize_words(text: &str) -> Vec<(String, usize, usize)> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            tokens.push((text[s..idx].to_lowercase(), s, idx));
        }
    }
    if let Some(s) = start {
        tokens.push((text[s..].to_lowercase(), s, text.len()));
    }
    tokens
}

/// Pure cosine similarity between two equal-length vectors. Returns `None` if
/// either vector is empty, mismatched in length, or zero-norm.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        norm_a += xf * xf;
        norm_b += yf * yf;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 || !denom.is_finite() {
        return None;
    }
    Some((dot / denom).clamp(-1.0, 1.0) as f32)
}

/// Pure sliding-window near-duplicate detector: pairs of assets taken within
/// 5 minutes with cosine similarity >= 0.94, emitted canonically (`src_id < dst_id`).
pub fn find_near_duplicates(assets: &[EmbedAssetInput]) -> Vec<NearDuplicatePair> {
    let mut ordered: Vec<&EmbedAssetInput> = assets.iter().collect();
    ordered.sort_by(|a, b| a.taken_at.cmp(&b.taken_at).then_with(|| a.id.cmp(&b.id)));

    let mut pairs = Vec::new();
    for i in 0..ordered.len() {
        let a = ordered[i];
        for b in &ordered[(i + 1)..] {
            let delta = b.taken_at.signed_duration_since(a.taken_at).num_seconds();
            if delta > NEAR_DUP_MAX_GAP_SECS {
                break;
            }
            if let Some(sim) = cosine_similarity(&a.vec, &b.vec)
                && sim >= NEAR_DUP_MIN_SIMILARITY
            {
                let (src_id, dst_id) = if a.id < b.id {
                    (a.id.clone(), b.id.clone())
                } else {
                    (b.id.clone(), a.id.clone())
                };
                pairs.push(NearDuplicatePair {
                    src_id,
                    dst_id,
                    similarity: sim,
                    delta_seconds: delta as f64,
                });
            }
        }
    }
    pairs.sort_by(|a, b| {
        a.src_id
            .cmp(&b.src_id)
            .then_with(|| a.dst_id.cmp(&b.dst_id))
    });
    pairs
}

/// Fetches current graph statistics from Postgres.
pub async fn fetch_stats(pool: &Pool) -> Result<GraphStats> {
    let c = pool.get().await?;
    let (edge_rows, events_row, conns_row) = tokio::try_join!(
        c.query(
            "SELECT rel, COUNT(*)::bigint FROM edges GROUP BY rel ORDER BY rel",
            &[],
        ),
        c.query_one("SELECT COUNT(*)::bigint FROM life_events", &[]),
        c.query_one("SELECT COUNT(*)::bigint FROM person_connections", &[]),
    )?;
    let mut edges_by_rel = BTreeMap::new();
    let mut total_edges = 0i64;
    for row in edge_rows {
        let rel: String = row.get(0);
        let count: i64 = row.get(1);
        total_edges += count;
        edges_by_rel.insert(rel, count);
    }

    let total_life_events: i64 = events_row.get(0);
    let total_person_connections: i64 = conns_row.get(0);

    Ok(GraphStats {
        edges_by_rel,
        total_edges,
        total_life_events,
        total_person_connections,
    })
}

/// Performs a full, idempotent rebuild of all life-graph tables and edges.
pub async fn rebuild_graph(pool: &Pool) -> Result<RebuildReport> {
    let started = Instant::now();
    let mut c = pool.get().await?;

    // 1. Load visible assets with place and people metadata for events & co-appearances.
    //    Use two set-based hash joins instead of per-asset correlated LATERAL loops
    //    (cuts 374k buffer reads / 14.7k sequential `places` scans down to ~20k buffer reads).
    let asset_rows = c
        .query(
            &format!(
                "WITH best_place AS (
                     SELECT DISTINCT ON (e.src_id)
                            e.src_id AS asset_id,
                            p.id::text AS place_id,
                            p.name AS place_name
                     FROM edges e
                     JOIN places p ON p.id::text = e.dst_id
                     WHERE e.src_type = 'asset'
                       AND e.rel = 'taken_at'
                       AND e.dst_type = 'place'
                     ORDER BY e.src_id,
                              COALESCE((e.props->>'borrowed')::boolean, FALSE) ASC,
                              COALESCE(e.confidence, 1.0) DESC
                 ),
                 face_people AS (
                     SELECT f.asset_id,
                            ARRAY_AGG(DISTINCT f.person_id ORDER BY f.person_id) AS people_ids
                     FROM faces f
                     JOIN persons pr ON pr.id = f.person_id AND pr.merged_into IS NULL
                     WHERE f.person_id IS NOT NULL
                     GROUP BY f.asset_id
                 )
                 SELECT assets.id,
                        assets.taken_at,
                        assets.lat,
                        assets.lon,
                        COALESCE(assets.favorite, FALSE),
                        bp.place_id,
                        bp.place_name,
                        COALESCE(fp.people_ids, '{{}}'::bigint[])
                 FROM assets
                 LEFT JOIN best_place bp ON bp.asset_id = assets.id
                 LEFT JOIN face_people fp ON fp.asset_id = assets.id
                 WHERE {VISIBLE}"
            ),
            &[],
        )
        .await?;

    let mut event_inputs = Vec::new();
    let mut people_inputs = Vec::new();

    for row in asset_rows {
        let id: String = row.get(0);
        let taken_at: Option<DateTime<Utc>> = row.get(1);
        let lat: Option<f64> = row.get(2);
        let lon: Option<f64> = row.get(3);
        let favorite: bool = row.get(4);
        let place_id: Option<String> = row.get(5);
        let place_name: Option<String> = row.get(6);
        let people_ids: Vec<i64> = row.get(7);

        if !people_ids.is_empty() {
            people_inputs.push(AssetPeopleInput {
                asset_id: id.clone(),
                taken_at,
                place_name: place_name.clone(),
                people_ids: people_ids.clone(),
            });
        }

        if let Some(ts) = taken_at {
            event_inputs.push(EventAssetInput {
                id,
                taken_at: ts,
                lat,
                lon,
                favorite,
                place_id,
                place_name,
                people_ids,
            });
        }
    }

    // 2. Compute life events and person connections in memory.
    let life_events = cluster_life_events(&event_inputs);
    let connections = build_person_connections(&people_inputs, &life_events);

    // 3. Compute mentions from asset_text (OCR) and optional asset_transcripts.
    let person_rows = c
        .query(
            "SELECT id, display_name
             FROM persons
             WHERE merged_into IS NULL
               AND display_name IS NOT NULL
               AND btrim(display_name) <> ''",
            &[],
        )
        .await?;
    let named_persons: Vec<(i64, String)> = person_rows
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let mention_index = MentionIndex::from_persons(&named_persons);

    let mut mention_edges: HashMap<(String, i64), (f32, Vec<&'static str>, String)> =
        HashMap::new();

    if !mention_index.is_empty() {
        // OCR text (`asset_text`)
        let ocr_rows = c
            .query(
                &format!(
                    "SELECT t.asset_id, t.text
                     FROM asset_text t
                     JOIN assets ON assets.id = t.asset_id
                     WHERE {VISIBLE}
                       AND t.text IS NOT NULL
                       AND btrim(t.text) <> ''"
                ),
                &[],
            )
            .await?;
        for row in ocr_rows {
            let asset_id: String = row.get(0);
            let text: String = row.get(1);
            for m in mention_index.find_mentions(&text) {
                record_mention(&mut mention_edges, &asset_id, m, "ocr");
            }
        }

        // Optional audio transcripts (`asset_transcripts`), checked via to_regclass
        // so migration 0021 works both standalone and alongside 0020.
        if let Some(transcript_col) = detect_transcript_text_column(&c).await? {
            let transcript_rows = c
                .query(
                    &format!(
                        "SELECT t.asset_id, t.{transcript_col}
                         FROM asset_transcripts t
                         JOIN assets ON assets.id = t.asset_id
                         WHERE {VISIBLE}
                           AND t.{transcript_col} IS NOT NULL
                           AND btrim(t.{transcript_col}) <> ''"
                    ),
                    &[],
                )
                .await?;
            for row in transcript_rows {
                let asset_id: String = row.get(0);
                let text: String = row.get(1);
                for m in mention_index.find_mentions(&text) {
                    record_mention(&mut mention_edges, &asset_id, m, "transcript");
                }
            }
        }
    }

    // 4. Compute near-duplicate pairs using one sequential read of visible dated
    //    `wemm2b` embeddings + SIMD dot product in Rust instead of an O(N * window)
    //    Postgres TOAST self-join (cuts 3.33M Postgres buffer hits / 26.7 GB down to ~4.7k).
    let embed_rows = c
        .query(
            &format!(
                "SELECT assets.id, assets.taken_at, ea.vec
                 FROM assets
                 JOIN embeddings ea
                   ON ea.owner_type = 'asset' AND ea.owner_id = assets.id AND ea.model = 'wemm2b'
                 WHERE assets.taken_at IS NOT NULL AND {VISIBLE}"
            ),
            &[],
        )
        .await?;

    let near_dups = tokio::task::spawn_blocking(move || {
        let mut ordered: Vec<(String, DateTime<Utc>, Vec<f32>)> =
            Vec::with_capacity(embed_rows.len());
        for r in embed_rows {
            let id: String = r.get(0);
            let taken_at: DateTime<Utc> = r.get(1);
            let raw: pgvector::Vector = r.get(2);
            let mut vec = raw.to_vec();
            if vec.is_empty() {
                continue;
            }
            atlas_core::vector::normalize(&mut vec);
            if vec.iter().all(|&x| x == 0.0) {
                continue;
            }
            ordered.push((id, taken_at, vec));
        }
        ordered.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

        let max_gap_ms = NEAR_DUP_MAX_GAP_SECS * 1_000;
        let mut pairs = Vec::new();
        for i in 0..ordered.len() {
            let a = &ordered[i];
            for b in &ordered[(i + 1)..] {
                let delta_ms = b.1.signed_duration_since(a.1).num_milliseconds();
                if delta_ms > max_gap_ms {
                    break;
                }
                if a.2.len() != b.2.len() {
                    continue;
                }
                let sim = atlas_core::vector::dot(&a.2, &b.2);
                if (NEAR_DUP_MIN_SIMILARITY..=1.0001).contains(&sim) {
                    let (src_id, dst_id) = if a.0 < b.0 {
                        (a.0.clone(), b.0.clone())
                    } else {
                        (b.0.clone(), a.0.clone())
                    };
                    pairs.push(NearDuplicatePair {
                        src_id,
                        dst_id,
                        similarity: sim.clamp(0.0, 1.0),
                        delta_seconds: delta_ms as f64 / 1_000.0,
                    });
                }
            }
        }
        pairs
    })
    .await?;

    // 5. Atomically replace graph-owned rows and edges inside a transaction,
    //    serialized across concurrent rebuild requests via a transaction advisory lock,
    //    using chunked `UNNEST` bulk inserts (~55 statements instead of ~105,000).
    let tx = c.transaction().await?;
    tx.batch_execute("SELECT pg_advisory_xact_lock(748220)")
        .await?;
    let managed_rels: &[&str] = &[
        REL_CO_APPEARS,
        REL_MENTIONS,
        REL_IN_EVENT,
        REL_NEAR_DUPLICATE,
    ];
    tx.execute("DELETE FROM edges WHERE rel = ANY($1)", &[&managed_rels])
        .await?;
    tx.execute("DELETE FROM person_connections", &[]).await?;
    tx.execute("DELETE FROM life_events", &[]).await?;

    for chunk in life_events.chunks(1_000) {
        let mut ids = Vec::with_capacity(chunk.len());
        let mut titles = Vec::with_capacity(chunk.len());
        let mut starts = Vec::with_capacity(chunk.len());
        let mut ends = Vec::with_capacity(chunk.len());
        let mut places = Vec::with_capacity(chunk.len());
        let mut covers = Vec::with_capacity(chunk.len());
        let mut counts = Vec::with_capacity(chunk.len());
        let mut summaries = Vec::with_capacity(chunk.len());
        for ev in chunk {
            ids.push(ev.id.as_str());
            titles.push(ev.title.as_str());
            starts.push(ev.start_at);
            ends.push(ev.end_at);
            places.push(ev.place_id.as_deref());
            covers.push(ev.cover_asset_id.as_deref());
            counts.push(ev.asset_count);
            summaries.push(ev.summary.as_str());
        }
        let people_json: Vec<serde_json::Value> =
            chunk.iter().map(|ev| json!(ev.people_ids)).collect();
        tx.execute(
            "INSERT INTO life_events
                 (id, title, start_at, end_at, place_id, cover_asset_id, asset_count, people_ids, summary, updated_at)
             SELECT t.id, t.title, t.start_at, t.end_at, t.place_id, t.cover_id, t.cnt,
                    COALESCE(ARRAY(SELECT jsonb_array_elements_text(t.pids)::bigint), '{}'::bigint[]),
                    t.summary, now()
               FROM UNNEST($1::text[], $2::text[], $3::timestamptz[], $4::timestamptz[], $5::text[], $6::text[], $7::int4[], $8::jsonb[], $9::text[])
                 AS t(id, title, start_at, end_at, place_id, cover_id, cnt, pids, summary)
             ON CONFLICT (id) DO UPDATE SET
                 title = EXCLUDED.title,
                 start_at = EXCLUDED.start_at,
                 end_at = EXCLUDED.end_at,
                 place_id = EXCLUDED.place_id,
                 cover_asset_id = EXCLUDED.cover_asset_id,
                 asset_count = EXCLUDED.asset_count,
                 people_ids = EXCLUDED.people_ids,
                 summary = EXCLUDED.summary,
                 updated_at = now()",
            &[&ids, &titles, &starts, &ends, &places, &covers, &counts, &people_json, &summaries],
        )
        .await?;
    }

    for chunk in connections.chunks(1_000) {
        let mut pa = Vec::with_capacity(chunk.len());
        let mut pb = Vec::with_capacity(chunk.len());
        let mut sa = Vec::with_capacity(chunk.len());
        let mut se = Vec::with_capacity(chunk.len());
        let mut fs = Vec::with_capacity(chunk.len());
        let mut ls = Vec::with_capacity(chunk.len());
        let mut places_json = Vec::with_capacity(chunk.len());
        let mut scores = Vec::with_capacity(chunk.len());
        for conn in chunk {
            pa.push(conn.person_a);
            pb.push(conn.person_b);
            sa.push(conn.shared_assets);
            se.push(conn.shared_events);
            fs.push(conn.first_seen);
            ls.push(conn.last_seen);
            places_json.push(json!(conn.top_places));
            scores.push(conn.score);
        }
        tx.execute(
            "INSERT INTO person_connections
                 (person_a, person_b, shared_assets, shared_events, first_seen, last_seen, top_places, score, updated_at)
             SELECT t.pa, t.pb, t.sa, t.se, t.fs, t.ls,
                    COALESCE(ARRAY(SELECT jsonb_array_elements_text(t.tp)), '{}'::text[]),
                    t.sc, now()
               FROM UNNEST($1::bigint[], $2::bigint[], $3::int4[], $4::int4[], $5::timestamptz[], $6::timestamptz[], $7::jsonb[], $8::real[])
                 AS t(pa, pb, sa, se, fs, ls, tp, sc)
             ON CONFLICT (person_a, person_b) DO UPDATE SET
                 shared_assets = EXCLUDED.shared_assets,
                 shared_events = EXCLUDED.shared_events,
                 first_seen = EXCLUDED.first_seen,
                 last_seen = EXCLUDED.last_seen,
                 top_places = EXCLUDED.top_places,
                 score = EXCLUDED.score,
                 updated_at = now()",
            &[&pa, &pb, &sa, &se, &fs, &ls, &places_json, &scores],
        )
        .await?;
    }

    struct PendingEdge {
        src_type: &'static str,
        src_id: String,
        dst_type: &'static str,
        dst_id: String,
        rel: &'static str,
        props: serde_json::Value,
        confidence: f32,
    }

    let mut all_edges: Vec<PendingEdge> = Vec::with_capacity(
        event_inputs.len() + connections.len() + mention_edges.len() + near_dups.len(),
    );

    for ev in &life_events {
        let props = json!({ "event_title": ev.title });
        for asset_id in &ev.asset_ids {
            all_edges.push(PendingEdge {
                src_type: "asset",
                src_id: asset_id.clone(),
                dst_type: "event",
                dst_id: ev.id.clone(),
                rel: REL_IN_EVENT,
                props: props.clone(),
                confidence: 1.0,
            });
        }
    }

    for conn in &connections {
        all_edges.push(PendingEdge {
            src_type: "person",
            src_id: conn.person_a.to_string(),
            dst_type: "person",
            dst_id: conn.person_b.to_string(),
            rel: REL_CO_APPEARS,
            props: json!({
                "shared_assets": conn.shared_assets,
                "shared_events": conn.shared_events,
                "top_places": conn.top_places,
            }),
            confidence: conn.score,
        });
    }

    for ((asset_id, person_id), (conf, sources, matched)) in mention_edges {
        all_edges.push(PendingEdge {
            src_type: "asset",
            src_id: asset_id,
            dst_type: "person",
            dst_id: person_id.to_string(),
            rel: REL_MENTIONS,
            props: json!({
                "sources": sources,
                "matched": matched,
            }),
            confidence: conf,
        });
    }

    for dup in &near_dups {
        all_edges.push(PendingEdge {
            src_type: "asset",
            src_id: dup.src_id.clone(),
            dst_type: "asset",
            dst_id: dup.dst_id.clone(),
            rel: REL_NEAR_DUPLICATE,
            props: json!({
                "similarity": dup.similarity,
                "delta_seconds": dup.delta_seconds,
            }),
            confidence: dup.similarity,
        });
    }

    for chunk in all_edges.chunks(2_500) {
        let mut st = Vec::with_capacity(chunk.len());
        let mut si = Vec::with_capacity(chunk.len());
        let mut dt = Vec::with_capacity(chunk.len());
        let mut di = Vec::with_capacity(chunk.len());
        let mut rels = Vec::with_capacity(chunk.len());
        let mut props = Vec::with_capacity(chunk.len());
        let mut confs = Vec::with_capacity(chunk.len());
        for e in chunk {
            st.push(e.src_type);
            si.push(e.src_id.as_str());
            dt.push(e.dst_type);
            di.push(e.dst_id.as_str());
            rels.push(e.rel);
            props.push(&e.props);
            confs.push(e.confidence);
        }
        tx.execute(
            "INSERT INTO edges (src_type, src_id, dst_type, dst_id, rel, props, confidence)
             SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::jsonb[], $7::real[])
             ON CONFLICT (src_type, src_id, rel, dst_type, dst_id) DO UPDATE SET
                 props = EXCLUDED.props,
                 confidence = EXCLUDED.confidence,
                 created_at = now()",
            &[&st, &si, &dt, &di, &rels, &props, &confs],
        )
        .await?;
    }

    tx.commit().await?;
    drop(c);

    let stats = fetch_stats(pool).await?;
    Ok(RebuildReport {
        stats,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn record_mention(
    acc: &mut HashMap<(String, i64), (f32, Vec<&'static str>, String)>,
    asset_id: &str,
    m: MentionMatch,
    source: &'static str,
) {
    acc.entry((asset_id.to_string(), m.person_id))
        .and_modify(|(conf, sources, matched)| {
            if m.confidence > *conf {
                *conf = m.confidence;
                *matched = m.matched.clone();
            }
            if !sources.contains(&source) {
                sources.push(source);
            }
        })
        .or_insert_with(|| (m.confidence, vec![source], m.matched));
}

/// Checks via `to_regclass` whether `asset_transcripts` exists, and resolves
/// its text column (`text` or `transcript`) so migration 0021 works both
/// standalone and alongside migration 0020.
async fn detect_transcript_text_column(
    c: &deadpool_postgres::Object,
) -> Result<Option<&'static str>> {
    let exists: Option<String> = c
        .query_one("SELECT to_regclass('public.asset_transcripts')::text", &[])
        .await?
        .get(0);
    if exists.is_none() {
        return Ok(None);
    }
    let cols = c
        .query(
            "SELECT column_name
             FROM information_schema.columns
             WHERE table_schema = 'public'
               AND table_name = 'asset_transcripts'
               AND column_name IN ('text', 'transcript')",
            &[],
        )
        .await?;
    let mut has_transcript = false;
    for row in cols {
        let name: String = row.get(0);
        if name == "text" {
            return Ok(Some("text"));
        }
        if name == "transcript" {
            has_transcript = true;
        }
    }
    Ok(has_transcript.then_some("transcript"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ts(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hh, mm, ss).unwrap()
    }

    #[test]
    fn haversine_computes_known_distances() {
        assert!(haversine_km(0.0, 0.0, 0.0, 0.0) < 1e-6);
        // 1 degree of latitude is ~111.19 km.
        let deg_lat = haversine_km(0.0, 0.0, 1.0, 0.0);
        assert!((deg_lat - 111.19).abs() < 0.5);
    }

    #[test]
    fn cluster_life_events_splits_on_time_gap_and_gps_jump() {
        let assets = vec![
            // Cluster 1: 3 assets within 2 hours at same location
            EventAssetInput {
                id: "a1".into(),
                taken_at: ts(2025, 7, 10, 10, 0, 0),
                lat: Some(40.0),
                lon: Some(-74.0),
                favorite: false,
                place_id: Some("10".into()),
                place_name: Some("Harbor Town".into()),
                people_ids: vec![1, 2],
            },
            EventAssetInput {
                id: "a2".into(),
                taken_at: ts(2025, 7, 10, 11, 0, 0),
                lat: Some(40.01),
                lon: Some(-74.01),
                favorite: true,
                place_id: Some("10".into()),
                place_name: Some("Harbor Town".into()),
                people_ids: vec![1],
            },
            EventAssetInput {
                id: "a3".into(),
                taken_at: ts(2025, 7, 10, 12, 0, 0),
                lat: Some(40.02),
                lon: Some(-74.0),
                favorite: false,
                place_id: Some("10".into()),
                place_name: Some("Harbor Town".into()),
                people_ids: vec![2],
            },
            // Noise: 2 assets after a 7-hour gap -> dropped (< 3 assets)
            EventAssetInput {
                id: "b1".into(),
                taken_at: ts(2025, 7, 10, 19, 30, 0),
                lat: Some(40.02),
                lon: Some(-74.0),
                favorite: false,
                place_id: Some("10".into()),
                place_name: Some("Harbor Town".into()),
                people_ids: vec![],
            },
            EventAssetInput {
                id: "b2".into(),
                taken_at: ts(2025, 7, 10, 20, 0, 0),
                lat: Some(40.02),
                lon: Some(-74.0),
                favorite: false,
                place_id: Some("10".into()),
                place_name: Some("Harbor Town".into()),
                people_ids: vec![],
            },
            // Cluster 2: 3 assets only 1 hour later, but > 100 km GPS jump
            EventAssetInput {
                id: "c1".into(),
                taken_at: ts(2025, 7, 10, 21, 0, 0),
                lat: Some(41.5),
                lon: Some(-74.0),
                favorite: false,
                place_id: Some("20".into()),
                place_name: Some("North Ridge".into()),
                people_ids: vec![3],
            },
            EventAssetInput {
                id: "c2".into(),
                taken_at: ts(2025, 7, 10, 21, 30, 0),
                lat: None, // ungeotagged in the middle stays in cluster
                lon: None,
                favorite: false,
                place_id: Some("20".into()),
                place_name: Some("North Ridge".into()),
                people_ids: vec![3],
            },
            EventAssetInput {
                id: "c3".into(),
                taken_at: ts(2025, 7, 10, 22, 0, 0),
                lat: Some(41.51),
                lon: Some(-74.01),
                favorite: false,
                place_id: Some("20".into()),
                place_name: Some("North Ridge".into()),
                people_ids: vec![3],
            },
        ];

        let events = cluster_life_events(&assets);
        assert_eq!(events.len(), 2);

        assert_eq!(events[0].title, "Harbor Town · July 2025");
        assert_eq!(events[0].asset_count, 3);
        assert_eq!(events[0].cover_asset_id.as_deref(), Some("a2"));
        assert_eq!(events[0].people_ids, vec![1, 2]);
        assert_eq!(events[0].place_id.as_deref(), Some("10"));

        assert_eq!(events[1].title, "North Ridge · July 2025");
        assert_eq!(events[1].asset_count, 3);
        assert_eq!(events[1].people_ids, vec![3]);

        // Deterministic IDs across repeated invocations.
        let events_again = cluster_life_events(&assets);
        assert_eq!(events[0].id, events_again[0].id);
        assert_eq!(events[1].id, events_again[1].id);
    }

    #[test]
    fn build_person_connections_enforces_canonical_order_and_scores() {
        let assets = vec![
            AssetPeopleInput {
                asset_id: "x1".into(),
                taken_at: Some(ts(2025, 1, 1, 10, 0, 0)),
                place_name: Some("Central Park".into()),
                people_ids: vec![5, 2, 5],
            },
            AssetPeopleInput {
                asset_id: "x2".into(),
                taken_at: Some(ts(2025, 2, 1, 10, 0, 0)),
                place_name: Some("Central Park".into()),
                people_ids: vec![2, 5, 9],
            },
            AssetPeopleInput {
                asset_id: "x3".into(),
                taken_at: Some(ts(2025, 3, 1, 10, 0, 0)),
                place_name: Some("Pier One".into()),
                people_ids: vec![2, 5],
            },
        ];
        let events = vec![BuiltLifeEvent {
            id: "evt_1".into(),
            title: "Central Park · January 2025".into(),
            start_at: ts(2025, 1, 1, 10, 0, 0),
            end_at: ts(2025, 1, 1, 12, 0, 0),
            place_id: None,
            cover_asset_id: Some("x1".into()),
            asset_count: 3,
            people_ids: vec![2, 5],
            summary: String::new(),
            asset_ids: vec!["x1".into(), "x2".into(), "x3".into()],
        }];

        let conns = build_person_connections(&assets, &events);
        assert_eq!(conns.len(), 3);
        for c in &conns {
            assert!(c.person_a < c.person_b);
            assert!(c.score > 0.0 && c.score <= 1.0);
        }

        let pair_2_5 = conns
            .iter()
            .find(|c| c.person_a == 2 && c.person_b == 5)
            .unwrap();
        assert_eq!(pair_2_5.shared_assets, 3);
        assert_eq!(pair_2_5.shared_events, 1);
        assert_eq!(pair_2_5.first_seen, Some(ts(2025, 1, 1, 10, 0, 0)));
        assert_eq!(pair_2_5.last_seen, Some(ts(2025, 3, 1, 10, 0, 0)));
        assert_eq!(pair_2_5.top_places, vec!["Central Park", "Pier One"]);

        let pair_2_9 = conns
            .iter()
            .find(|c| c.person_a == 2 && c.person_b == 9)
            .unwrap();
        assert!(pair_2_5.score > pair_2_9.score);
    }

    #[test]
    fn mention_index_matches_full_and_unambiguous_names_with_word_boundaries() {
        let persons = vec![
            (1, "SharedFirst SharedLast".into()),
            (2, "SharedFirst OtherLast".into()),
            (3, "OtherFirst SharedLast".into()),
            (4, "UniquePerson".into()),
            (5, "Bo".into()), // < 3 chars, ignored
        ];
        let idx = MentionIndex::from_persons(&persons);

        // Ambiguous tokens ("SharedFirst", "SharedLast") alone do NOT match.
        assert!(
            idx.find_mentions("Met SharedFirst at the station")
                .is_empty()
        );
        assert!(idx.find_mentions("Saw SharedLast near the gate").is_empty());

        // Full name matches with word boundaries, case-insensitively.
        let m1 = idx.find_mentions("Ticket for sharedfirst   sharedlast!");
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].person_id, 1);
        assert_eq!(m1[0].confidence, 1.0);

        // Punctuation between tokens prevents false full-name match.
        assert!(idx.find_mentions("SharedFirst, SharedLast").is_empty());

        // Unambiguous single name matches on word boundaries, not substrings.
        assert!(idx.find_mentions("UniquePersonExtended").is_empty());
        let m4 = idx.find_mentions("Notes from UniquePerson.");
        assert_eq!(m4.len(), 1);
        assert_eq!(m4[0].person_id, 4);
        assert_eq!(m4[0].confidence, 0.9);

        // Short < 3 char name is ignored.
        assert!(idx.find_mentions("Bo was here").is_empty());
    }

    #[test]
    fn find_near_duplicates_respects_time_window_and_similarity_threshold() {
        let assets = vec![
            EmbedAssetInput {
                id: "z_asset".into(),
                taken_at: ts(2025, 5, 1, 12, 0, 0),
                vec: vec![1.0, 0.0, 0.0],
            },
            EmbedAssetInput {
                id: "a_asset".into(),
                taken_at: ts(2025, 5, 1, 12, 2, 0), // 2 min later, cos = 0.995
                vec: vec![0.995, 0.1, 0.0],
            },
            EmbedAssetInput {
                id: "b_asset".into(),
                taken_at: ts(2025, 5, 1, 12, 3, 0), // 3 min later, orthogonal (cos = 0.0)
                vec: vec![0.0, 1.0, 0.0],
            },
            EmbedAssetInput {
                id: "c_asset".into(),
                taken_at: ts(2025, 5, 1, 12, 10, 0), // 10 min later, identical vec -> outside 5m window
                vec: vec![1.0, 0.0, 0.0],
            },
        ];

        let dups = find_near_duplicates(&assets);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].src_id, "a_asset");
        assert_eq!(dups[0].dst_id, "z_asset");
        assert!(dups[0].similarity >= NEAR_DUP_MIN_SIMILARITY);
        assert_eq!(dups[0].delta_seconds, 120.0);
    }
}
