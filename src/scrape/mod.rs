//! Fast, polite client for the store's public product API.
//!
//! Speed comes from asking the right endpoint: a compressed JSON query
//! returns every in-stock bag of several models in one request (~50 KB
//! gzipped for six models), instead of a 600 KB HTML page per model that
//! only embeds the first 24 bags. Connections stay open between scans.

pub mod api;

use anyhow::{Context, Result};
use futures::{stream, StreamExt, TryStreamExt};
use reqwest::{header, Client, StatusCode};
use serde::de::DeserializeOwned;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use crate::{
    config::{Config, Currency, MAX_PAGE_SIZE},
    model::Product,
};
use api::{Availability, ModelInfo, QueryResponse};

const API: &str = "https://frtg-freitag.frontastic.live/frontastic/action/product";
const USER_AGENT: &str = concat!(
    "FreitagWatcher/",
    env!("CARGO_PKG_VERSION"),
    " (personal availability monitor)"
);
/// SKUs per availability request.
const AVAILABILITY_CHUNK: usize = 100;
/// Most pages a quick scan follows before giving the rest to the full scan.
const QUICK_MAX_PAGES: u32 = 10;

/// The store refused us (HTTP 403 or 429). Never retried within a scan.
#[derive(Debug)]
pub struct Blocked {
    pub status: StatusCode,
    pub retry_after: Option<Duration>,
}

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "store answered HTTP {}", self.status)
    }
}

impl std::error::Error for Blocked {}

pub struct Scraper {
    http: Client,
    currency: Currency,
    concurrency: usize,
    page_size: u32,
    requests: AtomicU32,
}

impl Scraper {
    pub fn new(config: &Config) -> Result<Self> {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        // Picks the regional price list; the stock itself is shared.
        headers.insert(
            "coFE-Custom-Configuration",
            header::HeaderValue::from_static(config.currency.country()),
        );
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .gzip(true)
            .brotli(true)
            .timeout(config.scan.timeout)
            .connect_timeout(Duration::from_secs(10))
            // Keep the TLS connection warm between frequent scans.
            .pool_idle_timeout(Duration::from_secs(300))
            .tcp_keepalive(Duration::from_secs(60))
            .tcp_nodelay(true)
            .build()?;
        Ok(Self {
            http,
            currency: config.currency,
            concurrency: config.scan.concurrency,
            page_size: config.scan.page_size,
            requests: AtomicU32::new(0),
        })
    }

    /// Requests sent since the last call; resets the counter.
    pub fn take_request_count(&self) -> u32 {
        self.requests.swap(0, Ordering::Relaxed)
    }

    /// One page (1-based) of in-stock bags of `models`, most recently changed first.
    pub async fn query_page(
        &self,
        models: &[String],
        page: u32,
        limit: u32,
    ) -> Result<(Vec<Product>, u64)> {
        let url = format!(
            "{API}/query?limit={limit}&page={page}&product={}&isOnStock=true",
            models.join(",")
        );
        let response: QueryResponse = self.get_json(&url).await?;
        let products = response.in_stock(self.currency.locale());
        // `total` counts every in-stock bag; a page with no items means we're past the end.
        let total = response.total.unwrap_or(products.len() as u64);
        Ok((products, total))
    }

    /// Every in-stock bag of `models`: the first page tells how many there
    /// are, then the remaining pages are fetched in parallel.
    pub async fn all_in_stock(&self, models: &[String]) -> Result<Vec<Product>> {
        let limit = MAX_PAGE_SIZE;
        let (mut products, total) = self.query_page(models, 1, limit).await?;
        let pages = total.div_ceil(u64::from(limit)).max(1) as u32;
        if pages > 1 {
            let rest: Vec<Vec<Product>> =
                stream::iter(2..=pages)
                    .map(|page| async move {
                        self.query_page(models, page, limit).await.map(|(p, _)| p)
                    })
                    .buffered(self.concurrency)
                    .try_collect()
                    .await?;
            products.extend(rest.into_iter().flatten());
        }
        Ok(dedupe(products))
    }

    /// Newest in-stock bags of `models`. Stops at the first page in which
    /// every bag is already `known`, so a quiet scan costs one small request.
    pub async fn newest(&self, models: &[String], known: &HashSet<String>) -> Result<Vec<Product>> {
        let page_size = self.page_size;
        let mut products = Vec::new();
        for page in 1..=QUICK_MAX_PAGES {
            let (batch, total) = self.query_page(models, page, page_size).await?;
            let all_known = batch.iter().all(|p| known.contains(&p.sku));
            let done = batch.is_empty() || u64::from(page * page_size) >= total;
            products.extend(batch);
            if all_known || done {
                break;
            }
        }
        Ok(dedupe(products))
    }

    /// Ask the store whether each SKU can still be bought. SKUs the store no
    /// longer knows are absent from the answer.
    pub async fn availability(&self, skus: &[String]) -> Result<HashMap<String, bool>> {
        let answers: Vec<Vec<Availability>> = stream::iter(skus.chunks(AVAILABILITY_CHUNK))
            .map(|chunk| async move {
                self.send_json(
                    self.http
                        .post(format!("{API}/checkAvailability"))
                        .json(&serde_json::json!({ "skus": chunk })),
                )
                .await
            })
            .buffer_unordered(self.concurrency)
            .try_collect()
            .await?;
        Ok(answers
            .into_iter()
            .flatten()
            .map(|a| (a.sku, a.available))
            .collect())
    }

    /// Every model the store currently has something in stock for.
    pub async fn models(&self) -> Result<Vec<ModelInfo>> {
        self.get_json(&format!("{API}/getProductModels")).await
    }

    async fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        self.send_json(self.http.get(url)).await
    }

    /// Send a request, retrying once on a network error or 5xx.
    async fn send_json<T: DeserializeOwned>(&self, request: reqwest::RequestBuilder) -> Result<T> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let request = request.try_clone().context("request cannot be retried")?;
            self.requests.fetch_add(1, Ordering::Relaxed);
            let result = request.send().await;
            let retryable = match &result {
                Ok(response) => response.status().is_server_error(),
                Err(error) => error.is_timeout() || error.is_connect() || error.is_request(),
            };
            if retryable && attempt < 2 {
                tokio::time::sleep(Duration::from_millis(500 + fastrand::u64(0..500))).await;
                continue;
            }
            let response = result.context("request failed")?;
            let status = response.status();
            if matches!(
                status,
                StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
            ) {
                let retry_after = response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse().ok())
                    .map(Duration::from_secs);
                return Err(Blocked {
                    status,
                    retry_after,
                }
                .into());
            }
            let url = response.url().path().to_owned();
            let bytes = response
                .error_for_status()
                .with_context(|| format!("{url}: HTTP error"))?
                .bytes()
                .await
                .context("reading response")?;
            return serde_json::from_slice(&bytes).with_context(|| {
                format!("{url}: unexpected response; the store API may have changed")
            });
        }
    }
}

/// Pages can overlap when the list changes mid-scan; keep each SKU once.
fn dedupe(products: Vec<Product>) -> Vec<Product> {
    let mut seen = HashSet::new();
    products
        .into_iter()
        .filter(|p| seen.insert(p.sku.clone()))
        .collect()
}
