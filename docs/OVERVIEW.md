# Overview

> **Atlas 0.10.0, beta**
> This is a self-hosted homelab platform, published as-is. Everything in the
> repo runs daily on dedicated hardware, and interfaces may evolve between
> releases.

## What's inside

| Directory | What it is |
|---|---|
| [`crates/server/`](../crates/server/) | `atlas-server`: the whole backend in one process. HTTP API on `:8787` (photos, drive, S3 `/s3`, IAM, OpenAPI 3.1, video transcripts, VLM captions, life & relationship graph, grounded `/v1/photos/ask`, system) and ingest workers (thumbnails, metadata, geocoding, drive text, video renditions) |
| [`crates/ml/`](../crates/ml/) | `atlas-ml`: the local GPU model worker. Semantic embeddings through llama.cpp (`WeMM-Embedding-2B`); faces, animals and text on ONNX Runtime (CUDA), grouped into people and pets; paired with local CUDA video ASR (NVIDIA Parakeet TDT 0.6B v3) and VLM scene/document captioning (Qwen3-VL-4B-Instruct) |
| [`crates/render/`](../scripts/render/README.md) | Optional GPU queue with isolated workers, durable manifests, artifact verification and automatic ML pause and resume |
| [`crates/phone/`](../scripts/phone/README.md) | Optional USB Android automation with named devices, scoped clients and exclusive leases |
| [`crates/common/`](../crates/common/) | Shared wire types and models (`AssetTranscript`, `AssetCaption`, search/media/S3 models) |
| [`crates/core/`](../crates/core/) | What server and ML share: database setup, migrations (through `0023`), the job queue protocol, bounded subprocess execution |
| [`crates/cli/`](../crates/cli/) | `atlas`, the standalone CLI (`auth`, `buckets`, `files`, `photos`, `keys`, `accounts`, `openapi`) plus homelab ops (`boot`, `shutdown`, `status`, `deploy`, `connect`, `build`, `dev`, `secrets`). Full table in its [README](../crates/cli/README.md) |
| [`app/`](../app/) | **Atlas**, the native SwiftUI app (one codebase for iOS, iPadOS, and macOS): library, albums, people, places, files, S3 buckets, server telemetry, and search with speech/scene snippet context |
| [`openapi/`](../openapi/) | Code-generated [OpenAPI 3.1 schema](../openapi/openapi.json), served live at `/openapi.json` and verified in CI |
| [`share/`](../share/) | `atlas-share`: the optional Cloudflare Worker + R2 bucket behind share links. `atlas-server` uploads a link's files with [daily request and byte limits](../share/README.md#usage-limits), the Worker serves the page; every link expires within 7 days |
| [`db/`](../db/) | Postgres 17 + `pgvector` + `pg_trgm` in Docker, and the schema migrations |
| [`builder/`](../builder/) | The images `atlas build` / `atlas dev` run in: one [universal Dockerfile](../builder/universal/Dockerfile) with three targets (`build`, `dev`, `mobile`), base-pinned |
| [`proxy/`](../proxy/) | Base configs for the dev-subdomain proxy (host Caddy + named Cloudflare Tunnel) behind `atlas dev --public` URLs; installed by [`scripts/proxy/`](../scripts/proxy/) |
| [`scripts/`](../scripts/) | The service units and their installer ([`atlas/`](../scripts/atlas/)), and server upkeep: [health check](../scripts/healthcheck/), [firewall](../scripts/firewall/), [disk guard](../scripts/disk-guard/), [Postgres backups](../scripts/pg-backup/), [bulk backup](../scripts/bulk-backup/), [GitHub sync](../scripts/github-sync/), [agentbrain sync](../scripts/agentbrain-backup/), [mail alerts](../scripts/alerts/), [motd status](../scripts/motd/), [power oneshots](../scripts/power/), [power-button gesture](../scripts/power-button/), [dev-subdomain proxy](../scripts/proxy/) |
| [`security-reviews/`](../security-reviews/) | Tracked security, architecture, and operations audit register (`INDEX.md`, `QUEUE.md`, findings, PASS statements), verified in CI |
| [`docs/`](.) | [SETUP.md](SETUP.md), the from-scratch guide, and the [design reference](apple-design-guidelines.md) the app is built against |

## Architecture

```
 Mac ──ssh/WoL──▶ ┌──────────────── server ─────────────────┐
 (cli)            │ atlas-server :8787  API + ingest workers │
                  │      │  ▲                                │
 iPhone ─tailnet─▶│      ▼  │ jobs, vectors                  │
 (Atlas app)      │ Postgres 17 + pgvector (Docker)          │
                  │      ▲                                   │
                  │ atlas-ml :8786  embeddings, faces (GPU)  │
 Internet ───CF──▶│ Caddy :8080 ← Cloudflare Tunnel (dev)    │
                  └──────────────────────────────────────────┘
                         │ uploads share links
                         ▼
 Recipients ──────▶ atlas-share (Cloudflare Worker + R2), optional
```

Everything meets on your private tailnet, except `atlas dev --public` URLs,
which use an outbound Cloudflare Tunnel. The server sleeps until woken.

## How it stays fast

- **The timeline is precomputed.** The server holds every month of the
  library as a ready-to-send gzip body with a validator. The app lays out the
  whole grid from a 6 KB index and keeps months on disk; a refresh fetches
  only months whose validator changed, and an unchanged one costs a 304.
- **Media URLs are immutable.** Assets are addressed by the SHA-256 of their
  bytes, so thumbnails and originals are cached forever and never revalidated.
- **Search is an exact scan in memory.** Every asset vector sits in one
  contiguous matrix in the server; a query is embedded on the GPU (about
  15 ms) and compared against all of them (a few ms), with no approximate
  index and no recall gap.
- **Uploads stream.** A body is hashed while it is written to disk; a
  multi-gigabyte video costs one buffer of memory on either side.
- **Work is queued, not awaited.** An upload returns as soon as the bytes are
  safe; thumbnails, metadata, places, embeddings, faces and video renditions
  follow from a crash-safe queue in Postgres (`FOR UPDATE SKIP LOCKED`,
  heartbeats, backoff).
- **Large videos get a streaming rendition** (1080p HEVC, encoded on the GPU
  where there is one), so a 4K recording starts instantly over a home uplink.

## Intelligence, Graph & Grounded Reasoning (v0.7.0 / v0.8.0)

Atlas layers four local, privacy-preserving intelligence subsystems on top of
Postgres 17 so every photo, video, spoken sentence, document, person, and trip
is searchable and cross-linked without external cloud APIs:

### Video Speech Transcription

- **Local CUDA ASR**: spoken audio in videos is transcribed locally with
  **NVIDIA Parakeet TDT 0.6B v3** (CUDA), producing full text, detected
  language, duration, and timestamped segments (`start_s`, `end_s`, `text`).
- **Storage & indexes** (`db/migrations/0020_asset_transcripts.sql`): stored in
  `asset_transcripts` with a multilingual (`simple`) GIN full-text index
  (`asset_transcripts_fts_idx`) and a `pg_trgm` trigram GIN index
  (`asset_transcripts_trgm_idx`) for substring, compound-word, and fuzzy
  speech search.
- **API & search**: `GET /v1/assets/{id}/transcript` and
  `PUT /v1/assets/{id}/transcript` read and upsert transcripts (validating
  non-empty `model`, non-negative finite `duration_s`, and ordered segment
  timestamps). `/v1/search` returns transcript matches in a `transcript_snippets`
  map keyed by asset ID. `/v1/media/search` includes `transcript_snippet` on
  each matching item.

### Local VLM Scene & Document Intelligence

- **Local CUDA VLM**: photos, screenshots, and scanned documents are analyzed
  locally with **Qwen3-VL-4B-Instruct** (CUDA), producing dense scene and
  document descriptions, a `scene_type`, normalized `tags`, and structured JSON
  `entities`.
- **Storage & indexes** (`db/migrations/0022_asset_captions.sql`): stored in
  `asset_captions` with an `IMMUTABLE` FTS expression index over caption + tags
  (`asset_captions_fts_idx`), a `pg_trgm` trigram index
  (`asset_captions_trgm_idx`), and a GIN tag array index
  (`asset_captions_tags_idx`).
- **API & search**: `GET /v1/assets/{id}/caption` and
  `PUT /v1/assets/{id}/caption` read and upsert captions (normalizing and
  deduplicating tags and validating object-shaped `entities`). `/v1/search`
  returns caption and tag matches in a `caption_snippets` map keyed by asset ID.
  `/v1/media/search` includes `caption_snippet` on each matching item.

### Life & Relationship Graph

- **Schema** (`db/migrations/0021_life_graph.sql`): adds `life_events`
  (chronological trip and chapter clusters with `title`, `start_at`, `end_at`,
  `place_id`, `cover_asset_id`, `asset_count`, `people_ids`, and `summary`) and
  `person_connections` (pairwise `shared_assets`, `shared_events`,
  `first_seen`, `last_seen`, `top_places`, and affinity `score`), plus fast
  `edges` indexes on `(rel, src_id)` and `(rel, dst_id)`.
- **Edge types**: maintains typed cross-domain edges for `co_appears_with`,
  `mentions` (people referenced in OCR text or video speech transcripts),
  `in_event`, and `near_duplicate`.
- **HTTP API**:
  - `GET /v1/graph/stats` — edge counts by relation type plus total
    `life_events` and `person_connections`.
  - `GET /v1/graph/person/{id}` — top `co_appears_with` connections, top
    places, life events, and OCR/speech mentions for a person.
  - `GET /v1/graph/events` — paginated life events (`limit`, `offset`) with
    cover asset, place metadata, people summaries, and asset counts.
  - `POST /v1/graph/rebuild` — idempotent full graph rebuild returning updated
    counts and timing.
- **Search boost**: `/v1/search` queries `asset_ids_for_graph_query` to boost
  assets linked via `mentions`, shared `life_events`, and event summaries.

### Grounded Multi-Hop Memory & Reasoning

- **Endpoint**: `GET /v1/photos/ask?q=...&limit=...` and
  `POST /v1/photos/ask` (`{ "query": "...", "limit": 20 }`).
- **Zero-hallucination execution**: parses natural-language memory questions
  against the library's live lexicon (people, places, albums, dates/seasons)
  and traverses faces, `person_connections`, `life_events`, `mentions`,
  `near_duplicate`, OCR (`asset_text`), timestamped video speech
  (`asset_transcripts`), and VLM captions (`asset_captions`) in parallel.
- **Structured response**: returns `query`, `answer`, `total_matches`,
  `citations` (each with `asset_id`, `media_type`, `taken_at`, `place`,
  `people`, `reasons`, optional `snippet`, `timestamp_s`, and `score`),
  `related_people`, and `related_events`.

### Apple App (iOS, iPadOS, macOS)

The unified SwiftUI app in `app/` received a full concurrency, security,
search, and UI audit:

- **Thread safety & concurrency**: `AtlasAuth.token`, `DisplayColor.space`, and
  `MediaStore.thumbRemoved` are synchronized with `Mutex`; shared
  `JSONDecoder`/`JSONEncoder` statics were replaced with per-call instances;
  `Machine` WebSocket JSON decoding moved off `MainActor`; `PHImageManager`
  continuations are guarded against double-resume; `MediaCache.onDecodeQueue`
  checks `Task` cancellation.
- **Security & reliability**: atomic Keychain updates (`kSecMatchLimitOne`);
  Drive download filenames sanitized against path traversal; `URLComponents`
  for search query encoding; bounds-checked `AssetColumns.assets` and MP4
  `moov` box offsets; fixed `WidgetShelf` background client URLs; division-by-zero
  and `NaN` guards in scrubbers/formatters; Observer and prefetch cleanup on
  teardown/`deinit`.
- **Search & UI**: in-flight search tasks cancel on each keystroke without
  tearing down `UICollectionView`; backwards-compatible decoding for
  `transcript_snippets` and `caption_snippets` surfaces matched speech and
  scene context subtly in Search, Viewer, and InfoSheet on iOS and macOS;
  unused views/parameters were removed and sparkle icons replaced with native
  SF Symbols.

## Security

Nothing is port-forwarded to the internet. The one HTTP service is firewalled
to loopback + tailnet by nftables and takes a bearer token on every route
except `/health`; everything else is confined by the address it binds.
`atlas dev --public` is the deliberate internet path: an outbound tunnel, not
an open port. Details: [SETUP.md, security model](SETUP.md#security-model).

## Language

Docs, the CLI and the app's UI are English.

## Systemd units

Units under `scripts/` ship with the placeholder `SET-BY-INSTALLER` for the
account and home directory. The `install.sh` scripts (via
[`scripts/lib/install-unit.sh`](../scripts/lib/install-unit.sh)) replace it
with the installing user and `$HOME`, and expect the repo at `~/atlas`. If you
copy a unit by hand, replace it yourself.
