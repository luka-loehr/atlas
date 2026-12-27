![Atlas Banner](.github/assets/banner.png)

# Atlas — Self-Hosted Photo Library, S3 Object Store & Personal Drive

[![Rust](https://img.shields.io/badge/Rust-server%20%26%20CLI-DEA584?style=flat&logo=rust&logoColor=white)](https://www.rust-lang.org) [![Swift](https://img.shields.io/badge/SwiftUI-iOS%20%26%20Mac%20app-F05138?style=flat&logo=swift&logoColor=white)](https://developer.apple.com/swiftui/) [![Postgres](https://img.shields.io/badge/Postgres%2017-pgvector-4169E1?style=flat&logo=postgresql&logoColor=white)](https://github.com/pgvector/pgvector) [![OpenAPI 3.1](https://img.shields.io/badge/OpenAPI-3.1-6BA539?style=flat&logo=openapiinitiative&logoColor=white)](openapi/openapi.json) [![Docs](https://img.shields.io/badge/Docs-atlas.lukaloehr.com-0EA5E9?style=flat)](https://atlas.lukaloehr.com/docs) [![License: MIT](https://img.shields.io/badge/License-MIT-orange?style=flat)](LICENSE)

**Atlas** is an open-source, self-hosted photo library, AWS S3-compatible object store, and personal drive built in Rust for a single home server — paired with one native SwiftUI app for iPhone, iPad, and Mac, a standalone Rust CLI, and local GPU semantic search.

- **Docs & AI Agent Setup**: [atlas.lukaloehr.com/docs](https://atlas.lukaloehr.com/docs) · [`llms.txt`](https://atlas.lukaloehr.com/docs/llms.txt) · [`openapi.json`](openapi/openapi.json)
- **Zero-cloud default**: runs on your own hardware over Tailscale; optional Cloudflare Worker share links include hard software-enforced spend caps (`<$10/mo` worst-case ceiling).

---

## Why Atlas?

Most homelabs end up stitching together three separate stacks (a photo server, an object store, and a file drive) with web wrappers on iOS and macOS. Atlas unifies them into one fast Rust binary, one Postgres 17 + `pgvector` database, and one native Apple app.

| Capability | Atlas | Immich | MinIO | Nextcloud |
| --- | --- | --- | --- | --- |
| **Native SwiftUI iOS / iPadOS / macOS app** | Yes (single codebase) | Mobile (Flutter) / Web | No | Partial / Web |
| **Local GPU search, faces, pets, OCR, ASR & VLM** | Yes (`wemm2b`, SCRFD, AdaFace, PP-OCRv6, Parakeet TDT 0.6B v3, Qwen3-VL-4B) | Yes (CLIP + faces) | No | Plugin |
| **Life & relationship graph + grounded `/v1/photos/ask`** | Yes (`life_events`, `person_connections`, multi-hop citations) | No | No | No |
| **AWS S3 wire protocol (`/s3`, SigV4, multipart)** | Yes (built-in) | No | Yes | External |
| **Unified `media` + `files` buckets + custom buckets** | Yes (bi-directional sync) | No | Buckets only | No |
| **Scoped IAM keys (`ATLK…`) + per-key rate limits** | Yes (AES-256-GCM at rest) | API keys | Yes | App passwords |
| **Developer media search API + OpenAPI 3.1** | Yes (`/v1/media/search`, `/openapi.json`) | REST | No | WebDAV |
| **Sleep-friendly share links (works when server sleeps)** | Yes (Cloudflare R2 Worker, 7-day max) | Needs online server | Presigned | Needs online server |
| **Single Rust backend + Postgres 17** | Yes | Node + Python + Redis + Postgres | Go | PHP + DB + Redis |

---

## Architecture

```text
iPhone / iPad / Mac (SwiftUI)  ──┐
Standalone CLI (`atlas`)       ──┼── Tailscale ──► atlas-server (Rust/axum :8787)
S3 Clients (awscli, rclone)    ──┘                   ├── Postgres 17 + pgvector (metadata, vectors, FTS/trigram, life graph, IAM)
                                                     ├── Local Storage (/srv/bulk: photos, drive, S3 blobs)
                                                     ├── Local GPU ML (WeMM-2B, faces, pets, OCR, Parakeet ASR, Qwen3-VL)
                                                     └── Optional: atlas-share (Cloudflare Worker + R2, 7d TTL)
```

---

## Key Features

- **[GPU render queue](scripts/render/README.md)** — submit a project with `atlas render`, monitor progress, resume compatible Blender frames and retrieve verified outputs. An optional Linux worker can pause Atlas ML while it uses the GPU.
- **[Smartphone Automation API](scripts/phone/README.md)** — use `atlas phone` to lease a named USB Android device, control test apps, inspect UI, capture video and hand off media. The two optional APIs have separate Tailscale listeners, client credentials and installation steps.

- **Photo library & instant timeline** — precomputed compressed timeline, on-device tile cache (zero blank frames at any scroll speed), albums, people, pets, places, favorites, archive, locked album, and trash.
- **Search that understands natural language** — `"alex and sam at the beach"`, `"rex in spain"`, `"summer 2024 videos"`: combines structured filters (people, pets, places, dates, video) with 2048-d `wemm2b` visual embeddings, full-resolution OCR, video speech transcripts, VLM scene captions, and life-graph boosts.
- **Full-resolution faces, pets & text** — every photo at full resolution and ~1 fps of every video; detects group faces, distinguishes individual dogs and cats, and indexes signs, screenshots, and documents.
- **Video Speech Transcription** — local CUDA ASR with **NVIDIA Parakeet TDT 0.6B v3**, stored with timestamped segments in `asset_transcripts` (PostgreSQL `simple` FTS + `pg_trgm` trigram indexes), managed via `GET`/`PUT /v1/assets/{id}/transcript`, and surfaced directly in photo/video search and playback.
- **Local VLM Scene & Document Intelligence** — local CUDA vision-language captioning with **Qwen3-VL-4B-Instruct**, storing dense scene/document captions, `scene_type`, normalized `tags`, and structured `entities` in `asset_captions` (FTS + trigram + GIN tag indexes), managed via `GET`/`PUT /v1/assets/{id}/caption` and fused into search.
- **Life & Relationship Graph** — idempotent graph engine building `life_events` (chronological trips and chapters), `person_connections` (shared assets, events, top places, affinity score), and typed cross-domain edges (`co_appears_with`, `mentions` from OCR and video speech, `in_event`, `near_duplicate`), exposed at `GET /v1/graph/stats`, `GET /v1/graph/person/{id}`, `GET /v1/graph/events`, and `POST /v1/graph/rebuild`.
- **Grounded Multi-Hop Memory & Reasoning (`GET`/`POST /v1/photos/ask`)** — answers natural-language memory questions strictly from real Postgres facts with zero hallucination by traversing faces, `person_connections`, `life_events`, `mentions`, OCR, timestamped speech transcripts, and VLM captions in parallel, returning a grounded answer with asset citations (`timestamp_s`, `snippet`, `reasons`), `related_people`, and `related_events`.
- **Native SwiftUI App (iOS, iPadOS, macOS)** — single SwiftUI codebase with `Mutex`-synchronized auth/color/cache state, off-MainActor WebSocket decoding, atomic Keychain updates, path-traversal-hardened Drive downloads, cancelled in-flight search without collection-view teardown, and subtle matched speech/scene snippet context across Search, Viewer, and InfoSheet.
- **AWS S3-compatible object storage (`/s3`)** — `ListObjectsV2`, streaming `Range` (`206`), Multipart Uploads, `CopyObject`, batch `DeleteObjects`, SigV4 headers and presigned URLs, plus native `/v1/buckets/*` REST endpoints. Built-in `media` and `files` buckets stay bidirectionally synced with Photos and Drive alongside custom buckets.
- **Accounts, scoped IAM keys & rate limits** — `admin`, `member`, and `service` accounts; `ATLK…` / `atls_…` keypairs sealed at rest with AES-256-GCM (HKDF-SHA256); per-bucket allowlists, granular scopes (`read`, `write`, `delete`, `media:search`, `admin`), instant revocation, and sharded per-key token-bucket rate limits.
- **Developer Media API & OpenAPI 3.1** — structured `/v1/media/search` and `/v1/media/similar/{id}` backed by a code-generated [OpenAPI 3.1 schema](openapi/openapi.json) served live at `/openapi.json`.
- **Personal Drive** — folders over content-addressed files (backed by the `files` bucket) with PDF/image previews, full-text search, and trash.
- **Sleep-friendly share links** — share albums or photos with optional password protection and cover-preview toggle via your own Cloudflare Worker (`share/`), automatically expiring after 7 days with hard software-enforced R2/Worker spend caps.
- **Standalone Rust CLI (`atlas`)** — works from any Linux or macOS machine without SSH (`atlas auth`, `atlas buckets`, `atlas files`, `atlas photos`, `atlas keys`, `atlas accounts`, `atlas openapi`), plus homelab ops (`atlas boot`, `atlas deploy`, `atlas build`, `atlas dev`).
- **Tailnet-first security & continuous audits** — photo API firewalled to loopback and Tailscale, Origin-checked WebSockets, scrubbed terminal PTYs, and a tracked [`security-reviews/`](security-reviews/INDEX.md) register verified in CI.

---

## Quick Start

### 1. Server (Ubuntu 26.04+ with NVIDIA GPU >= 8 GB VRAM)

1. Follow the [server prerequisites](docs/SETUP.md#2-server-preparation-ubuntu-server) and [Tailscale firewall setup](docs/SETUP.md#3-tailscale--the-network-layer).
2. Configure [Postgres 17 + pgvector](docs/SETUP.md#5-database) and [server env](docs/SETUP.md#62-configuration).
3. Run `~/atlas/scripts/atlas/install.sh` to install models, build `atlas-server` + `atlas-ml`, and start systemd services.
4. Verify from another device on your tailnet:
   ```bash
   curl http://atlas.your-tailnet.ts.net:8787/health
   # ok
   ```

### 2. Standalone CLI & S3 Usage

```bash
# Authenticate against your Atlas server
atlas auth login --url http://atlas.your-tailnet.ts.net:8787 --key-stdin < /path/to/private-key-file

# Manage buckets and files (auto-multipart for large files)
atlas buckets ls
atlas files put ./invoice.pdf files/2026/invoice.pdf
atlas files ls files/2026/ --all
atlas files du files/2026 --depth 2 --top 10
atlas files sync ./export s3://files/2026/export --dry-run --json
atlas files sync ./export s3://files/2026/export --verify --json
atlas files presign files/2026/invoice.pdf --expires 3600

# Semantic photo search from the terminal
atlas photos search "sunset at the beach" --limit 10

# Issue a scoped S3/API key for a service or bot
atlas keys create backup-bot --buckets files --scopes read,write
```

### 3. Apple App (iPhone, iPad, Mac)

Follow the [Xcode build guide](app/README.md#build) or package a Mac app bundle via `scripts/release-mac.sh`. Enter your server's Tailscale URL and token in onboarding to connect.

### 4. Let Your AI Agent Set It Up

Point any AI coding agent at [`https://atlas.lukaloehr.com/docs/llms.txt`](https://atlas.lukaloehr.com/docs/llms.txt) (or request any `/docs/*` page with `Accept: text/markdown`) for machine-readable setup, CLI, and OpenAPI instructions.

---

## Documentation

- **Full Docs**: [atlas.lukaloehr.com/docs](https://atlas.lukaloehr.com/docs)
- **Repository Docs**: [Overview](docs/OVERVIEW.md) · [From-Scratch Setup](docs/SETUP.md) · [Changelog](CHANGELOG.md)
- **Specs & Audits**: [OpenAPI 3.1 Schema](openapi/openapi.json) · [Security Reviews](security-reviews/INDEX.md)
- **Components**: [server](crates/server/README.md) · [common](crates/common) · [ml](crates/ml/README.md) · [cli](crates/cli/README.md) · [app](app/README.md) · [share](share/README.md) · [db](db/README.md) · [builder](builder/README.md) · [scripts](scripts/README.md)

---

## Contributing & Security

Bug reports, ideas, and pull requests are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md) for workspace build/test gates (`cargo fmt`, `cargo clippy`, `cargo test`, OpenAPI freshness). Please report security issues privately per [SECURITY.md](SECURITY.md).

---

## License

MIT License — see [LICENSE](LICENSE).  
Model weights downloaded at setup keep their own licenses: WeMM-Embedding-2B, RF-DETR, pet-recognition-large, PP-OCRv6, Qwen3-VL-4B-Instruct, and NVIDIA Parakeet TDT 0.6B v3 under Apache-2.0 / CC-BY-4.0 (see model cards); InsightFace's SCRFD (`buffalo_l`) and AdaFace's WebFace12M weights for non-commercial research. The Inter font in `crates/server/assets/fonts` is under the SIL Open Font License.

---

Developed by [Luka Löhr](https://github.com/luka-loehr) · [Issues](https://github.com/luka-loehr/atlas/issues) · [luka@lukaloehr.com](mailto:luka@lukaloehr.com)
