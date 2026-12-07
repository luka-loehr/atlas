//! atlas-ml — the model worker.
//!
//! Two models, nothing generative:
//!
//!   * WeMM-Embedding-2B puts photos, videos and search text into one
//!     2048-dimensional space. It runs on the GPU in a llama.cpp server that
//!     this process starts on demand and stops again when idle, so the GPU
//!     is free whenever nothing is being embedded.
//!   * the vision stage, on ONNX Runtime (GPU): faces (SCRFD at two scales,
//!     AdaFace IR-101), animals (RF-DETR, pet-recognition-large) and text
//!     (PP-OCRv6), grouped into people and pets (grouping.rs)
//!
//! It drains the `embed` and `faces` jobs of the queue and answers on
//! loopback only:
//!
//!   GET  /health   what is loaded and what the queue holds
//!   POST /embed    {"text": "..."} -> {"still": [2048 floats], "clip": [...]}
//!                  the search as matched against stills and against clips
//!   POST /warm     load the embedding model now

mod animals;
mod config;
mod embedder;
mod faces;
mod grouping;
mod jobs;
mod ocr;
mod pixels;
mod runtime;
mod vision;

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use config::Config;
use embedder::Embedder;

pub struct Worker {
    pub cfg: Config,
    pub pool: deadpool_postgres::Pool,
    pub embedder: Embedder,
    pub vision: vision::child::Runner,
}

#[tokio::main]
async fn main() -> Result<()> {
    atlas_core::init_logging();
    let cfg = Config::from_env()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("analyze") {
        runtime::init()?;
        let result = vision::analyze_files(cfg.vision_models().map(|p| p.clone()), &args[1..]);
        if let Err(e) = &result {
            eprintln!("Error: {e:#}");
        }
        exit_now(if result.is_ok() { 0 } else { 1 });
    }
    if args.first().map(String::as_str) == Some("vision-worker") {
        let socket = args
            .get(1)
            .context("vision-worker requires a socket path argument")?;
        runtime::init()?;
        let pool = atlas_core::db::pool(4)?;
        let worker = Arc::new(Worker {
            embedder: Embedder::new(&cfg),
            vision: vision::child::Runner::default(),
            pool,
            cfg,
        });
        let result = vision::child::serve(worker, std::path::Path::new(socket)).await;
        if let Err(e) = &result {
            tracing::error!("vision worker failed: {e:#}");
        }
        exit_now(if result.is_ok() { 0 } else { 1 });
    }
    let pool = atlas_core::db::pool(4)?;
    let worker = Arc::new(Worker {
        embedder: Embedder::new(&cfg),
        vision: vision::child::Runner::default(),
        pool,
        cfg,
    });

    tokio::spawn(jobs::run(worker.clone()));
    tokio::spawn(grouping::run(worker.clone()));
    tokio::spawn(embedder::unload_when_idle(worker.clone()));

    let router = Router::new()
        .route("/health", get(health))
        .route("/embed", post(embed))
        .route("/warm", post(warm))
        .with_state(worker.clone());
    let listener = tokio::net::TcpListener::bind(&worker.cfg.bind)
        .await
        .with_context(|| format!("cannot bind {}", worker.cfg.bind))?;
    tracing::info!(
        "atlas-ml {} on {}",
        env!("CARGO_PKG_VERSION"),
        worker.cfg.bind
    );
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        })
        .await?;
    jobs::release(&worker).await;
    worker.vision.unload().await;
    worker.embedder.unload().await;
    exit_now(0)
}

/// Ends the process without running native destructors. ONNX Runtime's CUDA
/// provider races its own teardown at exit and can corrupt the heap then (one
/// exit in three, measured 2026-11-07; 50 analyses in one process under
/// glibc's strict heap checks were clean). By this point the jobs are handed
/// back and the embedding model is stopped: nothing is left to tear down.
fn exit_now(code: i32) -> ! {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe extern "C" {
        fn _exit(code: i32) -> !;
    }
    // SAFETY: _exit only ends the process
    unsafe { _exit(code) }
}

async fn health(State(worker): State<Arc<Worker>>) -> Json<Value> {
    let queue = async {
        let c = worker.pool.get().await.ok()?;
        let rows = c
            .query(
                "SELECT kind, status, count(*) FROM ingest_jobs
                 WHERE kind IN ('embed', 'faces') AND status <> 'done' GROUP BY kind, status",
                &[],
            )
            .await
            .ok()?;
        let mut queue = serde_json::Map::new();
        for row in rows {
            let key = format!("{}_{}", row.get::<_, String>(0), row.get::<_, String>(1));
            queue.insert(key, json!(row.get::<_, i64>(2)));
        }
        Some(Value::Object(queue))
    }
    .await;
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "embedder": worker.embedder.state(),
        "embed_model": worker.cfg.embed_model.file_name().map(|n| n.to_string_lossy().into_owned()),
        "vision": worker.cfg.vision_models().iter().all(|p| p.exists()),
        "queue": queue,
    }))
}

#[derive(Deserialize)]
struct EmbedRequest {
    text: String,
}

async fn embed(
    State(worker): State<Arc<Worker>>,
    Json(request): Json<EmbedRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let text: String = request.text.trim().chars().take(400).collect();
    if text.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "text required".into()));
    }
    match worker.embedder.embed_query(&text).await {
        Ok(query) => Ok(Json(json!({ "still": query.still, "clip": query.clip }))),
        Err(e) => {
            tracing::error!("text embedding failed: {e:#}");
            Err((StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))
        }
    }
}

async fn warm(State(worker): State<Arc<Worker>>) -> StatusCode {
    match worker.embedder.warm().await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(e) => {
            tracing::error!("could not load the embedding model: {e:#}");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}
