//! Non-blocking outbound webhook emitter for Bots Modular Connectors.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::config::BotsWebhookConfig;

const QUEUE_CAPACITY: usize = 256;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ATTEMPTS: usize = 3;
const RETRY_BACKOFFS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connector {
    Photos,
    Files,
}

impl Connector {
    pub fn slug(self) -> &'static str {
        match self {
            Self::Photos => "atlas_photos",
            Self::Files => "atlas_files",
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebhookJob {
    pub connector: Connector,
    pub event: &'static str,
    pub payload: Value,
}

#[derive(Serialize)]
struct WebhookEnvelope<'a> {
    account_id: &'a str,
    event: &'a str,
    from_bot: bool,
    payload: &'a Value,
}

/// Non-blocking outbound webhook dispatcher backed by a bounded channel and a
/// background `tokio::spawn` worker. When disabled, every emit is a no-op.
#[derive(Clone, Default)]
pub struct WebhookEmitter {
    tx: Option<mpsc::Sender<WebhookJob>>,
}

impl WebhookEmitter {
    /// Create a new emitter. Spawns a background worker when `cfg` is `Some`.
    pub fn new(cfg: Option<&BotsWebhookConfig>) -> Self {
        Self::with_backoffs(cfg, RETRY_BACKOFFS)
    }

    fn with_backoffs(cfg: Option<&BotsWebhookConfig>, backoffs: [Duration; 2]) -> Self {
        let Some(cfg) = cfg else {
            return Self { tx: None };
        };
        let client = match reqwest::Client::builder().timeout(HTTP_TIMEOUT).build() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("bots webhooks disabled: failed to build HTTP client: {e}");
                return Self { tx: None };
            }
        };
        let (tx, rx) = mpsc::channel::<WebhookJob>(QUEUE_CAPACITY);
        let worker_cfg = cfg.clone();
        tracing::info!(
            events_base_url = %worker_cfg.events_base_url,
            account_id = %worker_cfg.account_id,
            "bots webhooks enabled"
        );
        tokio::spawn(run_worker(rx, client, worker_cfg, backoffs));
        Self { tx: Some(tx) }
    }

    pub fn is_enabled(&self) -> bool {
        self.tx.is_some()
    }

    /// Enqueue a webhook job without blocking. Drops the job with a warning if
    /// the bounded queue is full or the worker has stopped.
    pub fn emit(&self, connector: Connector, event: &'static str, payload: Value) {
        let Some(tx) = &self.tx else {
            return;
        };
        let job = WebhookJob {
            connector,
            event,
            payload,
        };
        match tx.try_send(job) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(job)) => {
                tracing::warn!(
                    connector = job.connector.slug(),
                    event = job.event,
                    "bots webhook queue full; dropping event"
                );
            }
            Err(mpsc::error::TrySendError::Closed(job)) => {
                tracing::warn!(
                    connector = job.connector.slug(),
                    event = job.event,
                    "bots webhook worker closed; dropping event"
                );
            }
        }
    }

    pub fn emit_photos(&self, event: &'static str, payload: Value) {
        self.emit(Connector::Photos, event, payload);
    }

    pub fn emit_files(&self, event: &'static str, payload: Value) {
        self.emit(Connector::Files, event, payload);
    }
}

async fn run_worker(
    mut rx: mpsc::Receiver<WebhookJob>,
    client: reqwest::Client,
    cfg: BotsWebhookConfig,
    backoffs: [Duration; 2],
) {
    while let Some(job) = rx.recv().await {
        deliver_job(&client, &cfg, &job, &backoffs).await;
    }
}

async fn deliver_job(
    client: &reqwest::Client,
    cfg: &BotsWebhookConfig,
    job: &WebhookJob,
    backoffs: &[Duration; 2],
) {
    let url = format!("{}/{}", cfg.events_base_url, job.connector.slug());
    let envelope = WebhookEnvelope {
        account_id: &cfg.account_id,
        event: job.event,
        from_bot: false,
        payload: &job.payload,
    };

    for attempt in 1..=MAX_ATTEMPTS {
        let res = client
            .post(&url)
            .bearer_auth(&cfg.push_secret)
            .json(&envelope)
            .send()
            .await;

        match res {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return;
                }
                if status.is_server_error() {
                    if attempt < MAX_ATTEMPTS {
                        let delay = backoffs[attempt - 1];
                        tracing::warn!(
                            connector = job.connector.slug(),
                            event = job.event,
                            status = status.as_u16(),
                            attempt,
                            "bots webhook failed with 5xx; retrying"
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    tracing::warn!(
                        connector = job.connector.slug(),
                        event = job.event,
                        status = status.as_u16(),
                        attempt,
                        "bots webhook failed after max attempts"
                    );
                    return;
                }
                tracing::warn!(
                    connector = job.connector.slug(),
                    event = job.event,
                    status = status.as_u16(),
                    "bots webhook rejected with non-retryable status"
                );
                return;
            }
            Err(e) => {
                if attempt < MAX_ATTEMPTS {
                    let delay = backoffs[attempt - 1];
                    tracing::warn!(
                        connector = job.connector.slug(),
                        event = job.event,
                        attempt,
                        error = %e,
                        "bots webhook network error; retrying"
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                tracing::warn!(
                    connector = job.connector.slug(),
                    event = job.event,
                    attempt,
                    error = %e,
                    "bots webhook failed with network error after max attempts"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;

    #[derive(Debug)]
    struct CapturedRequest {
        connector: String,
        auth: Option<String>,
        body: Value,
    }

    async fn spawn_mock_server() -> (String, mpsc::UnboundedReceiver<CapturedRequest>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/v1/connectors/events/{connector}",
                post(
                    |Path(connector): Path<String>,
                     headers: HeaderMap,
                     State(tx): State<mpsc::UnboundedSender<CapturedRequest>>,
                     Json(body): Json<Value>| async move {
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let _ = tx.send(CapturedRequest {
                            connector,
                            auth,
                            body,
                        });
                        StatusCode::ACCEPTED
                    },
                ),
            )
            .with_state(tx);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/v1/connectors/events"), rx)
    }

    #[tokio::test]
    async fn emits_photos_and_files_with_auth_and_envelope() {
        let (base_url, mut rx) = spawn_mock_server().await;
        let cfg = BotsWebhookConfig {
            events_base_url: base_url,
            push_secret: "super-secret-token".into(),
            account_id: "acct_123".into(),
        };
        let emitter = WebhookEmitter::with_backoffs(
            Some(&cfg),
            [Duration::from_millis(5), Duration::from_millis(10)],
        );
        assert!(emitter.is_enabled());

        emitter.emit_photos(
            "photo.uploaded",
            json!({
                "asset_id": "abc123",
                "media_type": "photo",
                "filename": "IMG_0001.JPG",
                "size_bytes": 4096,
            }),
        );
        emitter.emit_files(
            "file.created",
            json!({
                "file_id": 42,
                "name": "report.pdf",
                "folder_id": null,
                "size_bytes": 1024,
                "mime": "application/pdf",
            }),
        );

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for photos webhook")
            .expect("channel closed");
        assert_eq!(first.connector, "atlas_photos");
        assert_eq!(first.auth.as_deref(), Some("Bearer super-secret-token"));
        assert_eq!(
            first.body,
            json!({
                "account_id": "acct_123",
                "event": "photo.uploaded",
                "from_bot": false,
                "payload": {
                    "asset_id": "abc123",
                    "media_type": "photo",
                    "filename": "IMG_0001.JPG",
                    "size_bytes": 4096,
                }
            })
        );

        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for files webhook")
            .expect("channel closed");
        assert_eq!(second.connector, "atlas_files");
        assert_eq!(second.auth.as_deref(), Some("Bearer super-secret-token"));
        assert_eq!(
            second.body,
            json!({
                "account_id": "acct_123",
                "event": "file.created",
                "from_bot": false,
                "payload": {
                    "file_id": 42,
                    "name": "report.pdf",
                    "folder_id": null,
                    "size_bytes": 1024,
                    "mime": "application/pdf",
                }
            })
        );
    }

    #[tokio::test]
    async fn disabled_emitter_is_graceful_noop() {
        let emitter = WebhookEmitter::new(None);
        assert!(!emitter.is_enabled());
        emitter.emit_photos("photo.uploaded", json!({ "asset_id": "noop" }));
        emitter.emit_files("file.updated", json!({ "file_id": 1 }));
    }

    #[tokio::test]
    async fn retries_on_5xx_and_does_not_retry_4xx() {
        let attempts_5xx = Arc::new(AtomicUsize::new(0));
        let attempts_4xx = Arc::new(AtomicUsize::new(0));
        let (done_tx, mut done_rx) = mpsc::unbounded_channel::<&'static str>();

        let app = Router::new()
            .route(
                "/atlas_photos",
                post({
                    let attempts = attempts_5xx.clone();
                    let done_tx = done_tx.clone();
                    move || {
                        let attempts = attempts.clone();
                        let done_tx = done_tx.clone();
                        async move {
                            let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                            if n < 3 {
                                StatusCode::INTERNAL_SERVER_ERROR
                            } else {
                                let _ = done_tx.send("5xx_recovered");
                                StatusCode::OK
                            }
                        }
                    }
                }),
            )
            .route(
                "/atlas_files",
                post({
                    let attempts = attempts_4xx.clone();
                    let done_tx = done_tx.clone();
                    move || {
                        let attempts = attempts.clone();
                        let done_tx = done_tx.clone();
                        async move {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            let _ = done_tx.send("4xx_seen");
                            StatusCode::BAD_REQUEST
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = BotsWebhookConfig {
            events_base_url: format!("http://{addr}"),
            push_secret: "secret".into(),
            account_id: "acct".into(),
        };
        let emitter = WebhookEmitter::with_backoffs(
            Some(&cfg),
            [Duration::from_millis(5), Duration::from_millis(10)],
        );

        emitter.emit_photos(
            "album.updated",
            json!({ "album_id": 1, "action": "create" }),
        );
        let msg = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg, "5xx_recovered");
        assert_eq!(attempts_5xx.load(Ordering::SeqCst), 3);

        emitter.emit_files("file.updated", json!({ "file_id": 2, "action": "rename" }));
        let msg = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg, "4xx_seen");
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(attempts_4xx.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn config_debug_redacts_push_secret() {
        let cfg = BotsWebhookConfig {
            events_base_url: "https://bots.example.com/v1/connectors/events".into(),
            push_secret: "do-not-leak-me".into(),
            account_id: "user-1".into(),
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("do-not-leak-me"));
        assert!(rendered.contains("[REDACTED]"));
    }
}
