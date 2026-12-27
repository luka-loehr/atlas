//! Bind each scoped credential to the source seen on the Tailscale interface.
use axum::http::{HeaderMap, header};
use sha2::{Digest, Sha256};
use std::net::Ipv4Addr;
use subtle::ConstantTimeEq;

pub fn tailnet(ip: Ipv4Addr) -> bool {
    u32::from(ip) >> 22 == u32::from(Ipv4Addr::new(100, 64, 0, 0)) >> 22
}

fn bearer_hash(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?.strip_prefix("Bearer ")?;
    if values.next().is_some()
        || !(32..=256).contains(&value.len())
        || value.bytes().any(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    let digest = Sha256::digest(value);
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn matches(hash: &str, expected: &str) -> bool {
    bool::from(hash.as_bytes().ct_eq(expected.as_bytes()))
}

use crate::Shared;
use axum::{
    Json,
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::net::SocketAddr;

#[derive(Clone, Copy)]
pub struct Caller(pub usize);

pub async fn authorize(
    State(state): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let caller = bearer_hash(request.headers()).and_then(|value| {
        state
            .clients
            .iter()
            .position(|c| addr.ip() == c.ip && matches(&value, &c.sha256))
    });
    let mut res = if let Some(index) = caller {
        request.extensions_mut().insert(Caller(index));
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error":"phone authorization required"})),
        )
            .into_response()
    };
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}
