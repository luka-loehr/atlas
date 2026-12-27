use super::*;
use adb::{Connection, connection};
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use tower::ServiceExt;

fn config() -> Config {
    let digest = Sha256::digest("x".repeat(32))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    serde_json::from_value(json!({
        "listen":"100.64.0.2:8792",
        "clients":[{"owner":"test","ip":"100.64.0.3","sha256":digest,"devices":["demo"]}],
        "devices":[{"name":"demo","serial":"test1","packages":["org.example.editor"]},
                   {"name":"hidden","serial":"test2"}]
    }))
    .unwrap()
}

#[test]
fn validate_config_and_scopes() {
    config().validate().unwrap();
    let mut c = config();
    c.listen = "0.0.0.0:8792".parse().unwrap();
    assert!(c.validate().is_err());
    let mut c = config();
    c.clients[0].devices.push("absent".into());
    assert!(c.validate().is_err());
    let mut c = config();
    c.devices[0].serial = "127.0.0.1:5555".into();
    assert!(c.validate().is_err());
    for name in ["org.example", "com.example_1.test"] {
        assert!(package(name))
    }
    for name in [
        "",
        ".foo",
        "com.example app",
        "com.example;other",
        "com.1bad",
    ] {
        assert!(!package(name))
    }
}

#[test]
fn only_unique_authorized_usb_devices_are_ready() {
    let ready = "test1 device usb:1-6.3 product:demo transport_id:2";
    assert_eq!(connection(Some(ready), "test1"), Connection::Ready(2));
    assert_eq!(
        connection(Some(&ready.replace("usb:", "")), "test1"),
        Connection::Ready(2)
    );
    assert_eq!(connection(Some(ready), "missing"), Connection::Disconnected);
    assert_eq!(
        connection(Some("test1 unauthorized usb:1-1 transport_id:2"), "test1"),
        Connection::Unauthorized
    );
    assert_eq!(
        connection(Some("test1 offline"), "test1"),
        Connection::Offline
    );
    assert_eq!(
        connection(Some("test1 device product:demo transport_id:2"), "test1"),
        Connection::Unavailable
    );
    assert_eq!(
        connection(Some(&format!("{ready}\n{ready}")), "test1"),
        Connection::Unavailable
    );
}

#[test]
fn lease_gates_concurrent_operations() {
    let mock = Mock::new();
    let adb = mock.adb();
    let phone = Arc::new(Phone::new(config().devices.remove(0)));
    assert!(phone.lease(0, 120).is_err());
    phone.observe(Connection::Ready(2), adb.bridge());
    assert!(phone.lease(0, 0).is_err());
    assert!(phone.lease(0, 901).is_err());
    phone.lease(0, 30).unwrap();
    assert!(phone.lease(1, 30).is_err());
    assert!(phone.release(1).is_err());
    assert!(phone.admit(0, Some(30)).is_err());
    let record = phone.admit(0, Some(5)).unwrap();
    let tap = phone.admit(0, None).unwrap();
    assert!(phone.admit(0, Some(5)).is_err());
    assert!(phone.admit(1, None).is_err());
    assert!(phone.admit(0, None).is_err());
    assert!(phone.release(0).is_err());
    phone.lease(0, 90).unwrap();
    drop((tap, record));
    phone.release(0).unwrap();
    phone.lease(1, 10).unwrap();
    phone.observe(Connection::Ready(3), adb.bridge());
    assert!(phone.admit(1, None).is_err());
}

#[test]
fn validate_actions() {
    use actions::Action;
    let d = &config().devices[0];
    let valid = |v: Value| serde_json::from_value::<Action>(v).is_ok_and(|a| a.command(d).is_ok());
    for v in [
        json!({"action":"swipe","x":0,"y":1,"x2":100,"y2":30}),
        json!({"action":"open","package":"org.example.editor","url":"https://example.org/watch?id=123"}),
        json!({"action":"text","text":"Test demo-1.0"}),
        json!({"action":"reset-rotation"}),
    ] {
        assert!(valid(v))
    }
    for v in [
        json!({"action":"shell"}),
        json!({"action":"wake","args":["bad"]}),
        json!({"action":"tap","x":16384,"y":5}),
        json!({"action":"key","key":"power"}),
        json!({"action":"rotate","rotation":360}),
        json!({"action":"share","package":"org.example.editor","uri":"file:///tmp/test"}),
        json!({"action":"stop","package":"org.example.another"}),
    ] {
        assert!(!valid(v))
    }
    for text in [
        "", "\n", "a;b", "x\"", "a%s", "a&b", "a|b", "$(other)", "hello'",
    ] {
        assert!(!valid(json!({"action":"text","text":text})))
    }
    for url in [
        "http://example.org",
        "https://example.org:8080",
        "https://other@example.org",
        "https://example.org/path;",
        "https://example.org/quote'",
        "https://127.0.0.1/",
    ] {
        assert!(!valid(
            json!({"action":"open","package":"org.example.editor","url":url})
        ))
    }
    for name in [
        "../x.mp4",
        "hello there.jpg",
        "archive.zip",
        "x.mp4.png",
        ".png",
        "name&.webp",
    ] {
        assert!(media::Kind::from_name(name).is_err())
    }
}

// Exercise the router, including the process boundary, without ADB or a phone.
struct Mock(std::path::PathBuf);
impl Mock {
    fn new() -> Self {
        let path = std::path::Path::new("/tmp")
            .join(format!("phone-test-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&path).unwrap();
        let executable = path.join("adb");
        std::fs::write(&executable,r#"#!/bin/sh
set -eu
if [ "$*" = "devices -l" ]; then
    echo "test1 device usb:1-2 product:demo transport_id:3"
    exit
fi
[ "$1 $2" = "-s test1" ]
shift 2
case "$*" in
    "exec-out screencap -p") printf '\211PNG\r\n\032\nIEND\256B\140\202' ;;
    "exec-out cat /data/local/tmp/atlas-"*.xml) echo '<?xml version="1.0"?><hierarchy></hierarchy>' ;;
    "exec-out cat /data/local/tmp/atlas-"*.mp4) printf '\000\000\000\030ftypisom' ;;
    "shell -n -T input tap 1 2"|"shell -n -T uiautomator dump "*|"shell -n -T screenrecord "*|"shell -n -T rm -f "*) ;;
    "shell -n -T mkdir "*|"shell -n -T mv -n "*|"shell -n -T rmdir "*|"shell -n -T am broadcast "*) ;;
    "shell -T cat > /sdcard/Movies/Atlas/"*) cat >/dev/null ;;
    "shell -n -T stat -c %s "*) echo 12 ;;
    "shell -n -T content query --uri content://media/external/video/media "*)
        filename=$(printf '%s' "$*" | cut -d"'" -f2)
        echo "Row: 0 _id=42, _data=/storage/emulated/0/Movies/Atlas/$filename" ;;
    "shell -n -T pm list packages "*) echo "package:org.example.editor" ;;
    "shell -n -T cmd package resolve-activity "*) echo "org.example.editor/.MainActivity" ;;
    "shell -n -T am start "*"-n org.example.editor/.MainActivity") ;;
    *) exit 1 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::net::UnixListener::bind(path.join("bridge")).unwrap();
        Self(path)
    }

    fn adb(&self) -> Adb {
        Adb {
            binary: self.0.join("adb"),
            socket: self.0.join("bridge"),
        }
    }
}
impl Drop for Mock {
    fn drop(&mut self) {
        std::fs::remove_file(self.0.join("bridge")).unwrap();
        std::fs::remove_file(self.0.join("adb")).unwrap();
        std::fs::remove_dir(&self.0).unwrap();
    }
}

async fn call(
    router: &Router,
    method: &str,
    path: &str,
    data: impl Into<Body>,
    status: StatusCode,
) -> Vec<u8> {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/v1/phones{path}"))
                .method(method)
                .extension(ConnectInfo(
                    "100.64.0.3:3500".parse::<SocketAddr>().unwrap(),
                ))
                .header(header::AUTHORIZATION, format!("Bearer {}", "x".repeat(32)))
                .header(header::CONTENT_TYPE, "application/json")
                .body(data.into())
                .unwrap(),
        )
        .await
        .unwrap();
    let code = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    assert_eq!(code, status, "{method} {path}: {bytes:?}");
    bytes.to_vec()
}

#[tokio::test]
async fn api_exercises_adb_and_rejects_out_of_scope_requests() {
    use StatusCode as S;
    let mock = Mock::new();
    let state = App::new(config(), mock.adb());
    state.refresh().await;
    let router = router(state);
    for (peer, key) in [("100.64.0.4:20", "x"), ("100.64.0.3:20", "y")] {
        let res = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/phones")
                    .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
                    .header(header::AUTHORIZATION, format!("Bearer {}", key.repeat(32)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), S::UNAUTHORIZED);
    }
    let list = String::from_utf8(call(&router, "GET", "", "", S::OK).await).unwrap();
    assert!(list.contains("ready") && !list.contains("hidden") && !list.contains("test1"));
    call(&router, "GET", "/hidden", "", S::NOT_FOUND).await;
    call(&router, "GET", "/demo/screen", "", S::CONFLICT).await;
    call(&router, "POST", "/demo/lease", "{}", S::OK).await;
    call(
        &router,
        "POST",
        "/demo/action",
        r#"{"action":"tap","x":1,"y":2}"#,
        S::OK,
    )
    .await;
    call(
        &router,
        "POST",
        "/demo/action",
        r#"{"action":"launch","package":"org.example.editor"}"#,
        S::OK,
    )
    .await;
    call(&router, "GET", "/demo/screen", "", S::OK).await;
    call(&router, "GET", "/demo/ui", "", S::OK).await;
    let movie = call(&router, "POST", "/demo/record", r#"{"seconds":2}"#, S::OK).await;
    assert_eq!(&movie[4..8], b"ftyp");
    call(
        &router,
        "POST",
        "/demo/media/a.jpg",
        movie.clone(),
        S::BAD_REQUEST,
    )
    .await;
    let res = call(&router, "POST", "/demo/media/a.mp4", movie, S::OK).await;
    let v: Value = serde_json::from_slice(&res).unwrap();
    assert_eq!(v["uri"], "content://media/external/video/media/42");
    call(&router, "DELETE", "/demo/lease", "", S::OK).await;
    call(&router, "GET", "/demo/ui", "", S::CONFLICT).await;
}

#[test]
fn old_lease_cannot_target_reused_transport_after_bridge_restart() {
    let mock = Mock::new();
    let adb = mock.adb();
    let phone = Arc::new(Phone::new(config().devices.remove(0)));
    phone.observe(Connection::Ready(1), adb.bridge());
    phone.lease(0, 30).unwrap();
    let pending = phone.admit(0, None).unwrap();
    assert!(pending.target(&adb).is_ok());
    // Bind the new socket before unlinking the prior one, ensuring distinct inodes.
    let new = mock.0.join("new");
    std::os::unix::net::UnixListener::bind(&new).unwrap();
    std::fs::rename(new, &adb.socket).unwrap();
    assert!(pending.target(&adb).is_err());
    phone.observe(Connection::Ready(1), adb.bridge());
    drop(pending);
    assert!(phone.admit(0, None).is_err());
    phone.lease(0, 30).unwrap();
    assert!(phone.admit(0, None).is_ok());
}

#[test]
fn explicit_launcher_must_belong_to_allowed_package() {
    let package = "org.example.editor";
    for class in [".MainActivity", "org.example.launcher.Screen", "a"] {
        let text = format!("resolved\n{package}/{class}\n");
        assert_eq!(
            adb::launcher(&text, package).unwrap(),
            format!("{package}/{class}")
        );
    }
    for bad in [
        "org.example.editor/..Main",
        "org.other/.Main",
        "org.example.editor/..",
        "org.example.editor/.Main;bad",
        "org.example.editor/$HOME",
        "not found",
    ] {
        assert!(adb::launcher(bad, package).is_err());
    }
}
