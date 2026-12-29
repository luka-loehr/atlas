# Changelog

All notable changes to Atlas are documented in this file.

## [Unreleased]

### Rendering and phone automation
- Both APIs reopen their listeners when Tailscale recreates its Linux network interface. Running jobs and phone leases stay in the same process. Clients can reconnect once the configured address returns.
- The render API keeps queued jobs accessible during a failed ML handoff. Clients can check status or cancel while the scheduler retries.

## [0.11.0] - 2026-12-29

### Rendering
- Custom jobs can report the current phase, completed frames and last verified frame. Older text updates still work. Atlas ignores malformed JSON and stale sequence numbers.
- Job lists and status show an estimated queue position and the reason a job is waiting. The CLI shows both during `render wait`.

### Sharing
- Persist daily admin request and upload counters across server restarts. Bound upload retries, progress updates, browser polling and storage listings. These limits cover Atlas operations only.
- **Upgrading from 0.10.0.** The installer restarts PostgreSQL, the server and ML. Schedule a maintenance window or verify a replacement listener can take traffic before draining the old one. The first upgrade cannot recover prior in-memory usage. Plan the cutover at a UTC day boundary and verify that all three counters persist across a subsequent same-day restart.

## [0.10.0] - 2026-12-27

Atlas Files can show which folders use the most space, preview a sync and verify transferred bytes. The Apple apps handle large libraries more smoothly, and iOS checks stored originals before offering to free space.

### What changed

- **Files** adds `atlas files du`, complete paginated listings and resumable grouped views. Sync can check content before replacing local copies or pruning old files.
- **Drive** batches catalog updates, makes folder changes atomic and uses indexed lookups. The Mac app retries failed listings and guards against partial deletions.
- **Photos** verifies stored originals on demand. iOS limits cleanup to eligible single-resource items. Grid caching and thumbnail loading do less repeated work.
- **Search** returns Unicode-safe excerpts and limits speech citations to matching timestamps. Cancelled searches release the embedding model.
- **Rendering** avoids loading artifact lists for queue snapshots and checks disk space before downloads. A renewable lease distinguishes planned ML pauses from service failures.
- **Phone automation** validates staged settings before applying them and checks available space for media with a known size.
- **Sharing** checks stored sizes before resuming uploads and builds valid ZIP archives when only some items carry checksums.
- **Networking** lets Files and S3 clients save an explicit Tailscale proxy in `~/.config/atlas/env` and use HTTP, HTTPS, SOCKS5 or SOCKS5H.
- **Backups** compare restored tables with counts from the exact database snapshot. Bulk backups enforce one pruning limit per run and check removal totals before deleting retired mirrors.
- **Apple apps** include grid cache files in storage totals and reject invalid demo folder moves before changing the selection.
- **Operations** reports storage pools separately, checks all four service states, and validates proxy settings before switching configurations. The OpenAPI schema now declares required path parameters.

## Follow-up to 0.9.0 - 2026-12-27

### Changed
- `atlas files sync` checks sizes before hashing and transfers up to eight files concurrently by default. Choose a limit from 1 to 32 with `-j`. A failed transfer stops new work, lets active transfers finish their cleanup and skips deletion. Host status checks start fewer processes. [#87](https://github.com/luka-loehr/atlas/pull/87)
- `atlas doctor` runs remote checks in a single SSH session and reports missing disk data. Public hosting checks are optional without `ATLAS_DEV_DOMAIN`. Set `ATLAS_TAILSCALE_PROXY` explicitly for a userspace Tailscale HTTP proxy. Other hosts retain the system proxy settings. [#85](https://github.com/luka-loehr/atlas/pull/85)
- Photo covers refresh in the background after the first load. Atlas scores multiple prompts in one pass over the library. [#88](https://github.com/luka-loehr/atlas/pull/88)
- Video poster and preview jobs bound FFmpeg and x265 thread counts to leave CPU time for other work. [#84](https://github.com/luka-loehr/atlas/pull/84)
- Development and test builds retain workspace line numbers with less debug data. macOS CI skips unrelated changes, and the review validator reuses parsed records. [#82](https://github.com/luka-loehr/atlas/pull/82) [#83](https://github.com/luka-loehr/atlas/pull/83) [#86](https://github.com/luka-loehr/atlas/pull/86)

## [0.9.0] - 2026-12-27

### Added
- [GPU render queue](scripts/render/README.md) with a Tailscale-only Rust API and `atlas render`. The queue persists submissions, rotates between owners and admits work according to GPU memory, host memory, temperature and storage. It can stop a running Atlas ML service for a batch and restart it once idle.
- Offline workers for Blender Cycles OptiX, EEVEE, FFmpeg, Remotion, hardware-accelerated Chromium, Python, Node.js, shell and native code. Blender supports persistent parallel workers, concurrent encoding and checked PNG checkpoints. Clients can fetch partial results, verify SHA-256 digests and explicitly purge completed jobs.
- [Smartphone Automation API](scripts/phone/README.md) and `atlas phone` for named USB Android devices. Each device has an exclusive renewable lease, package allowlist and connection status. The API supports touch input, app control, screenshots, UI XML, screen recording and media transfer.
- Separate credentials and source-IP checks for both optional services, scoped to job owners or assigned devices. Both installers use systemd.

### Changed
- Added JPEG XL preview decoding and upload recognition, plus asynchronous outbound connector webhooks.
- Reduced redundant work in asset repair, text extraction, person cover selection and face grouping.
- Fixed integer overflow in the demo renderer and restarted backup pagination on HTTP 409.

## [0.8.0] - 2026-12-21

### Added
- **Video Speech Transcription** (`db/migrations/0020_asset_transcripts.sql`, `crates/server/src/photos/assets/transcript.rs`): local CUDA ASR pipeline support for **NVIDIA Parakeet TDT 0.6B v3**, storing multilingual spoken transcripts and timestamped segments in `asset_transcripts` with PostgreSQL `simple` FTS (`asset_transcripts_fts_idx`) and `pg_trgm` trigram (`asset_transcripts_trgm_idx`) indexes; exposed via `GET`/`PUT /v1/assets/{id}/transcript` and integrated into `/v1/search` and `/v1/media/search` with matched `transcript_snippets`.
- **Life & Relationship Graph** (`db/migrations/0021_life_graph.sql`, `crates/server/src/graph/`): cross-domain graph engine building `life_events` (chronological trips/chapters with cover asset, place, people, and summary), `person_connections` (shared assets/events, first/last seen, top places, affinity score), and typed `edges` (`co_appears_with`, `mentions` extracted from OCR and video speech, `in_event`, `near_duplicate`); exposed via `GET /v1/graph/stats`, `GET /v1/graph/person/{id}`, `GET /v1/graph/events`, and `POST /v1/graph/rebuild`, with graph-backed search boosting.
- **Local VLM Scene & Document Intelligence** (`db/migrations/0022_asset_captions.sql`, `crates/server/src/photos/assets/caption.rs`): local CUDA vision-language captioning support for **Qwen3-VL-4B-Instruct**, storing dense scene/document captions, `scene_type`, normalized `tags`, and structured JSON `entities` in `asset_captions` with PostgreSQL FTS (`asset_captions_fts_idx`), `pg_trgm` trigram (`asset_captions_trgm_idx`), and GIN tag (`asset_captions_tags_idx`) indexes; exposed via `GET`/`PUT /v1/assets/{id}/caption` and fused into search with matched `caption_snippets`.
- **Grounded Multi-Hop Memory & Reasoning** (`crates/server/src/photos/ask.rs`): new `GET`/`POST /v1/photos/ask` API answering natural-language questions strictly from real Postgres facts (zero hallucination) by traversing faces, `person_connections`, `life_events`, `mentions`, OCR, timestamped speech transcripts (`timestamp_s`), and VLM captions in parallel, returning `answer`, `total_matches`, `citations`, `related_people`, and `related_events`.

### Changed & Fixed
- **Swift App Audit & Upgrade (iOS, iPadOS, macOS)** (`app/`):
  - Fixed thread-safety and concurrency issues: synchronized `AtlasAuth.token`, `DisplayColor.space`, and `MediaStore.thumbRemoved` with `Mutex`; replaced shared `JSONDecoder`/`JSONEncoder` statics with per-call instances; moved `Machine` WebSocket JSON decoding off `MainActor`; guarded `PHImageManager` continuation against double-resume; respected `Task` cancellation in `MediaCache.onDecodeQueue`.
  - Hardened security and reliability: atomic Keychain updates with `kSecMatchLimitOne`; sanitized Drive download filenames against path traversal; used `URLComponents` for search query encoding; bounds-checked `AssetColumns.assets` and MP4 `moov` box offsets; fixed `WidgetShelf` background task client URL construction; guarded division-by-zero and `NaN` in scrubbers and formatters; cleaned up `NotificationCenter` observers and prefetch tasks on teardown/`deinit`.
  - Upgraded search UX and performance: cancelled in-flight search tasks on keystrokes in iOS `SearchScreen`; avoided tearing down `UICollectionView` on every search result; added backwards-compatible decoding for optional `transcript_snippets` and `caption_snippets` from `/v1/search` and surfaced matched speech/scene context subtly in Search, Viewer, and InfoSheet on iOS and macOS.
  - Removed dead code and polished UI: dropped unused dim `UIView` from `PhotoCell`, unused parameters in `DemoRenderer`, stale image state in `Thumb`/`CoverImage`, and replaced sparkle icons with native SF Symbols.
- **Docs & Operational Scripts Audit**:
  - Updated `README.md`, `docs/OVERVIEW.md`, `docs/SETUP.md`, and `scripts/README.md` for Atlas v0.7.0 / v0.8.0 intelligence, graph, and Apple app features, and synced `scripts/README.md` with the current RTC wake schedule and macOS DMG/Sparkle release flow.
  - Hardened `scripts/takeout-transfer.sh` (`rsync -s --` and `ssh --` option/argument quoting) and added `EXIT` temp-directory cleanup traps to `scripts/atlas/models.sh`.

## [0.6.3] - 2026-12-20

### Fixed
- Prevented the hourly ingest check-up (`crates/server/src/jobs/heal.rs`) from re-queueing duplicate `thumb`, `embed`, `faces`, and `geocode` jobs for assets that already have completed thumbnails, current-model embeddings, detected faces, or place edges when historical `ingest_jobs` rows are absent.
- Added regression test coverage for pre-indexed assets in `jobs::heal::tests::missing_jobs_are_queued_and_orphans_dropped`.

## [0.6.2] - 2026-12-19

### Added
- Partial-name, surname, middle-name-skipping, umlaut/digraph folding (`ö`/`oe`/`o`, `ä`/`ae`/`a`, `ü`/`ue`/`u`, `ß`/`ss`), and multi-person query parsing in Photos search (`crates/server/src/photos/search/parse.rs`), with generation-counted instant lexicon invalidation on person and album edits.
- Streaming S3 object upload and multipart assembly (`crates/server/src/storage/objects.rs`, `multipart.rs`) replacing full-body memory buffering.
- Unified GitHub release notes template (`.github/RELEASE_NOTES_TEMPLATE.md` and `.github/release.yml`).

### Changed & Fixed
- Hardened Photos search query parsing so short common words do not hijack semantic queries as partial person matches, preserved original umlauts/`ß` in OCR and semantic search text, fixed 3-word middle-name skipping, added `Jänner` + umlaut country folding, and prioritized parsed people/places/albums in suggestion rails.
- Fixed person merge (`crates/server/src/photos/people.rs`) to preserve `is_me` and `display_name` and clear target vetoes; added HNSW partial-index usage and SQL veto filtering in `atlas-ml` face assignment, and guarded face grouping attach against concurrent merges.
- Bounded `atlas-ml` video/HDR decoding concurrency (`MAX_READERS = 2`, `-threads 2 -filter_threads 2` in `crates/ml/src/pixels.rs`) to prevent host swap/PSI spikes during heavy backfills.
- Hardened `scripts/agentbrain-backup/pull.sh` against HTTP 429 budget caps and redundant unpaginated 413 probes.
- Fixed `crates/cli/tests/cli_api_s3.rs` to assert `CARGO_PKG_VERSION` instead of a hardcoded version string, and synced `openapi/openapi.json` to `0.6.2`.

## [0.6.1] - 2026-12-11

### Added
- Compact four-line SSH login status banner and CLI (`scripts/motd` / `atlas-status`, supporting `--plain` and `--json`) reporting CPU/GPU temps, RAM/zram/PSI, mounts and backup snapshots, systemd/port health, optional VM counts, and pending kernel reboots in `<100 ms`.
- Incremental + parallel hourly GitHub mirror (`scripts/github-sync`): skips unchanged repositories via API `pushed_at` + `default_branch` state (with staggered 24-hour full re-verification) and fetches changed repositories in parallel (`GITHUB_SYNC_JOBS`, default 6) without touching idle working trees.
- Offline App Store Demo Mode (`Try Demo`) across iOS, iPadOS, and macOS with realistic sample photos, albums, semantic search, Drive files, and S3 buckets without touching real server credentials.
- `atlas://search?q=...` deep link handling on iOS and macOS, plus `atlas://photo/<id>` on macOS.
- Optional EdDSA JWT SSO authentication in `atlas-server` verified against a cached JWKS endpoint (`ATLAS_SSO_JWKS_URL`, `ATLAS_SSO_ISSUER`, `ATLAS_SSO_AUDIENCE`, `ATLAS_SSO_ALLOWED_SUBS`).
- Password-protected share link cover toggle (`show_cover`, `cover_asset_id`) and photo rotation API across server, Postgres schema, and SwiftUI app.
- Hard software-enforced daily R2/Worker spend caps (`<$10/mo` ceiling) in `atlas-server` (`crates/server/src/share/remote.rs`) and Cloudflare Worker rate limits + bounded cron sweep in `atlas-share` (`share/`).
- Hardened `scripts/release-mac.sh` for universal and `arm64` DMG packaging alongside Sparkle `appcast.xml`.

### Changed & Fixed
- `atlas-ml` now passes `--load-mode none` to `llama-server` (`crates/ml/src/embedder/mod.rs`) so all embedding layers load directly into GPU VRAM without pinning a multi-gigabyte `mmap` file cache in host memory, and isolates vision ONNX sessions in an on-demand worker process (`ort` `2.0.0-rc.15`).
- `atlas-server.service` waits for `/srv/bulk` (`RequiresMountsFor=/srv/bulk`) before starting on boot.
- `atlas-agentbrain-backup` validates `agentbrain-e2ee-backup/1` envelope counts (`.e2ee_envelopes`).
- Power management `atlas-rtcwake` weekday/weekend auto-boot schedule (`06:30` weekdays, `08:00` weekends).

## [0.6.0] - 2026-11-27

### Added
- Full AWS S3 wire protocol at `/s3` (`ListObjectsV2`, streaming `Range` `206`, Multipart Uploads, `CopyObject`, batch `DeleteObjects`, SigV4 headers & presigned URLs) and native `/v1/buckets/*` REST API.
- Unified `media` and `files` buckets bidirectionally synced with Photos and Drive alongside custom buckets.
- Multi-account IAM (`admin`, `member`, `service`), `ATLK...`/`atls_...` keypairs sealed at rest with AES-256-GCM (HKDF-SHA256), per-bucket allowlists, granular scopes, instant revocation, and sharded per-key token-bucket rate limits.
- Developer Media Search API (`/v1/media/search`, `/v1/media/similar/{id}`) and code-generated OpenAPI 3.1 schema (`/openapi.json`).
- Revamped standalone `atlas` CLI (`auth`, `buckets`, `files`, `photos`, `keys`, `accounts`, `openapi`) working over HTTP without SSH.
- Native SwiftUI onboarding animations and unified iOS/iPadOS/macOS app updates.
- Tracked `security-reviews/` audit register with 14 security/quality findings resolved and verified.
