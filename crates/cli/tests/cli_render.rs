//! Exercise the CLI as a separate process, including its private config file,
//! streaming upload, typed manifest, lifecycle calls, and verified downloads.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Output;

use atlas_common::crypto::{generate_prefixed_id, sha256_hex};
use axum::{
    Json, Router,
    body::Bytes,
    extract::Path,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::{net::TcpListener, process::Command};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(generate_prefixed_id("atlas-render-test", 12).unwrap());
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn save(&self, url: &str) {
        let config = self.0.join(".config/atlas");
        fs::create_dir_all(&config).unwrap();
        let file = config.join("render.json");
        fs::write(&file, json!({"url":url,"token":"fixture"}).to_string()).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    async fn run(&self, args: &[&str], ok: bool) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_atlas"))
            .arg("render")
            .args(args)
            .current_dir(&self.0)
            .env_clear()
            .env("HOME", &self.0)
            .output()
            .await
            .unwrap();
        assert_eq!(
            output.status.success(),
            ok,
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

async fn submit(headers: HeaderMap, body: Bytes) -> (StatusCode, Json<Value>) {
    assert_eq!(headers["authorization"], "Bearer fixture");
    assert_eq!(headers["idempotency-key"], "example");
    let manifest: Value =
        serde_json::from_slice(&STANDARD.decode(headers["x-atlas-job"].as_bytes()).unwrap())
            .unwrap();
    assert_eq!(
        manifest,
        json!({"kind":"python","entry":"src/main.py","workers":2,"width":400,"args":["--test","{output}"]})
    );
    let mut archive = tar::Archive::new(body.as_ref());
    let mut entries = archive.entries().unwrap();
    let first = entries.next().unwrap().unwrap();
    assert_eq!(first.path().unwrap().to_str(), Some("src/main.py"));
    assert_eq!(first.size(), 1_100_000);
    assert!(entries.next().is_none());
    (
        StatusCode::ACCEPTED,
        Json(json!({"id":"example","status":"queued"})),
    )
}

async fn status(Path(id): Path<String>) -> Json<Value> {
    let output = json!({"path":"files/movie #1.mp4","bytes":6,"sha256":sha256_hex(b"frames")});
    Json(json!({"id":id,"status":if id=="failed" {"failed"}else{"succeeded"},"outputs":[output]}))
}

async fn serve() -> String {
    let app = Router::new()
        .route("/v1/render", get(|| async { Json(json!({"ready":true})) }))
        .route(
            "/v1/render/jobs",
            post(submit).get(|| async { Json(json!([])) }),
        )
        .route(
            "/v1/render/jobs/{id}",
            get(status).delete(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/v1/render/jobs/{id}/cancel",
            post(|| async { Json(json!({"status":"cancelled"})) }),
        )
        .route(
            "/v1/render/jobs/{id}/logs",
            get(|| async { "frame 1\n\x1b[31mframe 2\x1b[0m" }),
        )
        .route(
            "/v1/render/jobs/{id}/files/{*file}",
            get(|Path((id, file)): Path<(String, String)>| async move {
                assert_eq!(file, "files/movie #1.mp4");
                if id == "broken" { "broken" } else { "frames" }
            }),
        );
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn submit_control_and_verify() {
    let f = Fixture::new();
    f.save(&serve().await);
    fs::create_dir_all(f.0.join("srcproject/src")).unwrap();
    fs::write(f.0.join("srcproject/src/main.py"), vec![b' '; 1_100_000]).unwrap();
    fs::write(f.0.join("srcproject/.env"), b"private").unwrap();
    fs::write(f.0.join("srcproject/credentials.json"), b"private").unwrap();
    fs::write(
        f.0.join("job.json"),
        br#"{"kind":"python","entry":"src/main.py","width":400,"workers":1}"#,
    )
    .unwrap();
    f.run(&["info"], true).await;
    f.run(&["list"], true).await;
    let out = f
        .run(
            &[
                "submit",
                "srcproject",
                "--manifest",
                "job.json",
                "--workers",
                "2",
                "--idempotency-key",
                "example",
                "--",
                "--test",
                "{output}",
            ],
            true,
        )
        .await;
    assert_eq!(out.stdout, b"example\n");
    f.run(&["status", "example"], true).await;
    f.run(&["wait", "example"], true).await;
    f.run(&["wait", "failed"], false).await;
    f.run(&["fetch", "failed", "--out", "partial"], false).await;
    f.run(&["fetch", "failed", "--partial", "--out", "partial"], true)
        .await;
    let logs = f.run(&["logs", "example"], true).await;
    assert_eq!(logs.stdout, b"frame 1\nframe 2\n");
    f.run(&["fetch", "example", "--out", "result.mp4"], true)
        .await;
    assert_eq!(fs::read(f.0.join("result.mp4")).unwrap(), b"frames");
    f.run(&["fetch", "example", "--out", "result.mp4"], false)
        .await;
    f.run(&["fetch", "example", "--all"], true).await;
    assert_eq!(
        fs::read(f.0.join("render-example/files/movie #1.mp4")).unwrap(),
        b"frames"
    );
    let failed = f.run(&["fetch", "broken", "--out", "bad.mp4"], false).await;
    assert!(String::from_utf8_lossy(&failed.stderr).contains("mismatch"));
    assert!(!f.0.join("bad.mp4").exists());
    f.run(&["cancel", "example"], true).await;
    f.run(&["purge", "example"], true).await;
}

#[tokio::test]
async fn refuses_shared_config_and_linked_files() {
    let f = Fixture::new();
    f.save(&serve().await);
    fs::set_permissions(
        f.0.join(".config/atlas/render.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let err = f.run(&["info"], false).await;
    assert!(String::from_utf8_lossy(&err.stderr).contains("0600"));
    fs::create_dir(f.0.join("project")).unwrap();
    std::os::unix::fs::symlink("../.config/atlas/render.json", f.0.join("project/data")).unwrap();
    let err = f
        .run(
            &["submit", "project", "--kind", "python", "--dry-run"],
            false,
        )
        .await;
    assert!(String::from_utf8_lossy(&err.stderr).contains("link"));
}

#[tokio::test]
async fn userspace_connector_is_invoked_without_credentials() {
    // The test double services one HTTP request on stdin/stdout. It never dials a host.
    let f = Fixture::new();
    let bin = f.0.join("test-connector");
    fs::write(&bin,r#"#!/bin/sh
test "$#" = 5 && test "$1" = --socket && test "$2" = /example.sock || exit 1
test "$3" = nc && test "$5" = 8790 && test -z "$ATLAS_RENDER_TOKEN" || exit 1
IFS=' ' read -r method resource version
test "$method" = GET && test "$resource" = /v1/render || exit 1
printf 'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}'
"#).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    let ip = std::net::Ipv4Addr::new(100, 64, 0, 1);
    f.save("placeholder");
    fs::write(
        f.0.join(".config/atlas/render.json"),
        json!({
            "url":format!("http://{ip}:8790"),
            "token":"fixture",
            "tailscale_bin":bin,
            "tailscale_socket":"/example.sock",
        })
        .to_string(),
    )
    .unwrap();
    let out = f.run(&["info"], true).await;
    assert_eq!(out.stdout, b"{}\n");
}

#[tokio::test]
async fn explicit_socks_route_works_for_ip_endpoints() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let proxy = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut greeting = [0u8; 3];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 0]);
        client.write_all(&[5, 0]).await.unwrap();
        let mut request = [0u8; 10];
        client.read_exact(&mut request).await.unwrap();
        assert_eq!(request[..4], [5, 1, 0, 1]);
        client
            .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        let mut buf = [0u8; 1024];
        let count = client.read(&mut buf).await.unwrap();
        assert!(buf[..count].starts_with(b"GET /v1/render "));
        client.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await.unwrap();
    });
    f.save("placeholder");
    fs::write(
        f.0.join(".config/atlas/render.json"),
        json!({
            "url":"http://127.0.0.1:8790",
            "token":"fixture",
            "proxy":format!("socks5h://{addr}")
        })
        .to_string(),
    )
    .unwrap();
    let out = f.run(&["info"], true).await;
    assert_eq!(out.stdout, b"{}\n");
    proxy.await.unwrap();
}

#[tokio::test]
async fn capacity_check_precedes_creation_and_artifact_requests() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("target")).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let app = Router::new()
        .route("/v1/render/jobs/{id}", get(|Path(id): Path<String>| async move {
            let bytes = match id.as_str() {
                "overflow" => u64::MAX,
                "large" => 1 << 60,
                _ => 6,
            };
            let output = |path, bytes| json!({"path":path, "bytes":bytes, "sha256":sha256_hex(b"frames")});
            Json(json!({"status":"succeeded","outputs":[output("small.png",6u64),output("movie.mp4",bytes)]}))
        }))
        .route("/v1/render/jobs/{id}/files/{*file}", get(move || async move {
            count.fetch_add(1, Ordering::Relaxed);
            "frames"
        }));
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    fixture.save(&format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });

    for (job, total) in [
        ("large", (1u128 << 60) + 6),
        ("overflow", u128::from(u64::MAX) + 6),
    ] {
        let out = fixture
            .run(&["fetch", job, "--all", "--out", "target/all"], false)
            .await;
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(&format!("{total} bytes")), "{error}");
        assert!(
            error.contains("bytes free") && error.contains("one file") && error.contains("target"),
            "{error}"
        );
        assert!(!fixture.0.join("target/all").exists());
    }
    let out = fixture
        .run(
            &[
                "fetch",
                "large",
                "movie.mp4",
                "--out",
                "target/new/movie.mp4",
            ],
            false,
        )
        .await;
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("1152921504606846976 bytes") && error.contains("--out"),
        "{error}"
    );
    assert!(!fixture.0.join("target/new").exists());
    assert_eq!(requests.load(Ordering::Relaxed), 0);

    // Other outputs do not consume space when just one file is requested.
    fixture
        .run(
            &[
                "fetch",
                "large",
                "small.png",
                "--out",
                "target/new/small.png",
            ],
            true,
        )
        .await;
    assert_eq!(
        fs::read(fixture.0.join("target/new/small.png")).unwrap(),
        b"frames"
    );
    fixture
        .run(&["fetch", "fits", "--all", "--out", "target/all"], true)
        .await;
    assert_eq!(
        fs::read(fixture.0.join("target/all/movie.mp4")).unwrap(),
        b"frames"
    );
    assert_eq!(requests.load(Ordering::Relaxed), 3);
    server.abort();
}
