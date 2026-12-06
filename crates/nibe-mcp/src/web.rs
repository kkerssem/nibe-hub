//! Web dashboard: one static page at `/` and read-only JSON endpoints under `/api`.
//!
//! The page itself holds no data and is served without a token; every `/api` call needs the
//! bearer token (MCP_TOKEN or MCP_DASHBOARD_TOKEN), which the page asks for once and keeps in the
//! browser's local storage.

use crate::tools::{current_json, status_json};
use anyhow::Result;
use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use chrono_tz::Tz;
use nibe_core::analysis;
use nibe_core::dashboard;
use nibe_core::db::Reader;
use nibe_core::series::Agg;
use nibe_core::timeutil::{now_ms, parse_bucket, parse_time};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};

const INDEX_HTML: &str = include_str!("../web/index.html");

#[derive(Clone)]
pub struct Web {
    db_path: Arc<PathBuf>,
    tz: Tz,
}

impl Web {
    pub fn new(db_path: PathBuf, tz: Tz) -> Self {
        Self { db_path: Arc::new(db_path), tz }
    }

    /// Runs a blocking query; errors become `400 {"error": ...}`.
    async fn run<F>(&self, f: F) -> Response
    where
        F: FnOnce(&Reader, Tz, i64) -> Result<Value> + Send + 'static,
    {
        let path = self.db_path.clone();
        let tz = self.tz;
        let res = tokio::task::spawn_blocking(move || {
            let reader = Reader::open(&path)?;
            f(&reader, tz, now_ms())
        })
        .await;
        match res {
            Ok(Ok(v)) => ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response(),
            Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{e:#}")}))).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("task aborted: {e}")}))).into_response(),
        }
    }
}

/// The routes under `/api` (the caller adds the token check) and the page.
pub fn api_router(web: Web) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/current", get(current))
        .route("/api/series", get(series))
        .route("/api/cop", get(cop))
        .route("/api/energy", get(energy))
        .route("/api/events", get(events))
        .with_state(web)
}

pub fn page_router() -> Router {
    Router::new().route("/", get(index))
}

async fn index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            // everything is inline; the page only talks to its own /api
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
            ),
        ],
        INDEX_HTML,
    )
        .into_response()
}

fn ids(s: &str) -> Result<Vec<i64>> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<i64>().map_err(|_| anyhow::anyhow!("bad point id {p:?}")))
        .collect()
}

async fn status(State(w): State<Web>) -> Response {
    w.run(status_json).await
}

#[derive(Deserialize)]
struct CurrentQ {
    ids: String,
}

async fn current(State(w): State<Web>, Query(q): Query<CurrentQ>) -> Response {
    w.run(move |r, tz, _| {
        let ids = ids(&q.ids)?;
        anyhow::ensure!(!ids.is_empty() && ids.len() <= 80, "give 1 to 80 point ids");
        // unknown ids are skipped, so one missing point doesn't blank the whole page
        let mut infos = Vec::new();
        for id in ids {
            if let Some(p) = r.point(id)? {
                infos.push(p);
            }
        }
        current_json(r, tz, &infos)
    })
    .await
}

#[derive(Deserialize)]
struct RangeQ {
    from: String,
    to: Option<String>,
    bucket: Option<String>,
}

fn range(q: &RangeQ, now: i64, tz: Tz) -> Result<(i64, i64)> {
    let from = parse_time(&q.from, now, tz)?;
    let to = parse_time(q.to.as_deref().unwrap_or("now"), now, tz)?.min(now);
    anyhow::ensure!(to > from, "`to` must be after `from`");
    Ok((from, to))
}

#[derive(Deserialize)]
struct SeriesQ {
    ids: String,
    from: String,
    to: Option<String>,
    bucket: Option<String>,
    aggs: Option<String>,
}

async fn series(State(w): State<Web>, Query(q): Query<SeriesQ>) -> Response {
    w.run(move |r, tz, now| {
        let rq = RangeQ { from: q.from, to: q.to, bucket: None };
        let (from, to) = range(&rq, now, tz)?;
        let bucket = parse_bucket(q.bucket.as_deref().unwrap_or("1h"))?;
        let aggs = q
            .aggs
            .as_deref()
            .unwrap_or("avg")
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(Agg::parse)
            .collect::<Result<Vec<_>>>()?;
        analysis::series_table(r, tz, &ids(&q.ids)?, from, to, bucket, &aggs)
    })
    .await
}

async fn cop(State(w): State<Web>, Query(q): Query<RangeQ>) -> Response {
    w.run(move |r, tz, now| {
        let (from, to) = range(&q, now, tz)?;
        analysis::cop_table(r, tz, from, to, parse_bucket(q.bucket.as_deref().unwrap_or("1d"))?)
    })
    .await
}

async fn energy(State(w): State<Web>, Query(q): Query<RangeQ>) -> Response {
    w.run(move |r, tz, now| {
        let (from, to) = range(&q, now, tz)?;
        dashboard::energy_table(r, tz, from, to, parse_bucket(q.bucket.as_deref().unwrap_or("1d"))?)
    })
    .await
}

async fn events(State(w): State<Web>, Query(q): Query<RangeQ>) -> Response {
    w.run(move |r, tz, now| {
        let (from, to) = range(&q, now, tz)?;
        anyhow::ensure!(to - from <= 400 * 86_400_000, "choose a range of at most 400 days");
        dashboard::events(r, tz, from, to)
    })
    .await
}
