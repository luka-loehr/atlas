//! End-to-end integration and contract tests for Atlas v0.6.0:
//! - Canonical OpenAPI 3.1 file parity (`openapi/openapi.json` == live `/openapi.json`)
//! - Accounts, scoped S3/API keys, RBAC isolation, instant revocation, and 429 rate limiting
//! - Full S3 wire protocol (`/s3`): AWS SigV4 header signing, presigned URLs, `aws-chunked`
//!   streaming payload, Range `206 Partial Content`, `If-None-Match` `304`, Multipart upload
//!   (`?uploads`, `UploadPart`, `ListParts`, `CompleteMultipartUpload`), `CopyObject`,
//!   `ListObjectsV2` (`delimiter=/`, pagination), and batch `POST ?delete`
//! - Bidirectional `files` <-> `/v1/drive` and `media` <-> `/v1/assets` + `/v1/media/search`
//! - Migration 0017 lossless backfill of pre-existing `assets` and `drive_files`

#[path = "support/aws_chunked.rs"]
mod aws_chunked;

use std::path::PathBuf;
use std::sync::Arc;

use atlas_common::crypto::sha256_hex;
use atlas_common::models::{
    AccountInfo, AccountRole, BucketInfo, BucketKind, CreateAccountRequest, CreateBucketRequest,
    CreateKeyRequest, CreateKeyResponse, ListObjectsResponse, MediaSearchResponse, PresignRequest,
    PresignResponse,
};
use atlas_common::s3::{
    ChunkSigContext, EMPTY_SHA256, STREAMING_SHA256_PAYLOAD, derive_signing_key,
    parse_authorization_header, sign_request_headers,
};
use atlas_server::{App, AppState, Config, build_router, iam, photos, system};
use chrono::Utc;
use deadpool_postgres::Pool;
use reqwest::{Client, StatusCode};
use serde_json::Value;

#[test]
fn committed_openapi_json_matches_generated_spec_byte_for_byte() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let spec_path = manifest_dir.join("../../openapi/openapi.json");
    let committed = std::fs::read_to_string(&spec_path)
        .unwrap_or_else(|e| panic!("missing {}: {e}", spec_path.display()));
    let generated = format!(
        "{}\n",
        serde_json::to_string_pretty(&atlas_server::openapi::spec()).unwrap()
    );
    assert_eq!(
        committed, generated,
        "openapi/openapi.json is out of sync; regenerate with `cargo run -p atlas-server -- openapi > openapi/openapi.json`"
    );
}

struct TestHarness {
    base_url: String,
    host_header: String,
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
        "postgres://atlas:atlas_dev_pw@127.0.0.1:5432/atlas_e2e_test".to_string()
    });

    // Ensure dedicated `atlas_e2e_test` DB exists if local dev Postgres is up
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
                "SELECT 1 FROM pg_database WHERE datname = 'atlas_e2e_test'",
                &[],
            )
            .await
            .ok()
            .flatten()
            .is_some();
        if !exists {
            let _ = admin_client
                .batch_execute("CREATE DATABASE atlas_e2e_test")
                .await;
        }
    }

    let pg_cfg: tokio_postgres::Config = db_url.parse().ok()?;
    if pg_cfg.connect(tokio_postgres::NoTls).await.is_err() {
        // In environments without a local Postgres (e.g. macOS CI runner without Docker), skip DB E2E cleanly
        eprintln!("skipping live DB E2E test: Postgres not reachable at {db_url}");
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

    let temp_root = std::env::temp_dir().join(atlas_server::util::temp_name("atlas-e2e"));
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
        host_header: addr.to_string(),
        master_token,
        client: Client::new(),
        temp_root,
        pool,
    })
}

#[tokio::test]
async fn full_v060_iam_s3_buckets_multipart_presign_and_sync_suite() {
    let Some(h) = spawn_test_server().await else {
        return;
    };

    // 1. Live /health & /openapi.json (unauthenticated)
    let health = h
        .client
        .get(format!("{}/health", h.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(health.text().await.unwrap(), "ok");

    let live_spec: Value = h
        .client
        .get(format!("{}/openapi.json", h.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_spec["openapi"], "3.1.0");

    // 2. Default seeded buckets (`files` and `media`)
    let buckets_json: Value = h
        .client
        .get(format!("{}/v1/buckets", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = buckets_json["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["files", "media"]);

    // 3. Create service account + `shared` bucket + scoped rate-limited API/S3 key
    let acct: AccountInfo = h
        .client
        .post(format!("{}/v1/accounts", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&CreateAccountRequest {
            name: "bots-team".into(),
            display_name: Some("Bots Shared Workspace".into()),
            role: AccountRole::Service,
            rate_limit_rps: Some(50),
            rate_limit_burst: Some(50),
            quota_bytes: Some(100 * 1024 * 1024),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(acct.name, "bots-team");

    let shared_bucket: BucketInfo = h
        .client
        .post(format!("{}/v1/buckets", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&CreateBucketRequest {
            name: "shared".into(),
            kind: BucketKind::General,
            quota_bytes: Some(50 * 1024 * 1024),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(shared_bucket.name, "shared");

    let created_key: CreateKeyResponse = h
        .client
        .post(format!("{}/v1/keys", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&CreateKeyRequest {
            name: "bot-worker-key".into(),
            account_id: Some(acct.id.clone()),
            scopes: vec!["read".into(), "write".into()],
            buckets: vec!["shared".into()],
            rate_limit_rps: Some(5),
            rate_limit_burst: Some(5),
            expires_in_secs: Some(3600),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(created_key.key.access_key_id.starts_with("ATLK"));
    assert!(created_key.secret_access_key.starts_with("atls_"));

    // 4. Scoped key RBAC checks: allowed on `shared`, forbidden on `system`, `keys`, `media`, and `DELETE`
    let who: Value = h
        .client
        .get(format!("{}/v1/auth/whoami", h.base_url))
        .bearer_auth(&created_key.bearer_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(who["account_id"], acct.id);

    let sys_forbidden = h
        .client
        .get(format!("{}/v1/system", h.base_url))
        .bearer_auth(&created_key.bearer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(sys_forbidden.status(), StatusCode::FORBIDDEN);

    let media_forbidden = h
        .client
        .get(format!("{}/v1/buckets/media/objects", h.base_url))
        .bearer_auth(&created_key.bearer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(media_forbidden.status(), StatusCode::FORBIDDEN);

    // Put object into `shared` using scoped key -> succeeds!
    let put_shared = h
        .client
        .put(format!(
            "{}/v1/buckets/shared/objects/invoices/2026-11-hosting.pdf",
            h.base_url
        ))
        .bearer_auth(&created_key.bearer_token)
        .header("content-type", "application/pdf")
        .body("PDF-INVOICE-BYTES-2026")
        .send()
        .await
        .unwrap();
    assert_eq!(put_shared.status(), StatusCode::OK);

    // Rate limit enforcement: we already used 4 tokens of burst=5 (`whoami`, `system`, `media`, `put_shared`);
    // 1 more succeeds, then the 6th immediately returns 429 Too Many Requests!
    let fifth = h
        .client
        .get(format!("{}/v1/auth/whoami", h.base_url))
        .bearer_auth(&created_key.bearer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(fifth.status(), StatusCode::OK);

    let sixth_limited = h
        .client
        .get(format!("{}/v1/auth/whoami", h.base_url))
        .bearer_auth(&created_key.bearer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(sixth_limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(sixth_limited.headers().contains_key("retry-after"));

    // Instant key revocation -> 401 Unauthorized immediately!
    let rev = h
        .client
        .post(format!(
            "{}/v1/keys/{}/revoke",
            h.base_url, created_key.key.id
        ))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap();
    assert_eq!(rev.status(), StatusCode::OK);

    let after_revoke = h
        .client
        .get(format!("{}/v1/auth/whoami", h.base_url))
        .bearer_auth(&created_key.bearer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);

    // 5. Mint full S3 test keypair and exercise the S3 XML Wire Protocol with real AWS SigV4!
    let s3_key: CreateKeyResponse = h
        .client
        .post(format!("{}/v1/keys", h.base_url))
        .bearer_auth(&h.master_token)
        .json(&CreateKeyRequest {
            name: "s3-full-suite".into(),
            account_id: None,
            scopes: vec![
                "read".into(),
                "write".into(),
                "delete".into(),
                "media:search".into(),
            ],
            buckets: vec!["*".into()],
            rate_limit_rps: Some(500),
            rate_limit_burst: Some(1000),
            expires_in_secs: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ak = &s3_key.key.access_key_id;
    let sk = &s3_key.secret_access_key;

    // 5a. S3 CreateBucket `PUT /s3/projects` via SigV4
    let now = Utc::now();
    let (auth, amz_date, sha) = sign_request_headers(
        ak,
        sk,
        "us-east-1",
        "PUT",
        "/s3/projects",
        None,
        &h.host_header,
        EMPTY_SHA256,
        now,
    );
    let create_b = h
        .client
        .put(format!("{}/s3/projects", h.base_url))
        .header("Host", &h.host_header)
        .header("Authorization", auth)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", sha)
        .send()
        .await
        .unwrap();
    assert_eq!(create_b.status(), StatusCode::OK);

    // 5b. S3 PutObject with custom `x-amz-meta-doc-kind`
    let payload = b"Antrag auf Familienversicherung 2026 - Sample";
    let payload_sha = sha256_hex(payload);
    let path = "/s3/projects/forms/Familienversicherung.pdf";
    let (auth, amz_date, sha) = sign_request_headers(
        ak,
        sk,
        "us-east-1",
        "PUT",
        path,
        None,
        &h.host_header,
        &payload_sha,
        Utc::now(),
    );
    let put_s3 = h
        .client
        .put(format!("{}{path}", h.base_url))
        .header("Host", &h.host_header)
        .header("Authorization", auth)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", sha)
        .header("content-type", "application/pdf")
        .header("x-amz-meta-doc-kind", "insurance")
        .body(payload.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put_s3.status(), StatusCode::OK);
    let etag = put_s3
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // 5c. S3 Range GET (`bytes=0-5` -> `206 Partial Content`, exact bytes `"Antrag"`) & `x-amz-meta-doc-kind`
    let (auth, amz_date, sha) = sign_request_headers(
        ak,
        sk,
        "us-east-1",
        "GET",
        path,
        None,
        &h.host_header,
        EMPTY_SHA256,
        Utc::now(),
    );
    let range_resp = h
        .client
        .get(format!("{}{path}", h.base_url))
        .header("Host", &h.host_header)
        .header("Authorization", auth)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", sha)
        .header("Range", "bytes=0-5")
        .send()
        .await
        .unwrap();
    assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        range_resp
            .headers()
            .get("x-amz-meta-doc-kind")
            .unwrap()
            .to_str()
            .unwrap(),
        "insurance"
    );
    assert_eq!(range_resp.bytes().await.unwrap().as_ref(), b"Antrag");

    // 5d. Conditional `If-None-Match` -> `304 Not Modified`
    let inm_resp = h
        .client
        .get(format!("{}{path}", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .header("If-None-Match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(inm_resp.status(), StatusCode::NOT_MODIFIED);

    // 5e. Streaming `aws-chunked` upload (`STREAMING-AWS4-HMAC-SHA256-PAYLOAD`)
    let chunked_path = "/s3/projects/forms/chunked-note.txt";
    let (auth, amz_date, sha) = sign_request_headers(
        ak,
        sk,
        "us-east-1",
        "PUT",
        chunked_path,
        None,
        &h.host_header,
        STREAMING_SHA256_PAYLOAD,
        Utc::now(),
    );
    let seed = parse_authorization_header(&auth).unwrap();
    let scope = seed.scope;
    let key = derive_signing_key(sk, &scope.date, &scope.region, &scope.service);
    let ctx = ChunkSigContext {
        signing_key: &key,
        amz_date: &amz_date,
        scope_str: &format!(
            "{}/{}/{}/aws4_request",
            scope.date, scope.region, scope.service
        ),
        seed_signature: &seed.signature,
    };
    let chunked_body = aws_chunked::build_signed_aws_chunked(&ctx, &[b"hello ", b"world"]);
    let chunked_put = h
        .client
        .put(format!("{}{chunked_path}", h.base_url))
        .header("Host", &h.host_header)
        .header("Authorization", auth)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", sha)
        .body(chunked_body)
        .send()
        .await
        .unwrap();
    assert_eq!(chunked_put.status(), StatusCode::OK);
    let got_chunked = h
        .client
        .get(format!("{}{chunked_path}", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(got_chunked.as_ref(), b"hello world");

    // 5f. S3 Multipart Upload (`?uploads` -> 2 parts -> `ListParts` -> `CompleteMultipartUpload`)
    let mpu_init_xml = h
        .client
        .post(format!(
            "{}/s3/projects/archive/bundle.bin?uploads",
            h.base_url
        ))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let upload_id = mpu_init_xml
        .split("<UploadId>")
        .nth(1)
        .unwrap()
        .split("</UploadId>")
        .next()
        .unwrap()
        .to_string();

    let p1 = h
        .client
        .put(format!(
            "{}/s3/projects/archive/bundle.bin?partNumber=1&uploadId={upload_id}",
            h.base_url
        ))
        .bearer_auth(&s3_key.bearer_token)
        .body("PART-ONE-")
        .send()
        .await
        .unwrap();
    assert_eq!(p1.status(), StatusCode::OK);
    let e1 = p1
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let p2 = h
        .client
        .put(format!(
            "{}/s3/projects/archive/bundle.bin?partNumber=2&uploadId={upload_id}",
            h.base_url
        ))
        .bearer_auth(&s3_key.bearer_token)
        .body("PART-TWO!")
        .send()
        .await
        .unwrap();
    assert_eq!(p2.status(), StatusCode::OK);
    let e2 = p2
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let list_parts_xml = h
        .client
        .get(format!(
            "{}/s3/projects/archive/bundle.bin?uploadId={upload_id}",
            h.base_url
        ))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(list_parts_xml.contains("<PartNumber>1</PartNumber>"));
    assert!(list_parts_xml.contains("<PartNumber>2</PartNumber>"));

    let complete_xml = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{e1}</ETag></Part><Part><PartNumber>2</PartNumber><ETag>{e2}</ETag></Part></CompleteMultipartUpload>"
    );
    let cmp_resp = h
        .client
        .post(format!(
            "{}/s3/projects/archive/bundle.bin?uploadId={upload_id}",
            h.base_url
        ))
        .bearer_auth(&s3_key.bearer_token)
        .body(complete_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(cmp_resp.status(), StatusCode::OK);
    let cmp_body = cmp_resp.text().await.unwrap();
    assert!(cmp_body.contains("-2&quot;</ETag>") || cmp_body.contains("-2\"</ETag>"));

    let assembled = h
        .client
        .get(format!("{}/s3/projects/archive/bundle.bin", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(assembled.as_ref(), b"PART-ONE-PART-TWO!");

    // 5g. Server-side S3 `CopyObject` (`x-amz-copy-source`) + Presigned URL download (unauthenticated client!)
    let copy_resp = h
        .client
        .put(format!("{}/s3/projects/copied-bundle.bin", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .header("x-amz-copy-source", "/projects/archive/bundle.bin")
        .send()
        .await
        .unwrap();
    assert_eq!(copy_resp.status(), StatusCode::OK);

    let presigned: PresignResponse = h
        .client
        .post(format!("{}/v1/buckets/projects/presign", h.base_url))
        .bearer_auth(&h.master_token)
        .header("Host", &h.host_header)
        .json(&PresignRequest {
            key: "copied-bundle.bin".into(),
            method: "GET".into(),
            expires_in_secs: 300,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Fetch presigned URL with ZERO Authorization headers!
    let via_presign = h
        .client
        .get(&presigned.url)
        .header("Host", &h.host_header)
        .send()
        .await
        .unwrap();
    assert_eq!(via_presign.status(), StatusCode::OK);
    assert_eq!(
        via_presign.bytes().await.unwrap().as_ref(),
        b"PART-ONE-PART-TWO!"
    );

    // 5h. `ListObjectsV2` with `delimiter=/` -> verifies `CommonPrefixes` (`archive/`, `forms/`) + root `copied-bundle.bin`
    let list_v2_xml = h
        .client
        .get(format!(
            "{}/s3/projects?list-type=2&delimiter=/",
            h.base_url
        ))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(list_v2_xml.contains("<Prefix>archive/</Prefix>"));
    assert!(list_v2_xml.contains("<Prefix>forms/</Prefix>"));
    assert!(list_v2_xml.contains("<Key>copied-bundle.bin</Key>"));

    check_bucket_pages(&h).await;

    // 5i. S3 Batch `POST /s3/projects?delete`
    let del_xml = r#"<Delete><Object><Key>copied-bundle.bin</Key></Object><Object><Key>forms/chunked-note.txt</Key></Object></Delete>"#;
    let del_resp = h
        .client
        .post(format!("{}/s3/projects?delete", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .body(del_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    // 6. Bidirectional `files` bucket <-> `/v1/drive` bridge verification!
    let put_files = h
        .client
        .put(format!(
            "{}/s3/files/Documents/Antraege/Familienversicherung-2026.pdf",
            h.base_url
        ))
        .bearer_auth(&s3_key.bearer_token)
        .body("PDF-FAMILIENVERSICHERUNG")
        .send()
        .await
        .unwrap();
    assert_eq!(put_files.status(), StatusCode::OK);

    let drive_root: Value = h
        .client
        .get(format!("{}/v1/drive/folders/root", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(drive_root["folders"][0]["name"], "Documents");
    assert_eq!(drive_root["folders"][0]["items"], 1);

    // Reverse direction: upload via `/v1/drive/files` -> appears in `/v1/buckets/files/objects`!
    let drive_up = h
        .client
        .put(format!("{}/v1/drive/files", h.base_url))
        .bearer_auth(&h.master_token)
        .header("x-filename", "Rechnung-Telekom.pdf")
        .body("PDF-TELEKOM")
        .send()
        .await
        .unwrap();
    assert_eq!(drive_up.status(), StatusCode::OK);

    let files_list: ListObjectsResponse = h
        .client
        .get(format!("{}/v1/buckets/files/objects", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        files_list
            .objects
            .iter()
            .any(|o| o.key == "Rechnung-Telekom.pdf")
    );
    assert!(
        files_list
            .objects
            .iter()
            .any(|o| o.key == "Documents/Antraege/Familienversicherung-2026.pdf")
    );

    check_drive_batch(&h).await;
    // 7. Unified `media` bucket <-> `assets` ingestion & `/v1/media/search`!
    let png_1x1: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, b'I', b'D', b'A', b'T', 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];
    let put_photo = h
        .client
        .put(format!("{}/s3/media/2026/11/sunset-beach.png", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .header("content-type", "image/png")
        .body(png_1x1.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put_photo.status(), StatusCode::OK);
    let asset_id = put_photo
        .headers()
        .get("x-atlas-asset-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(asset_id, sha256_hex(png_1x1));

    let media_res: MediaSearchResponse = h
        .client
        .get(format!("{}/v1/media/search?limit=10", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(media_res.total, 1);
    assert_eq!(media_res.items[0].id, asset_id);
    assert_eq!(media_res.items[0].bucket, "media");
    assert_eq!(media_res.items[0].key, "2026/11/sunset-beach.png");

    // Download the photo right back via S3 `GET /s3/media/2026/11/sunset-beach.png` (zero-copy from `assets.orig_path`!)
    let got_photo = h
        .client
        .get(format!("{}/s3/media/2026/11/sunset-beach.png", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(got_photo.as_ref(), png_1x1);
    check_original_verification(&h, &asset_id, png_1x1).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        check_single_client_updates(&h, &asset_id),
    )
    .await
    .expect("a request must never wait for its own database client");

    // 8. Regression guard: traversal uploadId (`../blobs`) on AbortMultipartUpload must 404 and leave blobs intact!
    let abort_trav = h
        .client
        .delete(format!(
            "{}/s3/projects/forms/Familienversicherung.pdf?uploadId=..%2Fblobs",
            h.base_url
        ))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(abort_trav.status(), StatusCode::NOT_FOUND);
    let still_intact = h
        .client
        .get(format!("{}{path}", h.base_url))
        .bearer_auth(&s3_key.bearer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(still_intact.status(), StatusCode::OK);
    assert_eq!(still_intact.bytes().await.unwrap().as_ref(), payload);
}

/// A single large directory must neither hide siblings nor repeat on the next page.
async fn check_bucket_pages(h: &TestHarness) {
    let c = h.pool.get().await.unwrap();
    c.batch_execute(
        "INSERT INTO objects (bucket, key, sha256, etag)
         SELECT 'projects', 'pages/a/' || i, 'synthetic', 'test'
           FROM generate_series(1, 10001) AS i;
         INSERT INTO objects (bucket, key, sha256, etag) VALUES
           ('projects','pages/b','synthetic','test'),
           ('projects','pages/c/d','synthetic','test'),
           ('projects','pages/e/f','synthetic','test'),
           ('projects','pages/f','synthetic','test'),
           ('projects','unicode/é→→1','synthetic','test'),
           ('projects','unicode/é→→2','synthetic','test'),
           ('projects','unicode/表','synthetic','test');",
    )
    .await
    .unwrap();
    let endpoint = format!("{}/v1/buckets/projects/objects", h.base_url);
    let list = |cursor: &str| {
        h.client
            .get(&endpoint)
            .query(&[
                ("prefix", "pages/"),
                ("delimiter", "/"),
                ("limit", "2"),
                ("cursor", cursor),
            ])
            .bearer_auth(&h.master_token)
    };
    let first: ListObjectsResponse = list("")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first.common_prefixes, ["pages/a/"]);
    assert_eq!(first.objects[0].key, "pages/b");
    assert!(first.is_truncated);
    assert_eq!(first.next_cursor.as_deref(), Some("pages/b"));
    let second: ListObjectsResponse = list(first.next_cursor.as_deref().unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(second.objects.is_empty());
    assert_eq!(second.common_prefixes, ["pages/c/", "pages/e/"]);
    assert_eq!(second.next_cursor.as_deref(), Some("pages/e/"));
    let last: ListObjectsResponse = list(second.next_cursor.as_deref().unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(last.common_prefixes.is_empty());
    assert_eq!(last.objects[0].key, "pages/f");
    assert!(!last.is_truncated);
    assert!(last.next_cursor.is_none());
    let unicode: ListObjectsResponse = h
        .client
        .get(&endpoint)
        .query(&[("prefix", "unicode/"), ("delimiter", "→→")])
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unicode.common_prefixes, ["unicode/é→→"]);
    assert_eq!(unicode.objects[0].key, "unicode/表");
    let s3 = format!(
        "{}/s3/projects?list-type=2&delimiter=/&prefix=pages/&max-keys=1",
        h.base_url
    );
    for (suffix, marker) in [
        ("", "pages/a/"),
        ("&continuation-token=pages/a/", "pages/b"),
        ("&start-after=pages/a/9", "pages/b"),
    ] {
        let xml = h
            .client
            .get(format!("{s3}{suffix}"))
            .bearer_auth(&h.master_token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            xml.contains(&format!(
                "<NextContinuationToken>{marker}</NextContinuationToken>"
            )),
            "{xml}"
        );
    }
    let xml = h
        .client
        .get(format!("{}/s3", h.base_url))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(xml.contains("<Name>projects</Name><CreationDate>"));
    for (bucket, status) in [
        ("projects", StatusCode::OK),
        ("missing", StatusCode::NOT_FOUND),
    ] {
        let res = h
            .client
            .head(format!("{}/s3/{bucket}", h.base_url))
            .bearer_auth(&h.master_token)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), status);
    }
}

/// The same request can contain repeated IDs and different files that normalize
/// to the same storage key. They still represent one catalog entry.
async fn check_drive_batch(h: &TestHarness) {
    let c = h.pool.get().await.unwrap();
    let folder: i64 = c
        .query_one(
            "INSERT INTO drive_folders(name) VALUES ('before') RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    c.execute(
        "INSERT INTO drive_files (folder_id, name, hash, size_bytes)
         SELECT $1, i || '.pdf', 'test', i FROM generate_series(1, 1200) i",
        &[&folder],
    )
    .await
    .unwrap();
    let base = format!("{}/v1/drive", h.base_url);
    let rename = |name| {
        h.client
            .patch(format!("{base}/folders/{folder}"))
            .bearer_auth(&h.master_token)
            .json(&serde_json::json!({"name": name}))
    };
    let start = std::time::Instant::now();
    rename("after")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    eprintln!("Folder rename took {:?}", start.elapsed());
    async fn count(c: &tokio_postgres::Client, prefix: &str) -> i64 {
        c.query_one(
            "SELECT COUNT(*) FROM objects WHERE bucket = 'files' AND key LIKE $1",
            &[&prefix],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
    }
    assert_eq!(count(&c, "after/%").await, 1200);
    let directory: Value = h
        .client
        .get(format!("{base}/folders/{folder}"))
        .bearer_auth(&h.master_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(directory["files"].as_array().unwrap().len(), 1200);
    c.execute("UPDATE drive_files SET text = 'found here ' || repeat('x', 300000) || ' hidden' WHERE name = '1.pdf' AND folder_id = $1", &[&folder]).await.unwrap();
    // Matching uses the full column, including text outside the snippet budget.
    for route in ["drive/search", "buckets/files/objects"] {
        let list = if route == "drive/search" {
            "files"
        } else {
            "objects"
        };
        for term in ["found here", "hidden"] {
            let hits: Value = h
                .client
                .get(format!("{}/v1/{route}", h.base_url))
                .query(&[("q", term)])
                .bearer_auth(&h.master_token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(hits[list].as_array().unwrap().len(), 1);
            let snippet = hits[list][0]["snippet"].as_str().unwrap_or_default();
            if term == "hidden" {
                assert!(snippet.is_empty());
            } else {
                assert!(snippet.starts_with(term) && snippet.ends_with('…'));
            }
        }
    }
    let duplicates = c
        .query(
            "INSERT INTO drive_files (folder_id, name, hash, size_bytes)
         VALUES ($1,'a/b.pdf','hash-one',1), ($1,'a-b.pdf','hash-two',2)
         RETURNING id",
            &[&folder],
        )
        .await
        .unwrap();
    let first: i64 = duplicates[0].get(0);
    let second: i64 = duplicates[1].get(0);
    let batch = |action: &str, body: Value| {
        h.client
            .post(format!("{base}/{action}"))
            .bearer_auth(&h.master_token)
            .json(&body)
    };
    for ids in [[second, first, second], [second, first, first]] {
        let body = serde_json::json!({"ids":ids});
        for action in ["trash", "restore"] {
            batch(action, body.clone())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_eq!(
                count(&c, "after/a-b.pdf.trashed-%").await,
                if action == "trash" { 2 } else { 0 }
            );
        }
        let row = c
            .query_one(
                "SELECT drive_file_id, content_type, trashed_at IS NULL FROM objects
             WHERE bucket = 'files' AND key = 'after/a-b.pdf'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), ids[2]);
        assert_eq!(row.get::<_, String>(1), "application/pdf");
        assert!(row.get::<_, bool>(2));
    }

    // Reject a catalog write after stale keys would have been removed.
    // The folder name and every prior key must survive the failed PATCH.
    c.batch_execute(
        "ALTER TABLE objects ADD CONSTRAINT reject_rename CHECK (key NOT LIKE 'rejected/%')",
    )
    .await
    .unwrap();
    assert_eq!(
        rename("rejected").send().await.unwrap().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(count(&c, "after/%").await, 1201);
    let name: String = c
        .query_one("SELECT name FROM drive_folders WHERE id = $1", &[&folder])
        .await
        .unwrap()
        .get(0);
    assert_eq!(name, "after");
    c.batch_execute("ALTER TABLE objects DROP CONSTRAINT reject_rename")
        .await
        .unwrap();

    let leaf: i64 = c
        .query_one(
            "WITH chain AS (
          INSERT INTO drive_folders(id, name, parent_id)
          SELECT 10000 + n, 'x', CASE WHEN n > 1 THEN 9999 + n END
          FROM generate_series(1, 270) n RETURNING id)
          SELECT max(id) FROM chain",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    batch("move", serde_json::json!({"files":[first], "to":leaf}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(count(&c, &format!("{}a-b.pdf", "x/".repeat(270))).await, 1);
}

async fn check_original_verification(h: &TestHarness, id: &str, original: &[u8]) {
    use serde_json::json;
    let check = |body: Value| {
        h.client
            .post(format!("{}/v1/assets/exists", h.base_url))
            .bearer_auth(&h.master_token)
            .json(&body)
            .send()
    };
    let strict = || check(json!({"hashes": [id, id, "absent"], "verify_originals": true}));
    let catalog = || check(json!({"hashes": [id]}));
    let yes = json!({"have": [id], "verified_originals": true});
    let no = json!({"have": [], "verified_originals": true});
    assert_eq!(strict().await.unwrap().json::<Value>().await.unwrap(), yes);
    assert_eq!(
        check(json!({"hashes": vec![id; 201], "verify_originals": true}))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let c = h.pool.get().await.unwrap();
    let path: String = c
        .query_one("SELECT orig_path FROM assets WHERE id = $1", &[&id])
        .await
        .unwrap()
        .get(0);
    // A rewritten original may still have the same size and catalog ID.
    let mut changed = original.to_vec();
    changed[0] ^= 1;
    std::fs::write(&path, changed).unwrap();
    assert_eq!(
        catalog().await.unwrap().json::<Value>().await.unwrap(),
        json!({"have": [id]})
    );
    assert_eq!(strict().await.unwrap().json::<Value>().await.unwrap(), no);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(strict().await.unwrap().json::<Value>().await.unwrap(), no);
    std::fs::write(&path, original).unwrap();
    c.execute("UPDATE assets SET trashed_at = now() WHERE id = $1", &[&id])
        .await
        .unwrap();
    assert_eq!(strict().await.unwrap().json::<Value>().await.unwrap(), no);
    c.execute("UPDATE assets SET trashed_at = NULL WHERE id = $1", &[&id])
        .await
        .unwrap();
    assert_eq!(strict().await.unwrap().json::<Value>().await.unwrap(), yes);
}

async fn check_single_client_updates(h: &TestHarness, id: &str) {
    use serde_json::json;
    // Hold all but one connection to simulate a busy server.
    let mut busy = Vec::new();
    for _ in 1..h.pool.status().max_size {
        busy.push(h.pool.get().await.unwrap());
    }
    let send = |method, route: &str, body: Value| {
        h.client
            .request(method, format!("{}/v1/{route}", h.base_url))
            .bearer_auth(&h.master_token)
            .json(&body)
            .send()
    };
    let album: Value = send(reqwest::Method::POST, "albums", json!({"title":"Sample"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let album = album["id"].as_i64().unwrap();
    let route = format!("albums/{album}/assets");
    let ids = json!({"ids":[id]});
    send(
        reqwest::Method::PATCH,
        &format!("albums/{album}"),
        json!({"title":"Sample 2"}),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    for method in [
        reqwest::Method::POST,
        reqwest::Method::DELETE,
        reqwest::Method::POST,
    ] {
        send(method, &route, ids.clone())
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    // Graph boosts run for both open and filtered text searches.
    for q in ["sunset", "videos sunset"] {
        h.client
            .get(format!("{}/v1/search", h.base_url))
            .bearer_auth(&h.master_token)
            .query(&[("q", q)])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    // Reject the catalog write. No change to library state can survive.
    let c = h.pool.get().await.unwrap();
    c.batch_execute("ALTER TABLE objects ADD CONSTRAINT block_media_trash CHECK (bucket <> 'media' OR trashed_at IS NULL)").await.unwrap();
    drop(c);
    assert_eq!(
        send(reqwest::Method::POST, "assets/trash", ids.clone())
            .await
            .unwrap()
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let c = h.pool.get().await.unwrap();
    assert!(
        c.query_one(
            "SELECT trashed_at IS NULL FROM assets WHERE id = $1",
            &[&id]
        )
        .await
        .unwrap()
        .get::<_, bool>(0)
    );
    c.batch_execute("ALTER TABLE objects DROP CONSTRAINT block_media_trash")
        .await
        .unwrap();
    // Removing the final asset from this shared album must end its share,
    // with no second pool checkout in either layer of the follow-up.
    c.execute("INSERT INTO shares (id, title, album_id, asset_ids, expires_at) VALUES ('sample', 'Sample 2', $1, ARRAY[$2::text], now() + interval '1 day')", &[&album, &id]).await.unwrap();
    drop(c);
    for (action, trashed) in [("trash", true), ("restore", false)] {
        send(
            reqwest::Method::POST,
            &format!("assets/{action}"),
            ids.clone(),
        )
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
        let c = h.pool.get().await.unwrap();
        let row = c.query_one(
            "SELECT a.trashed_at IS NOT NULL, o.trashed_at IS NOT NULL, EXISTS (SELECT 1 FROM shares WHERE id = 'sample')
             FROM assets a JOIN objects o ON a.id = o.asset_id WHERE a.id = $1 AND o.bucket = 'media'", &[&id]
        ).await.unwrap();
        assert_eq!(row.get::<_, bool>(0), trashed);
        assert_eq!(row.get::<_, bool>(1), trashed);
        assert!(!row.get::<_, bool>(2));
    }
    drop(busy);
}
