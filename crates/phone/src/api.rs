use crate::{
    Shared,
    actions::{Action, Recording},
    adb::{self, FAILED},
    auth::Caller,
    media,
    session::Phone,
};
use axum::{
    Extension, Json,
    body::Body,
    extract::{Path, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::io::ReaderStream;

#[derive(Debug)]
pub struct Error(pub StatusCode, pub &'static str);
pub type Result<T> = std::result::Result<T, Error>;
impl Error {
    pub fn invalid(message: &'static str) -> Self {
        Self(StatusCode::BAD_REQUEST, message)
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

fn parse<T>(input: std::result::Result<Json<T>, JsonRejection>) -> Result<T> {
    input
        .map(|v| v.0)
        .map_err(|e| Error(e.status(), "invalid request body"))
}

fn scoped(state: &Shared, owner: usize, name: &str) -> Result<Arc<Phone>> {
    state
        .phones
        .get(name)
        .filter(|_| state.clients[owner].devices.iter().any(|n| n == name))
        .cloned()
        .ok_or(Error(StatusCode::NOT_FOUND, "unknown phone"))
}

pub async fn list(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
) -> Json<Value> {
    let client = &state.clients[owner];
    let phones = client
        .devices
        .iter()
        .map(|name| state.phones[name].detail(owner))
        .collect::<Vec<_>>();
    Json(json!({"version":env!("CARGO_PKG_VERSION"),"owner":client.owner,"phones":phones}))
}

pub async fn detail(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
    Path(name): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(scoped(&state, owner, &name)?.detail(owner)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    #[serde(default = "seconds")]
    seconds: u64,
}
fn seconds() -> u64 {
    120
}

pub async fn lease(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
    Path(name): Path<String>,
    body: std::result::Result<Json<Lease>, JsonRejection>,
) -> Result<Json<Value>> {
    let phone = scoped(&state, owner, &name)?;
    state.refresh().await;
    Ok(Json(phone.lease(owner, parse(body)?.seconds)?))
}

pub async fn release(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
    Path(name): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(scoped(&state, owner, &name)?.release(owner)?))
}

pub async fn action(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
    Path(name): Path<String>,
    body: std::result::Result<Json<Action>, JsonRejection>,
) -> Result<Json<Value>> {
    let phone = scoped(&state, owner, &name)?;
    let command = parse(body)?.command(&phone.device)?;
    let permit = phone.admit(owner, None)?;
    tokio::spawn(async move { state.adb.action(permit.target(&state.adb)?, command).await })
        .await
        .map_err(|_| FAILED)??;
    Ok(Json(json!({"ok":true})))
}

pub async fn screen(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
    Path(name): Path<String>,
) -> Result<Response> {
    let permit = scoped(&state, owner, &name)?.admit(owner, None)?;
    let bytes = state.adb.screen(permit.target(&state.adb)?).await?;
    Ok(([(header::CONTENT_TYPE, "image/png")], bytes).into_response())
}

// Detach bounded operations which own remote temporary files. If the HTTP
// client disconnects, cleanup still runs before the operation slot is released.
pub async fn ui(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
    Path(name): Path<String>,
) -> Result<Response> {
    let permit = scoped(&state, owner, &name)?.admit(owner, None)?;
    let bytes = tokio::spawn(async move { state.adb.ui(permit.target(&state.adb)?).await })
        .await
        .map_err(|_| FAILED)??;
    Ok(([(header::CONTENT_TYPE, "application/xml")], bytes).into_response())
}

pub async fn record(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
    Path(name): Path<String>,
    body: std::result::Result<Json<Recording>, JsonRejection>,
) -> Result<Response> {
    let spec = parse(body)?;
    spec.validate()?;
    let permit = scoped(&state, owner, &name)?.admit(owner, Some(spec.seconds))?;
    let (file, len) =
        tokio::spawn(async move { state.adb.record(permit.target(&state.adb)?, spec).await })
            .await
            .map_err(|_| FAILED)??;
    Ok((
        [
            (header::CONTENT_TYPE, "video/mp4".to_owned()),
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        Body::from_stream(ReaderStream::new(file)),
    )
        .into_response())
}

pub async fn upload(
    State(state): State<Shared>,
    Extension(Caller(owner)): Extension<Caller>,
    Path((name, filename)): Path<(String, String)>,
    body: Body,
) -> Result<Json<Value>> {
    let phone = scoped(&state, owner, &name)?;
    let kind = media::Kind::from_name(&filename)?;
    let permit = phone.admit(owner, None)?;
    let (file, n) = media::receive(body, kind).await?;
    state.refresh().await;
    let value = tokio::spawn(async move {
        media::publish(
            &state.adb,
            permit.target(&state.adb)?,
            kind,
            &filename,
            file,
            n,
        )
        .await
    })
    .await
    .map_err(|_| adb::FAILED)??;
    Ok(Json(value))
}
