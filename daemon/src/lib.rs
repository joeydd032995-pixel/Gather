pub mod adapters;
pub mod agent;
pub mod auth;
pub mod auth_token;
pub mod autoimport;
pub mod cluster;
pub mod config;
pub mod db;
pub mod decide;
pub mod entities;
pub mod error;
pub mod extract;
pub mod grpc;
pub mod library;
pub mod photo;
pub mod projects;
pub mod routes;
pub mod safety;
pub mod scan;
pub mod tune;

use std::sync::Arc;
use std::time::Duration;

use metrics_exporter_prometheus::PrometheusHandle;
use sqlx::PgPool;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::config::Config;
use crate::extract::ollama::OllamaClient;

/// Global request-rate limiter shared by the REST and gRPC surfaces.
pub type SharedRateLimiter = Arc<governor::DefaultDirectRateLimiter>;

/// Build a shared global rate limiter, or None when `rps == 0` (disabled).
pub fn build_rate_limiter(rps: u32) -> Option<SharedRateLimiter> {
    std::num::NonZeroU32::new(rps).map(|rps| {
        Arc::new(governor::RateLimiter::direct(governor::Quota::per_second(
            rps,
        )))
    })
}

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Arc<Config>,
    pub metrics: PrometheusHandle,
    /// Shared Ollama client for server-side query embedding.
    /// None when GATHER_OLLAMA_URL is unset.
    pub ollama: Option<Arc<OllamaClient>>,
    /// Shared request-rate limiter; None when GATHER_RATE_LIMIT_RPS=0.
    pub rate_limiter: Option<SharedRateLimiter>,
}

pub fn init_tracing(json: bool) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn,tower_http=info"));
    // Colour codes only on a terminal: the desktop app sends this to
    // daemon.log, where they would be noise in a text editor.
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let fmt_layer = if json {
        tracing_subscriber::fmt::layer().json().boxed()
    } else {
        tracing_subscriber::fmt::layer().with_ansi(ansi).boxed()
    };
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .init();
}

pub fn describe_metrics() {
    metrics::describe_counter!(
        "gather_entity_merges_total",
        "Entity merges performed (manual, tray-accepted or automatic)"
    );
    metrics::describe_counter!("gather_entity_unmerges_total", "Entity merges undone");
    metrics::describe_counter!(
        "gather_ingest_files_total",
        "Uploaded files by artifact kind and outcome (accepted/deduplicated/rejected)"
    );
    metrics::describe_counter!(
        "gather_ingest_artifacts_total",
        "New (non-deduplicated) artifacts stored, by kind"
    );
    metrics::describe_counter!(
        "gather_ingest_messages_total",
        "Normalized messages ingested, by source platform"
    );
    metrics::describe_counter!(
        "gather_extraction_segments_total",
        "Document segments produced, by extraction tool"
    );
    metrics::describe_counter!(
        "gather_extraction_units_total",
        "Atomic units produced by the extraction pipeline, by method and status"
    );
    metrics::describe_counter!(
        "gather_extraction_ocr_total",
        "Image OCR attempts, by outcome status"
    );
    metrics::describe_counter!(
        "gather_contradictions_resolved_total",
        "Contradictions resolved, by resolution"
    );
    metrics::describe_counter!(
        "gather_contradictions_detected_total",
        "Contradictions detected by the scanner, by detection method"
    );
    metrics::describe_histogram!(
        "gather_scan_duration_seconds",
        "Contradiction scan pass duration"
    );
    metrics::describe_gauge!(
        "gather_api_auth_enabled",
        "1 when /api/v1 requires a bearer token, 0 when the API is open (loopback only)"
    );
    metrics::describe_gauge!(
        "gather_contradictions_open",
        "Contradictions currently awaiting review"
    );
    metrics::describe_gauge!(
        "gather_extraction_backlog",
        "Documents/images still waiting for extraction, by modality"
    );
    metrics::describe_gauge!(
        "gather_review_queue_open",
        "Items parked in the review queue for optional human attention"
    );
    metrics::describe_gauge!(
        "gather_realdata_precision",
        "Auto-admitted units kept vs rejected by the user (confirms / (confirms + rejects))"
    );
    metrics::describe_gauge!(
        "gather_decision_threshold",
        "Decision thresholds in force (tuned from feedback or env default), by key"
    );
    metrics::describe_counter!(
        "gather_tuning_changes_total",
        "Threshold changes made by the auto-tuner, by key and direction"
    );
    metrics::describe_histogram!(
        "gather_graph_query_duration_seconds",
        "Knowledge-graph traversal latency"
    );
    metrics::describe_histogram!(
        "gather_http_request_duration_seconds",
        "HTTP request latency by route"
    );
}

/// Background refresher for gauges that mirror database state.
pub async fn gauge_refresher(pool: PgPool) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    loop {
        interval.tick().await;
        if let Ok((open,)) =
            sqlx::query_as::<_, (i64,)>("SELECT count(*) FROM contradictions WHERE status = 'open'")
                .fetch_one(&pool)
                .await
        {
            metrics::gauge!("gather_contradictions_open").set(open as f64);
        }
        if let Ok((docs,)) = sqlx::query_as::<_, (i64,)>(
            "SELECT count(*) FROM documents WHERE extraction_status IN ('pending','processing')",
        )
        .fetch_one(&pool)
        .await
        {
            metrics::gauge!("gather_extraction_backlog", "modality" => "document").set(docs as f64);
        }
        if let Ok((imgs,)) = sqlx::query_as::<_, (i64,)>(
            "SELECT count(*) FROM images WHERE ocr_status IN ('pending','processing')",
        )
        .fetch_one(&pool)
        .await
        {
            metrics::gauge!("gather_extraction_backlog", "modality" => "image").set(imgs as f64);
        }
        if let Ok((open,)) =
            sqlx::query_as::<_, (i64,)>("SELECT count(*) FROM review_queue WHERE state = 'open'")
                .fetch_one(&pool)
                .await
        {
            metrics::gauge!("gather_review_queue_open").set(open as f64);
        }
        // Real-data extraction precision: of the units the user gave a verdict
        // on, the fraction whose LATEST verdict is keep. Counting each unit's
        // most recent confirm/reject (not every historical row) means a
        // reject-then-restore nets to a keep, not 50%. Undefined until there is
        // feedback, so the gauge is left untouched when the denominator is zero.
        if let Ok((confirms, rejects)) = sqlx::query_as::<_, (i64, i64)>(
            "WITH latest AS ( \
               SELECT DISTINCT ON (target_id) action \
               FROM unit_feedback \
               WHERE target_kind = 'unit' AND action IN ('confirm', 'reject') \
               ORDER BY target_id, created_at DESC \
             ) \
             SELECT count(*) FILTER (WHERE action = 'confirm'), \
                    count(*) FILTER (WHERE action = 'reject') FROM latest",
        )
        .fetch_one(&pool)
        .await
        {
            let acted = confirms + rejects;
            if acted > 0 {
                metrics::gauge!("gather_realdata_precision").set(confirms as f64 / acted as f64);
            }
        }
    }
}

pub async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install SIGINT handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("received SIGINT, shutting down"),
        _ = terminate => tracing::info!("received SIGTERM, shutting down"),
    }
}
