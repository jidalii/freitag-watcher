//! Local web dashboard: one static page plus a small JSON API.
//!
//! * `GET  /api/status`   — scanner state, counts, recent scans
//! * `GET  /api/products` — tracked bags; `?status=available,sold_out&gone_days=30&model=F14`
//! * `GET  /api/events`   — activity feed; `?limit=200`
//! * `POST /api/scan`     — `{"full": true}` to scan now (JSON only, so other
//!   websites can't trigger it from your browser)

use anyhow::Result;
use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, sync::Arc};
use tokio::sync::mpsc;

use crate::{
    config::Config,
    model::Status,
    store::{Db, ProductFilter},
    watch::{lock, Live, Trigger},
};

const INDEX_HTML: &str = include_str!("../../web/index.html");

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: Arc<Db>,
    pub live: Live,
    pub trigger: mpsc::Sender<Trigger>,
}

/// Bind now (so a busy port fails at start-up), then serve in the background.
pub async fn spawn(addr: SocketAddr, state: AppState) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| anyhow::anyhow!("Starting dashboard on {addr}: {e}"))?;
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router(state)).await {
            crate::log::log_error!("Dashboard stopped: {error}");
        }
    });
    Ok(())
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/api/status", get(status))
        .route("/api/products", get(products))
        .route("/api/events", get(events))
        .route("/api/scan", post(scan_now))
        .with_state(state)
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

#[derive(Serialize)]
struct Settings {
    models: Vec<String>,
    currency: &'static str,
    interval_secs: u64,
    outside_window_secs: Option<u64>,
    window: [u32; 2],
    all_hours: bool,
    weekends: bool,
    full_scan_enabled: bool,
    full_scan_every_secs: u64,
}

async fn status(State(state): State<AppState>) -> Response {
    let live = lock(&state.live).clone();
    let config = state.config.clone();
    let result = blocking(state.db.clone(), move |db| {
        Ok(serde_json::json!({
            "live": live,
            "stats": db.stats(&config.models, Utc::now())?,
            "scans": db.recent_scans(30)?,
            "settings": Settings {
                models: config.models.clone(),
                currency: config.currency.code(),
                interval_secs: config.scan.interval.as_secs(),
                outside_window_secs: config.scan.outside_window.map(|d| d.as_secs()),
                window: config.scan.window,
                all_hours: config.scan.all_hours,
                weekends: config.scan.weekends,
                full_scan_enabled: config.full_scan.enabled,
                full_scan_every_secs: config.full_scan.every.as_secs(),
            },
        }))
    })
    .await;
    json_or_500(result)
}

#[derive(Deserialize)]
struct ProductsQuery {
    /// Comma-separated statuses; all when absent.
    status: Option<String>,
    /// Include bags gone (sold out / delisted) within this many days. Default 30.
    gone_days: Option<i64>,
    /// Comma-separated models; the watched models when absent.
    model: Option<String>,
}

async fn products(State(state): State<AppState>, Query(query): Query<ProductsQuery>) -> Response {
    let statuses = match query
        .status
        .as_deref()
        .map(|s| {
            s.split(',')
                .filter(|s| !s.is_empty())
                .map(str::parse)
                .collect::<Result<Vec<Status>, _>>()
        })
        .transpose()
    {
        Ok(statuses) => statuses.unwrap_or_default(),
        Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
    };
    let models = query
        .model
        .map(|m| {
            m.split(',')
                .map(|m| m.trim().to_ascii_uppercase())
                .collect()
        })
        .unwrap_or_else(|| state.config.models.clone());
    let gone_days = query.gone_days.unwrap_or(30).clamp(0, 3650);
    let filter = ProductFilter {
        models: Some(models),
        statuses,
        gone_since: Some(Utc::now() - TimeDelta::days(gone_days)),
    };
    json_or_500(blocking(state.db.clone(), move |db| db.products(&filter)).await)
}

#[derive(Deserialize)]
struct EventsQuery {
    limit: Option<usize>,
}

async fn events(State(state): State<AppState>, Query(query): Query<EventsQuery>) -> Response {
    let limit = query.limit.unwrap_or(200).clamp(1, 2000);
    let models = state.config.models.clone();
    json_or_500(blocking(state.db.clone(), move |db| db.events(Some(&models), limit)).await)
}

#[derive(Deserialize)]
struct ScanRequest {
    #[serde(default)]
    full: bool,
}

async fn scan_now(State(state): State<AppState>, Json(request): Json<ScanRequest>) -> Response {
    let trigger = if request.full {
        Trigger::Full
    } else {
        Trigger::Quick
    };
    match state.trigger.try_send(trigger) {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"queued": true})),
        )
            .into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "A scan is already queued").into_response(),
    }
}

/// Run a database call off the async threads.
async fn blocking<T: Send + 'static>(
    db: Arc<Db>,
    work: impl FnOnce(&Db) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || work(&db)).await?
}

fn json_or_500<T: Serialize>(result: Result<T>) -> Response {
    match result {
        Ok(value) => ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Price, Product};
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    fn state() -> (AppState, mpsc::Receiver<Trigger>) {
        let db = Db::open_in_memory().unwrap();
        let bag = Product {
            sku: "F14_1".into(),
            model: "F14".into(),
            name: "DEXTER".into(),
            color: "blue".into(),
            category: None,
            price: Some(Price {
                minor: 37000,
                digits: 2,
                currency: "USD".parse().unwrap(),
            }),
            url: None,
            image: None,
        };
        db.record_sightings(&[bag], &["F14".to_owned()], Utc::now())
            .unwrap();
        let (trigger, rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(Config::default()),
            db: Arc::new(db),
            live: Live::default(),
            trigger,
        };
        (state, rx)
    }

    async fn call(state: &AppState, request: Request<Body>) -> (StatusCode, String) {
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn get(uri: &str) -> Request<Body> {
        Request::get(uri).body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn serves_page_and_api() {
        let (state, _rx) = state();
        let (code, body) = call(&state, get("/")).await;
        assert_eq!(code, StatusCode::OK);
        assert!(body.contains("<!DOCTYPE html>"));

        let (code, body) = call(&state, get("/api/status")).await;
        assert_eq!(code, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["stats"]["available"], 1);
        assert_eq!(json["settings"]["currency"], "USD");

        let (code, body) = call(&state, get("/api/products?status=available")).await;
        assert_eq!(code, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json[0]["sku"], "F14_1");
        assert_eq!(json[0]["status"], "available");
        assert_eq!(json[0]["baseline"], true);

        let (code, _) = call(&state, get("/api/products?status=bogus")).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(call(&state, get("/api/events")).await.0, StatusCode::OK);
        assert_eq!(call(&state, get("/nope")).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn scan_trigger_needs_json() {
        let (state, mut rx) = state();
        let form = Request::post("/api/scan")
            .header("content-type", "text/plain")
            .body(Body::from("{\"full\":true}"))
            .unwrap();
        assert_eq!(
            call(&state, form).await.0,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        let json = Request::post("/api/scan")
            .header("content-type", "application/json")
            .body(Body::from("{\"full\":true}"))
            .unwrap();
        assert_eq!(call(&state, json).await.0, StatusCode::ACCEPTED);
        assert_eq!(rx.recv().await, Some(Trigger::Full));
    }
}
