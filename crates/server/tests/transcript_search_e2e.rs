//! Unit and end-to-end integration tests for video speech transcripts:
//! - Migration 0020 schema and multilingual FTS + trigram indexes
//! - Route-level RBAC enforcement on `GET/PUT /v1/assets/{id}/transcript`
//! - `GET/PUT /v1/assets/{id}/transcript` CRUD + validation + cascade delete
//! - `/v1/search` and `/v1/media/search` matching spoken phrases (English + German,
//!   compound substrings, fuzzy typos, and filtered video search) with snippets

use std::path::PathBuf;
use std::sync::Arc;

use atlas_common::models::{
    AccountRole, AssetTranscript, MediaSearchResponse, PutTranscriptRequest, TranscriptSegment,
};
use atlas_server::iam::{Principal, enforce_v1_route_policy};
use atlas_server::{App, AppState, Config, build_router, iam, photos, system};
use axum::http::Method;
use deadpool_postgres::Pool;
use reqwest::{Client, StatusCode};
use serde_json::Value;

#[test]
fn migration_0020_defines_table_and_fts_trgm_indexes() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sql = std::fs::read_to_string(
        manifest_dir.join("../../db/migrations/0020_asset_transcripts.sql"),
    )
    .expect("migration 0020 must exist");
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS asset_transcripts"));
    assert!(sql.contains("REFERENCES assets(id) ON DELETE CASCADE"));
    assert!(sql.contains("to_tsvector('simple', text)"));
    assert!(sql.contains("gin (text gin_trgm_ops)"));
}

#[test]
fn transcript_routes_enforce_media_bucket_read_and_write_scopes() {
    let reader = Principal {
        account_id: "svc-reader".into(),
        role: AccountRole::Service,
        key_id: Some("k1".into()),
        access_key_id: Some("ATLKREAD".into()),
        scopes: vec!["read".into()],
        buckets: vec!["media".into()],
        quota_bytes: None,
        is_master: false,
    };
    let writer = Principal {
        scopes: vec!["read".into(), "write".into()],
        ..reader.clone()
    };
    let files_only = Principal {
        buckets: vec!["files".into()],
        ..writer.clone()
    };

    let path =
        "/v1/assets/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/transcript";
    assert!(enforce_v1_route_policy(&reader, &Method::GET, path).is_ok());
    assert!(enforce_v1_route_policy(&reader, &Method::PUT, path).is_err());
    assert!(enforce_v1_route_policy(&writer, &Method::GET, path).is_ok());
    assert!(enforce_v1_route_policy(&writer, &Method::PUT, path).is_ok());
    assert!(enforce_v1_route_policy(&files_only, &Method::GET, path).is_err());
    assert!(enforce_v1_route_policy(&files_only, &Method::PUT, path).is_err());
}

struct TestHarness {
    base_url: String,
    master_token: String,
    client: Client,
    temp_root: PathBuf,
    pool: Pool,
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_root);
    }
}

async fn spawn_test_server() -> Option<TestHarness> {
    let db_url = std::env::var("ATLAS_E2E_DATABASE_URL").unwrap_or_else(|_| {
        "postgres://atlas:atlas_dev_pw@127.0.0.1:5432/atlas_transcript_e2e_test".to_string()
    });

    if let Ok((admin_client, conn)) = "postgres://atlas:atlas_dev_pw@127.0.0.1:5432/atlas"
        .parse::<tokio_postgres::Config>()
        .unwrap()
        .connect(tokio_postgres::NoTls)
        .await
    {
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let exists = admin_client
            .query_opt(
                "SELECT 1 FROM pg_database WHERE datname = 'atlas_transcript_e2e_test'",
                &[],
            )
            .await
            .ok()
            .flatten()
            .is_some();
        if !exists {
            let _ = admin_client
                .batch_execute("CREATE DATABASE atlas_transcript_e2e_test")
                .await;
        }
    }

    let pg_cfg: tokio_postgres::Config = db_url.parse().ok()?;
    if pg_cfg.connect(tokio_postgres::NoTls).await.is_err() {
        eprintln!("skipping live DB transcript E2E test: Postgres not reachable at {db_url}");
        return None;
    }

    let mgr = deadpool_postgres::Manager::from_config(
        pg_cfg,
        tokio_postgres::NoTls,
        deadpool_postgres::ManagerConfig {
            recycling_method: deadpool_postgres::RecyclingMethod::Fast,
        },
    );
    let pool = Pool::builder(mgr).max_size(8).build().unwrap();
    {
        let c = pool.get().await.unwrap();
        c.batch_execute(
            "DROP SCHEMA public CASCADE; CREATE SCHEMA public; CREATE EXTENSION IF NOT EXISTS vector;",
        )
        .await
        .unwrap();
    }
    atlas_core::db::migrate(&pool).await.unwrap();

    let temp_root = std::env::temp_dir().join(atlas_server::util::temp_name("atlas-tr-e2e"));
    let photos_dir = temp_root.join("photos");
    let previews_dir = photos_dir.join("previews");
    let drive_dir = temp_root.join("drive");
    for d in [
        photos_dir.join("originals/.incoming"),
        photos_dir.join("thumbs"),
        photos_dir.join("faces"),
        previews_dir.clone(),
        drive_dir.join("blobs/.incoming"),
        drive_dir.join(".multipart"),
    ] {
        std::fs::create_dir_all(&d).unwrap();
    }

    let master_token =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();
    let cfg = Config {
        bind: "127.0.0.1:0".into(),
        token: master_token.clone(),
        photos_dir,
        previews_dir,
        drive_dir,
        tz: "Europe/Berlin".parse().unwrap(),
        ml_url: "http://127.0.0.1:1".into(),
        workers: 0,
        video_previews: false,
        max_upload: 512 * 1024 * 1024,
        power_baseline_w: 35.0,
        psu_efficiency: 0.88,
        repo_dir: temp_root.clone(),
        share_url: None,
        share_token: None,
        s3_region: "us-east-1".into(),
        default_key_rps: 200,
        default_key_burst: 400,
        sso: None,
        bots_webhooks: None,
    };

    let app: AppState = Arc::new(App {
        iam: iam::IamState::default(),
        ml: photos::search::Ml::new(&cfg),
        metrics: system::metrics::Sampler::start(&cfg),
        webhooks: atlas_server::webhooks::WebhookEmitter::default(),
        timeline: photos::timeline::Cache::default(),
        jobs_wake: tokio::sync::Notify::new(),
        pool: pool.clone(),
        cfg,
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(app);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    Some(TestHarness {
        base_url: format!("http://{addr}"),
        master_token,
        client: Client::new(),
        temp_root,
        pool,
    })
}

#[tokio::test]
async fn transcript_api_and_search_e2e() {
    let Some(h) = spawn_test_server().await else {
        return;
    };

    let video_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let missing_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // Seed a video asset directly into `assets`
    {
        let c = h.pool.get().await.unwrap();
        c.execute(
            "INSERT INTO assets (id, type, orig_path, orig_name, size_bytes, duration_s, width, height)
             VALUES ($1, 'video', '2026/07/clip.mp4', 'IMG_0042.MOV', 1048576, 42.5, 1920, 1080)",
            &[&video_id],
        )
        .await
        .unwrap();
    }

    // 1. Unauthenticated requests are rejected with 401
    let unauth = h
        .client
        .get(format!("{}/v1/assets/{video_id}/transcript", h.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. GET before any transcript exists -> 404
    let not_found = h
        .client
        .get(format!("{}/v1/assets/{video_id}/transcript", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

    // 3. PUT for non-existent asset -> 404
    let put_req = PutTranscriptRequest {
        language: "de".into(),
        text:
            "Wir machen nächste Woche eine Fahrradtour durch den Schwarzwald und feiern Geburtstag."
                .into(),
        segments: vec![
            TranscriptSegment {
                start_s: 0.0,
                end_s: 4.5,
                text: "Wir machen nächste Woche eine Fahrradtour durch den Schwarzwald".into(),
            },
            TranscriptSegment {
                start_s: 4.5,
                end_s: 8.0,
                text: "und feiern Geburtstag.".into(),
            },
        ],
        model: "whisper-large-v3-turbo".into(),
        duration_s: Some(42.5),
    };
    let missing_put = h
        .client
        .put(format!("{}/v1/assets/{missing_id}/transcript", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&put_req)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_put.status(), StatusCode::NOT_FOUND);

    // 4. PUT invalid payload (empty model) -> 400
    let mut bad_req = put_req.clone();
    bad_req.model = "".into();
    let bad_put = h
        .client
        .put(format!("{}/v1/assets/{video_id}/transcript", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&bad_req)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_put.status(), StatusCode::BAD_REQUEST);

    // 5. PUT valid transcript -> 200 and GET returns exact transcript + segments
    let created: AssetTranscript = h
        .client
        .put(format!("{}/v1/assets/{video_id}/transcript", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&put_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.asset_id, video_id);
    assert_eq!(created.language, "de");
    assert_eq!(created.segments.len(), 2);
    assert_eq!(created.model, "whisper-large-v3-turbo");
    assert_eq!(created.duration_s, Some(42.5));

    let fetched: AssetTranscript = h
        .client
        .get(format!("{}/v1/assets/{video_id}/transcript", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fetched.text, put_req.text);
    assert_eq!(fetched.segments, put_req.segments);

    // 6. PUT upsert updates existing transcript with bilingual text
    let updated_req = PutTranscriptRequest {
        language: "de".into(),
        text: "Wir planen die Fahrradtour durch den Schwarzwald and talk about rocket launches."
            .into(),
        segments: vec![TranscriptSegment {
            start_s: 0.0,
            end_s: 6.2,
            text:
                "Wir planen die Fahrradtour durch den Schwarzwald and talk about rocket launches."
                    .into(),
        }],
        model: "whisper-large-v3-turbo".into(),
        duration_s: Some(42.5),
    };
    let updated: AssetTranscript = h
        .client
        .put(format!("{}/v1/assets/{video_id}/transcript", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&updated_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated.text, updated_req.text);
    assert_eq!(updated.segments.len(), 1);

    // 7. Normal `/v1/search` finds the video by English FTS phrase, German compound substring,
    //    fuzzy typo, and filtered video search, preserving all existing columnar fields.
    for query in [
        "rocket launches",
        "schwarzwald",
        "fahrrad",
        "schwarzwal",
        "videos rocket",
    ] {
        let res: Value = h
            .client
            .get(format!("{}/v1/search", h.base_url))
            .query(&[("q", query)])
            .bearer_auth(&h.master_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<&str> = res["assets"]["id"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(
            ids.contains(&video_id),
            "expected video {video_id} in /v1/search?q={query}, got {res}"
        );
        assert!(res["assets"]["t"].is_array());
        assert!(res["assets"]["v"].is_array());
        assert!(res["people"].is_array());
        assert!(res["places"].is_array());
        assert!(res["albums"].is_array());
        assert!(
            res["transcript_snippets"][video_id]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "expected transcript snippet for query {query}"
        );
    }

    // 8. `/v1/media/search` also returns the video with `transcript_snippet`
    let media: MediaSearchResponse = h
        .client
        .get(format!("{}/v1/media/search", h.base_url))
        .query(&[("q", "rocket launches")])
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(media.total, 1);
    assert_eq!(media.items[0].id, video_id);
    assert!(
        media.items[0]
            .transcript_snippet
            .as_deref()
            .is_some_and(|s| s.contains("rocket launches"))
    );

    // 9. Cascade delete removes transcript when asset is deleted
    {
        let c = h.pool.get().await.unwrap();
        c.execute("DELETE FROM assets WHERE id = $1", &[&video_id])
            .await
            .unwrap();
    }
    let after_delete = h
        .client
        .get(format!("{}/v1/assets/{video_id}/transcript", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap();
    assert_eq!(after_delete.status(), StatusCode::NOT_FOUND);
}
