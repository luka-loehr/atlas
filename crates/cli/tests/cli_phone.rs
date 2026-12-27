//! Exercise the real CLI against a loopback fixture. No device or daemon is needed.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Output, Stdio};

use atlas_common::crypto::{generate_prefixed_id, sha256_hex};
use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::IntoResponse,
};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, net::TcpListener, process::Command, sync::mpsc};

struct Call {
    method: Method,
    path: String,
    body: Bytes,
}

struct Fixture {
    home: PathBuf,
    url: String,
    calls: mpsc::UnboundedReceiver<Call>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

impl Fixture {
    async fn new() -> Self {
        let home = std::env::temp_dir().join(generate_prefixed_id("atlas-phone-test", 12).unwrap());
        fs::create_dir_all(home.join(".config/atlas")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, calls) = mpsc::unbounded_channel();
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let tx = sender.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer phone-fixture");
                    tx.send(Call {
                        method,
                        path: uri.path().into(),
                        body: body.clone(),
                    })
                    .unwrap();
                    match uri.path() {
                        "/v1/phones/large/screen" => {
                            // Expose headers immediately, with no body buffered.
                            let stream = futures_util::stream::once(async {
                                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                                Ok::<_, std::io::Error>(Bytes::from_static(b"png"))
                            });
                            ([
                                ("content-type", "image/png"),
                                ("content-length", "1152921504606846976"),
                            ], axum::body::Body::from_stream(stream)).into_response()
                        }
                        "/v1/phones/demo/screen" => {
                            ([("content-type", "image/png")], "png").into_response()
                        }
                        "/v1/phones/demo/ui" => (
                            [("content-type", "application/xml; charset=utf-8")],
                            "<ui/>",
                        )
                            .into_response(),
                        "/v1/phones/demo/record" => {
                            ([("content-type", "video/mp4")], "mp4").into_response()
                        }
                        "/v1/phones/demo/media/sample.png" => {
                            assert_eq!(headers["content-type"], "image/png");
                            Json(json!({"path":"sample.png","bytes":body.len(),"uri":"content://media/external/images/media/1"})).into_response()
                        }
                        "/v1/phones/busy/action" => (
                            StatusCode::CONFLICT,
                            Json(json!({"error":"lease required"})),
                        )
                            .into_response(),
                        _ => Json(json!({"ok":true})).into_response(),
                    }
                }
            },
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let file = home.join(".config/atlas/phone.json");
        fs::write(
            &file,
            json!({"url":url,"token":"phone-fixture"}).to_string(),
        )
        .unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        Self { home, url, calls }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atlas"));
        cmd.args(["phone", "--json"])
            .args(args)
            .current_dir(&self.home)
            .env_clear()
            .env("HOME", &self.home)
            .env("ATLAS_RENDER_URL", &self.url)
            .env("ATLAS_RENDER_TOKEN", "render-fixture")
            .env("ATLAS_TOKEN", "photo-fixture");
        cmd
    }

    async fn run(&self, args: &[&str], input: &[u8], ok: bool) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).await.unwrap();
        let result = child.wait_with_output().await.unwrap();
        assert_eq!(
            result.status.success(),
            ok,
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    }

    fn received(&mut self, method: Method, path: &str, body: Value) {
        let call = self.calls.try_recv().unwrap();
        assert_eq!(call.method, method);
        assert_eq!(call.path, format!("/v1/phones{path}"));
        if body.is_null() {
            assert!(call.body.is_empty());
        } else {
            assert_eq!(serde_json::from_slice::<Value>(&call.body).unwrap(), body);
        }
    }
}

#[tokio::test]
async fn explicit_lease_and_controls() {
    let mut f = Fixture::new().await;
    f.run(&["list"], b"", true).await;
    f.received(Method::GET, "", Value::Null);
    f.run(&["status", "demo"], b"", true).await;
    f.received(Method::GET, "/demo", Value::Null);
    f.run(&["lease", "demo"], b"", true).await;
    f.received(Method::POST, "/demo/lease", json!({"seconds":120}));
    f.run(&["lease", "demo", "--seconds", "900"], b"", true)
        .await;
    f.received(Method::POST, "/demo/lease", json!({"seconds":900}));
    for (args, payload) in [
        (vec!["wake", "demo"], json!({"action":"wake"})),
        (
            vec!["tap", "demo", "0", "16383"],
            json!({"action":"tap","x":0,"y":16383}),
        ),
        (
            vec!["swipe", "demo", "1", "2", "3", "4", "--duration-ms", "450"],
            json!({"action":"swipe","x":1,"y":2,"x2":3,"y2":4,"duration_ms":450}),
        ),
        (
            vec!["key", "demo", "Home"],
            json!({"action":"key","key":"home"}),
        ),
        (
            vec!["key", "demo", "paste"],
            json!({"action":"key","key":"paste"}),
        ),
        (
            vec!["launch", "demo", "org.example.demo"],
            json!({"action":"launch","package":"org.example.demo"}),
        ),
        (
            vec![
                "open",
                "demo",
                "org.example.demo",
                "https://example.org/demo",
            ],
            json!({"action":"open","package":"org.example.demo","url":"https://example.org/demo"}),
        ),
        (
            vec![
                "share",
                "demo",
                "org.example.demo",
                "content://media/external/images/media/1",
            ],
            json!({"action":"share","package":"org.example.demo","uri":"content://media/external/images/media/1"}),
        ),
        (
            vec!["stop", "demo", "org.example.demo"],
            json!({"action":"stop","package":"org.example.demo"}),
        ),
        (
            vec!["rotate", "demo", "270"],
            json!({"action":"rotate","rotation":270}),
        ),
        (
            vec!["reset-rotation", "demo"],
            json!({"action":"reset-rotation"}),
        ),
        (vec!["sleep", "demo"], json!({"action":"sleep"})),
    ] {
        f.run(&args, b"", true).await;
        f.received(Method::POST, "/demo/action", payload);
    }
    let out = f.run(&["text", "demo"], b"example text\n", true).await;
    assert!(!String::from_utf8_lossy(&out.stdout).contains("example text"));
    f.received(
        Method::POST,
        "/demo/action",
        json!({"action":"text","text":"example text"}),
    );
    f.run(&["release", "demo"], b"", true).await;
    f.received(Method::DELETE, "/demo/lease", Value::Null);
    let out = f.run(&["tap", "busy", "7", "8"], b"", false).await;
    assert!(String::from_utf8_lossy(&out.stderr).contains("lease required"));
    f.received(
        Method::POST,
        "/busy/action",
        json!({"action":"tap","x":7,"y":8}),
    );
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn private_captures_and_streaming_uploads() {
    let mut f = Fixture::new().await;
    for (cmd, filename, content) in [
        ("screen", "image.png", "png"),
        ("ui", "view.xml", "<ui/>"),
        ("record", "clip.mp4", "mp4"),
    ] {
        let out = f.run(&[cmd, "demo", "--out", filename], b"", true).await;
        let summary = serde_json::from_slice::<Value>(&out.stdout).unwrap();
        assert_eq!(summary["sha256"], sha256_hex(content.as_bytes()));
        let path = f.home.join(filename);
        assert_eq!(fs::read(&path).unwrap(), content.as_bytes());
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        if cmd == "record" {
            f.received(
                Method::POST,
                "/demo/record",
                json!({"seconds":10,"bitrate_mbps":8}),
            );
        } else {
            f.received(Method::GET, &format!("/demo/{cmd}"), Value::Null);
        }
        f.run(&[cmd, "demo", "--out", filename], b"", false).await;
        assert!(f.calls.try_recv().is_err());
    }
    f.run(&["screen", "invalid", "--out", "bad.png"], b"", false)
        .await;
    f.received(Method::GET, "/invalid/screen", Value::Null);
    assert!(!f.home.join("bad.png").exists());
    let bytes = vec![42u8; 1_100_000];
    fs::write(f.home.join("sample image.png"), &bytes).unwrap();
    f.run(&["upload", "demo", "sample image.png"], b"", false)
        .await;
    f.run(
        &["upload", "demo", "sample image.png", "--name", "sample.png"],
        b"",
        true,
    )
    .await;
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.method, Method::POST);
    assert_eq!(call.path, "/v1/phones/demo/media/sample.png");
    assert_eq!(&call.body[..], &bytes);
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn scoped_credentials_and_validation() {
    let mut f = Fixture::new().await;
    for args in [
        vec!["tap", "demo", "16384", "5"],
        vec!["rotate", "demo", "30"],
        vec!["status", "../other"],
        vec![
            "open",
            "demo",
            "org.example.demo",
            "http://example.org/demo",
        ],
        vec!["share", "demo", "org.example.demo", "file.png"],
        vec!["upload", "demo", "file.png", "--name", "../file.png"],
    ] {
        f.run(&args, b"", false).await;
    }
    let out = f
        .command(&["list"])
        .env("ATLAS_PHONE_URL", "http://localhost:8792")
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ATLAS_PHONE_TOKEN"));
    let cfg = f.home.join(".config/atlas/phone.json");
    fs::set_permissions(&cfg, fs::Permissions::from_mode(0o644)).unwrap();
    f.run(&["list"], b"", false).await;
    fs::remove_file(cfg).unwrap();
    let out = f.run(&["list"], b"", false).await;
    assert!(String::from_utf8_lossy(&out.stderr).contains("ATLAS_PHONE_URL"));
    let out = f
        .command(&["list"])
        .env("ATLAS_PHONE_URL", &f.url)
        .env("ATLAS_PHONE_TOKEN", "phone-fixture")
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    f.received(Method::GET, "", Value::Null);
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn oversized_media_does_not_create_output() {
    let mut f = Fixture::new().await;
    let result = f
        .run(
            &["screen", "large", "--out", "missing/shot.png"],
            b"",
            false,
        )
        .await;
    f.received(Method::GET, "/large/screen", Value::Null);
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("1152921504606846976 bytes") && error.contains("bytes free"),
        "{error}"
    );
    assert!(!f.home.join("missing").exists());
}
