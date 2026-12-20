# Changelog

All notable changes to Atlas are documented in this file.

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
