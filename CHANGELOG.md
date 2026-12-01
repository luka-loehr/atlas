# Changelog

All notable changes to Atlas are documented in this file.

## [Unreleased]

### Added
- Hard software-enforced daily R2/Worker spend caps (`<$10/mo` ceiling) in `atlas-server` (`crates/server/src/share/remote.rs`) and Cloudflare Worker rate limits + bounded cron sweep in `atlas-share` (`share/`).
- Password-protected share link cover toggle (`show_cover`, `cover_asset_id`) across server, Postgres schema, and SwiftUI app.
- Expanded open-source `README.md` with architecture overview, comparison matrix, CLI/S3 quick start, and AI-agent docs links.

### Fixed
- `atlas-server.service` now waits for `/srv/bulk` (`RequiresMountsFor=/srv/bulk`) before starting on boot.
- `atlas-agentbrain-backup` now validates `agentbrain-e2ee-backup/1` envelope counts (`.e2ee_envelopes`).
- Power management `atlas-rtcwake` weekday/weekend auto-boot schedule (`06:30` weekdays, `08:00` weekends).

## [0.6.0] - 2026-11-27

### Added
- Full AWS S3 wire protocol at `/s3` (`ListObjectsV2`, streaming `Range` `206`, Multipart Uploads, `CopyObject`, batch `DeleteObjects`, SigV4 headers & presigned URLs) and native `/v1/buckets/*` REST API.
- Unified `media` and `files` buckets bidirectionally synced with Photos and Drive alongside custom buckets.
- Multi-account IAM (`admin`, `member`, `service`), `ATLK…`/`atls_…` keypairs sealed at rest with AES-256-GCM (HKDF-SHA256), per-bucket allowlists, granular scopes, instant revocation, and sharded per-key token-bucket rate limits.
- Developer Media Search API (`/v1/media/search`, `/v1/media/similar/{id}`) and code-generated OpenAPI 3.1 schema (`/openapi.json`).
- Revamped standalone `atlas` CLI (`auth`, `buckets`, `files`, `photos`, `keys`, `accounts`, `openapi`) working over HTTP without SSH.
- Native SwiftUI onboarding animations and unified iOS/iPadOS/macOS app updates.
- Tracked `security-reviews/` audit register with 14 security/quality findings resolved and verified.
