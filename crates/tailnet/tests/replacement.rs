//! Run this test in a disposable Linux network namespace with iproute2.
//! It must never modify an existing interface.
#![cfg(target_os = "linux")]

use atlas_tailnet::Listener;
use axum::Router;
use std::{fs, path::Path, process::Command, time::Duration};

fn ip(args: &[&str]) {
    assert!(Command::new("ip").args(args).status().unwrap().success());
}

fn create_device() -> String {
    ip(&["link", "add", "tailscale0", "type", "dummy"]);
    ip(&["addr", "add", "100.64.0.1/32", "dev", "tailscale0"]);
    ip(&["link", "set", "tailscale0", "up"]);
    fs::read_to_string("/sys/class/net/tailscale0/ifindex").unwrap()
}

fn sockets() -> String {
    let output = Command::new("ss")
        .args(["-Hln4t", "sport = :9080"])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "requires a new network namespace and CAP_NET_ADMIN"]
async fn replaces_only_the_listener_on_interface_recreation() {
    assert_ne!(
        fs::read_link("/proc/self/ns/net").unwrap(),
        fs::read_link("/proc/1/ns/net").unwrap()
    );
    assert!(!Path::new("/sys/class/net/tailscale0").exists());
    assert!(sockets().is_empty());
    let first = create_device();
    let listener = Listener::bind("100.64.0.1:9080".parse().unwrap(), 64).unwrap();
    let server = tokio::spawn(listener.serve(Router::new()));
    tokio::task::yield_now().await;
    assert!(sockets().contains("%tailscale0:9080"));
    ip(&["link", "del", "tailscale0"]);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(sockets().is_empty());
    assert_ne!(first, create_device());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !sockets().contains("%tailscale0:9080") {
            assert!(!server.is_finished());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
    assert!(!server.is_finished());
    server.abort();
}
