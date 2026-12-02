# Evidence index

- `crates/server/src/share/remote.rs`, `share/src/index.ts`, `share/src/store.ts`, `share/wrangler.jsonc`: R2/Worker spend caps, `DailyBudget`, pre-handler 429 rate limits, and `MAX_SWEEP_SHARES=500`.
- `crates/server/src/share/og.rs`, `PATCH /v1/shares/{id}`, `POST /v1/assets/{id}/rotate`: password-share cover toggle, privacy-preserving OG card, RBAC, and path confinement.
- `scripts/agentbrain-backup/pull.sh`, `scripts/atlas/atlas-server.service`, `scripts/power/atlas-rtcwake`: E2EE envelope validation, `RequiresMountsFor=/srv/bulk`, and `flock` wake slots.
- `crates/ml/Cargo.toml` (`5c868be`): `ort =2.0.0-rc.15` runtime adaptation and workspace test verification.
