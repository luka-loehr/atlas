//! Unit and end-to-end integration tests for VLM scene & document captions:
//! - Migration 0022 schema and multilingual FTS + trigram + tag GIN indexes
//! - Route-level RBAC enforcement on `GET/PUT /v1/assets/{id}/caption`
//! - `GET/PUT /v1/assets/{id}/caption` CRUD + validation + cascade delete
//! - `/v1/search` and `/v1/media/search` matching captions & tags (English + German,
//!   compound substrings, fuzzy typos, exact tag hits, and filtered search) with snippets

use std::path::PathBuf;
use std::sync::Arc;

use atlas_common::models::{AccountRole, AssetCaption, MediaSearchResponse, PutCaptionRequest};
use atlas_server::iam::{Principal, enforce_v1_route_policy};
use atlas_server::{App, AppState, Config, build_router, iam, photos, system};
use axum::http::Method;
use deadpool_postgres::Pool;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

#[test]
fn migration_0022_defines_table_and_fts_trgm_tags_indexes() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sql =
        std::fs::read_to_string(manifest_dir.join("../../db/migrations/0022_asset_captions.sql"))
            .expect("migration 0022 must exist");
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS asset_captions"));
    assert!(sql.contains("REFERENCES assets(id) ON DELETE CASCADE"));
    assert!(sql.contains("scene_type"));
    assert!(sql.contains("tags"));
    assert!(sql.contains("entities"));
    assert!(sql.contains("to_tsvector('simple'"));
    assert!(sql.contains("array_to_string(tags, ' ')"));
    assert!(sql.contains("gin (caption gin_trgm_ops)"));
    assert!(sql.contains("gin (tags)"));
}

#[test]
fn caption_routes_enforce_media_bucket_read_and_write_scopes() {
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
        "/v1/assets/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/caption";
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
        "postgres://atlas:atlas_dev_pw@127.0.0.1:5432/atlas_caption_e2e_test".to_string()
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
                "SELECT 1 FROM pg_database WHERE datname = 'atlas_caption_e2e_test'",
                &[],
            )
            .await
            .ok()
            .flatten()
            .is_some();
        if !exists {
            let _ = admin_client
                .batch_execute("CREATE DATABASE atlas_caption_e2e_test")
                .await;
        }
    }

    let pg_cfg: tokio_postgres::Config = db_url.parse().ok()?;
    if pg_cfg.connect(tokio_postgres::NoTls).await.is_err() {
        eprintln!("skipping live DB caption E2E test: Postgres not reachable at {db_url}");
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

    let temp_root = std::env::temp_dir().join(atlas_server::util::temp_name("atlas-cap-e2e"));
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
async fn caption_api_and_search_e2e() {
    let Some(h) = spawn_test_server().await else {
        return;
    };

    let photo_id = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let video_id = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    let plain_id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let missing_id = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

    // Seed photo, video, and uncaptioned assets directly into `assets`
    {
        let c = h.pool.get().await.unwrap();
        c.execute(
            "INSERT INTO assets (id, type, orig_path, orig_name, size_bytes, width, height)
             VALUES ($1, 'photo', '2026/08/receipt.jpg', 'IMG_1001.JPG', 512000, 3024, 4032)",
            &[&photo_id],
        )
        .await
        .unwrap();
        c.execute(
            "INSERT INTO assets (id, type, orig_path, orig_name, size_bytes, duration_s, width, height)
             VALUES ($1, 'video', '2026/08/hike.mp4', 'IMG_1002.MOV', 2048000, 18.0, 1920, 1080)",
            &[&video_id],
        )
        .await
        .unwrap();
        c.execute(
            "INSERT INTO assets (id, type, orig_path, orig_name, size_bytes, width, height)
             VALUES ($1, 'photo', '2026/08/plain.jpg', 'UNIQUE_FILENAME_9988.JPG', 128000, 1600, 1200)",
            &[&plain_id],
        )
        .await
        .unwrap();
    }

    // 1. Unauthenticated requests are rejected with 401
    let unauth = h
        .client
        .get(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. GET before any caption exists -> 404
    let not_found = h
        .client
        .get(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

    // 3. PUT for non-existent asset -> 404
    let put_req = PutCaptionRequest {
        caption: "A printed bakery receipt on a wooden counter showing itemized totals.".into(),
        scene_type: "document".into(),
        tags: vec![
            " receipt ".into(),
            "bakery".into(),
            "receipt".into(),
            "  ".into(),
        ],
        entities: json!({"document_type": "receipt", "currency": "EUR"}),
        model: "qwen2.5-vl-7b".into(),
    };
    let missing_put = h
        .client
        .put(format!("{}/v1/assets/{missing_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&put_req)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_put.status(), StatusCode::NOT_FOUND);

    // 4. PUT invalid payloads -> 400
    let mut empty_model = put_req.clone();
    empty_model.model = "".into();
    let bad_model = h
        .client
        .put(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&empty_model)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_model.status(), StatusCode::BAD_REQUEST);

    let mut empty_caption = put_req.clone();
    empty_caption.caption = "   ".into();
    let bad_caption = h
        .client
        .put(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&empty_caption)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_caption.status(), StatusCode::BAD_REQUEST);

    let mut bad_entities = put_req.clone();
    bad_entities.entities = json!(["invalid"]);
    let bad_ent_res = h
        .client
        .put(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&bad_entities)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ent_res.status(), StatusCode::BAD_REQUEST);

    // 5. PUT valid caption -> 200 and GET returns normalized tags + entities
    let created: AssetCaption = h
        .client
        .put(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&put_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.asset_id, photo_id);
    assert_eq!(created.scene_type, "document");
    assert_eq!(created.tags, vec!["receipt", "bakery"]);
    assert_eq!(created.entities["currency"], "EUR");
    assert_eq!(created.model, "qwen2.5-vl-7b");

    let fetched: AssetCaption = h
        .client
        .get(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fetched.caption, put_req.caption);
    assert_eq!(fetched.tags, vec!["receipt", "bakery"]);

    // 6. PUT upsert updates existing caption with bilingual German + English text and extra tags
    let updated_req = PutCaptionRequest {
        caption: "Eine eingescannte Handwerkerrechnung mit Steuerbeleg and solar panel installation notes."
            .into(),
        scene_type: "document".into(),
        tags: vec!["invoice".into(), "tax-filing".into(), "solar".into()],
        entities: json!({"document_type": "invoice", "category": "energy"}),
        model: "qwen2.5-vl-7b".into(),
    };
    let updated: AssetCaption = h
        .client
        .put(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&updated_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated.caption, updated_req.caption);
    assert_eq!(updated.tags, updated_req.tags);

    // Also add a caption for the video asset to verify filtered search (`videos ...`)
    let video_cap = PutCaptionRequest {
        caption: "Sunny alpine mountain trail during a Bergwanderung above a turquoise lake."
            .into(),
        scene_type: "landscape".into(),
        tags: vec!["hiking".into(), "alpine".into(), "lake".into()],
        entities: json!({"landscape": "mountain"}),
        model: "qwen2.5-vl-7b".into(),
    };
    let vid_res = h
        .client
        .put(format!("{}/v1/assets/{video_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&video_cap)
        .send()
        .await
        .unwrap();
    assert_eq!(vid_res.status(), StatusCode::OK);

    // 7. Normal `/v1/search` matches via English FTS phrase, German compound substring,
    //    fuzzy trigram typo, and exact tag containment, preserving all existing columnar fields.
    for query in [
        "solar panel",
        "steuerbeleg",
        "handwerker",
        "handwerkerrechnun",
        "invoice",
        "tax-filing",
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
            ids.contains(&photo_id),
            "expected photo {photo_id} in /v1/search?q={query}, got {res}"
        );
        assert!(res["assets"]["t"].is_array());
        assert!(res["assets"]["v"].is_array());
        assert!(res["people"].is_array());
        assert!(res["places"].is_array());
        assert!(res["albums"].is_array());
        assert!(
            res["caption_snippets"][photo_id]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "expected caption snippet for query {query}"
        );
    }

    // Filtered search (`videos ...`) matches captioned video
    let filtered_res: Value = h
        .client
        .get(format!("{}/v1/search", h.base_url))
        .query(&[("q", "videos hiking")])
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let filtered_ids: Vec<&str> = filtered_res["assets"]["id"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(filtered_ids.contains(&video_id));
    assert!(
        filtered_res["caption_snippets"][video_id]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );

    // Filename-only match omits `caption_snippets` when empty
    let plain_res: Value = h
        .client
        .get(format!("{}/v1/search", h.base_url))
        .query(&[("q", "UNIQUE_FILENAME_9988")])
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(plain_res.get("caption_snippets").is_none());

    // 8. `/v1/media/search` also returns the photo with `caption_snippet`
    let media: MediaSearchResponse = h
        .client
        .get(format!("{}/v1/media/search", h.base_url))
        .query(&[("q", "solar panel")])
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(media.total, 1);
    assert_eq!(media.items[0].id, photo_id);
    assert!(
        media.items[0]
            .caption_snippet
            .as_deref()
            .is_some_and(|s| s.contains("solar panel"))
    );

    check_media_pages(&h, photo_id, video_id, plain_id).await;

    // 9. Cascade delete removes caption when asset is deleted
    {
        let c = h.pool.get().await.unwrap();
        c.execute("DELETE FROM assets WHERE id = $1", &[&photo_id])
            .await
            .unwrap();
    }
    let after_delete = h
        .client
        .get(format!("{}/v1/assets/{photo_id}/caption", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap();
    assert_eq!(after_delete.status(), StatusCode::NOT_FOUND);
}

async fn check_media_pages(h: &TestHarness, photo: &str, video: &str, other: &str) {
    let c = h.pool.get().await.unwrap();
    let pid: i64 = c
        .query_one(
            "INSERT INTO persons(display_name) VALUES ('Test Subject') RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    c.execute(
        "INSERT INTO faces(asset_id,person_id) VALUES ($1,$3),($1,$3),($2,$3)",
        &[&photo, &video, &pid],
    )
    .await
    .unwrap();
    c.execute(
        "UPDATE assets SET taken_at='2026-07-31T23:30:00Z',tz_offset_s=3600 WHERE id=$1",
        &[&photo],
    )
    .await
    .unwrap();
    c.execute(
        "UPDATE assets SET taken_at='2026-08-31T22:00:00Z',tz_offset_s=0 WHERE id IN ($1,$2)",
        &[&video, &other],
    )
    .await
    .unwrap();
    drop(c);
    let get = |q: &str| {
        h.client
            .get(format!("{}/v1/media/search?{q}", h.base_url))
            .bearer_auth(&h.master_token)
            .send()
    };
    let page = async |q: &str| {
        get(q)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let aug = "fromDate=2026-08-01&toDate=2026-08-31";
    let all = page(&format!("person=test%20subject&{aug}")).await;
    assert_eq!(all["total"], 2);
    assert!(all["items"][0]["takenAt"].is_string());
    assert_eq!(all["items"][0]["takenAt"], all["items"][0]["taken_at"]);
    let c = h.pool.get().await.unwrap();
    c.execute(
        "INSERT INTO persons(display_name) VALUES ('Test Subject')",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        get("person=Test%20Subject").await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    c.execute("UPDATE persons SET is_me=true WHERE id=$1", &[&pid])
        .await
        .unwrap();
    drop(c);
    assert_eq!(all, page(&format!("person=Test%20Subject&{aug}")).await);
    assert_eq!(all["items"][0]["id"], video);
    assert_eq!(all["items"][1]["id"], photo);
    assert_eq!(all, page(&format!("person={pid}&{aug}")).await);
    assert_eq!(all, page(&format!("person_id={pid}&{aug}")).await);
    let first = page(&format!("person={pid}&limit=1")).await;
    assert_eq!(first["nextOffset"], 1);
    let last = page(&format!("person={pid}&limit=1&offset=1")).await;
    assert_eq!(last["items"][0]["id"], photo);
    assert!(last.get("nextOffset").is_none());
    assert_eq!(page("person=Test").await["total"], 0);
    assert_eq!(
        page(&format!("person={pid}&from_date=2026-08-02")).await["total"],
        1
    );
    assert_eq!(
        page(&format!("person={pid}&toDate=2026-07-31")).await["total"],
        0
    );
    for invalid in [
        "offset=-1",
        "fromDate=bad",
        "toDate=2026-07-31&fromDate=2026-08-01",
        "person=",
    ] {
        assert_eq!(
            get(invalid).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
}
