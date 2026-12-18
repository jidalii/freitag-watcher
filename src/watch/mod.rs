//! The long-running watcher: quick scans on a schedule, a full scan every
//! day (by default), back-off when the store pushes back, and live status
//! for the dashboard.

pub mod notify;
pub mod scan;
pub mod schedule;

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

use crate::{
    config::Config,
    log::{log_error, log_info},
    scrape::{Blocked, Scraper},
    store::{Db, ScanKind, ScanRecord},
};
use scan::Outcome;
use schedule::Schedule;

/// How long to wait before re-checking the window while outside it.
const WINDOW_POLL: Duration = Duration::from_secs(60);
/// Retry a failed full scan after this long (or sooner if `every` is shorter).
const FULL_RETRY: Duration = Duration::from_secs(30 * 60);
const BACKOFF_START: Duration = Duration::from_secs(15 * 60);
const BACKOFF_MAX: Duration = Duration::from_secs(4 * 3600);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Starting,
    QuickScan,
    FullScan,
    /// Between scans.
    Idle,
    /// Outside the scan window.
    Waiting,
    /// The store answered 403/429.
    Backoff,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LiveStatus {
    pub phase: Phase,
    pub started_at: Option<DateTime<Utc>>,
    pub next_quick: Option<DateTime<Utc>>,
    pub next_full: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

/// Shared between the scan loop and the web server.
pub type Live = Arc<Mutex<LiveStatus>>;

pub fn lock(live: &Live) -> std::sync::MutexGuard<'_, LiveStatus> {
    live.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A request from the dashboard to scan right away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Quick,
    Full,
}

pub struct Watcher {
    pub config: Arc<Config>,
    pub db: Arc<Db>,
    pub scraper: Scraper,
    pub live: Live,
}

impl Watcher {
    /// Run one scan, store and log the result, and notify about changes.
    pub async fn scan(&self, kind: ScanKind) -> Outcome {
        lock(&self.live).phase = match kind {
            ScanKind::Quick => Phase::QuickScan,
            ScanKind::Full => Phase::FullScan,
        };
        let outcome = scan::run(kind, &self.scraper, &self.db, &self.config.models).await;
        let (seen, new, gone, error) = match &outcome.result {
            Ok(r) => (
                r.seen as i64,
                (r.new.len() + r.restocked.len()) as i64,
                r.gone.len() as i64,
                None,
            ),
            Err(e) => (0, 0, 0, Some(format!("{e:#}"))),
        };
        let record = ScanRecord {
            kind,
            started_at: outcome.started_at,
            duration_ms: outcome.elapsed.as_millis() as i64,
            ok: error.is_none(),
            requests: outcome.requests,
            seen,
            new,
            gone,
            error: error.clone(),
        };
        if let Err(e) = self.db.record_scan(&record) {
            log_error!("Could not record the scan: {e:#}");
        }
        lock(&self.live).last_error = error;
        self.report(&outcome).await;
        outcome
    }

    async fn report(&self, outcome: &Outcome) {
        let kind = outcome.kind.as_str();
        let timing = format!(
            "{} req, {} ms",
            outcome.requests,
            outcome.elapsed.as_millis()
        );
        let report = match &outcome.result {
            Ok(report) => report,
            Err(error) => {
                log_error!("{kind} scan failed ({timing}): {error:#}");
                return;
            }
        };
        let changed =
            !report.new.is_empty() || !report.restocked.is_empty() || !report.gone.is_empty();
        // At high frequency, quiet quick scans would flood the log.
        let chatty = outcome.kind == ScanKind::Full
            || self.config.scan.interval >= Duration::from_secs(60)
            || report.baseline > 0;
        if changed || chatty {
            let mut line = format!(
                "{kind} scan: {} in stock, {} new",
                report.seen,
                report.new.len()
            );
            if !report.restocked.is_empty() {
                line += &format!(", {} restocked", report.restocked.len());
            }
            if outcome.kind == ScanKind::Full {
                line += &format!(", {} gone", report.gone.len());
            }
            if report.baseline > 0 {
                line += &format!(" ({} recorded as first-scan baseline)", report.baseline);
            }
            log_info!("{line} ({timing})");
        }
        for product in &report.new {
            log_info!("NEW");
            product.report();
        }
        for product in &report.restocked {
            log_info!("BACK IN STOCK");
            product.report();
        }
        for (product, status) in &report.gone {
            log_info!(
                "{}: {} | {} | {}",
                status.as_str().replace('_', " ").to_uppercase(),
                product.title(),
                product.color,
                product.sku
            );
        }

        let notify = &self.config.notify;
        if !notify.desktop {
            return;
        }
        let fresh: Vec<_> = report.new.iter().chain(&report.restocked).collect();
        if !fresh.is_empty() {
            let message = notify::summary(fresh.iter().map(|p| (p.title(), p.color.as_str())));
            notify::desktop(&format!("FREITAG: {} new", fresh.len()), &message).await;
        }
        if notify.sold_out && !report.gone.is_empty() {
            let message = notify::summary(
                report
                    .gone
                    .iter()
                    .map(|(p, _)| (p.title(), p.color.as_str())),
            );
            notify::desktop(&format!("FREITAG: {} gone", report.gone.len()), &message).await;
        }
    }

    /// Scan forever, until Ctrl-C.
    pub async fn run(self, mut triggers: mpsc::Receiver<Trigger>) -> Result<()> {
        let config = self.config.clone();
        let schedule = Schedule::from(&config.scan);
        let every = config.full_scan.every;
        let mut next_full = if config.full_scan.enabled {
            Some(match self.db.last_ok_scan(ScanKind::Full)? {
                Some(last) => last + delta(every),
                None => Utc::now(),
            })
        } else {
            None
        };
        let mut next_quick = Utc::now();
        let mut forced_quick = false;
        let mut backoff = BACKOFF_START;
        let mut waiting = false;

        loop {
            let now = Utc::now();
            let full_due = next_full.is_some_and(|at| at <= now);
            if full_due || next_quick <= now {
                let kind = if full_due {
                    ScanKind::Full
                } else {
                    ScanKind::Quick
                };
                if kind == ScanKind::Quick && !forced_quick && schedule.cadence(now).is_none() {
                    if !waiting {
                        log_info!("Outside the scan window; waiting.");
                        waiting = true;
                    }
                    lock(&self.live).phase = Phase::Waiting;
                    next_quick = now + delta(WINDOW_POLL);
                } else {
                    waiting = false;
                    forced_quick = false;
                    let outcome = self.scan(kind).await;
                    let now = Utc::now();
                    let cadence = schedule.cadence(now).unwrap_or(WINDOW_POLL);
                    match &outcome.result {
                        Ok(_) => {
                            backoff = BACKOFF_START;
                            if kind == ScanKind::Full {
                                // A dashboard-triggered full scan doesn't turn on the daily one.
                                next_full = config.full_scan.enabled.then(|| now + delta(every));
                            }
                            next_quick = now + delta(cadence);
                            lock(&self.live).phase = Phase::Idle;
                        }
                        Err(error) => {
                            if let Some(blocked) = error.downcast_ref::<Blocked>() {
                                let wait = blocked.retry_after.unwrap_or(backoff).max(backoff);
                                log_error!(
                                    "Backing off for {}; the store is refusing requests.",
                                    humantime::format_duration(wait)
                                );
                                backoff = (backoff * 2).min(BACKOFF_MAX);
                                let resume = now + delta(wait);
                                next_quick = resume;
                                next_full = next_full.map(|at| at.max(resume));
                                lock(&self.live).phase = Phase::Backoff;
                            } else {
                                if kind == ScanKind::Full {
                                    next_full = config
                                        .full_scan
                                        .enabled
                                        .then(|| now + delta(FULL_RETRY.min(every)));
                                }
                                next_quick = now + delta(cadence);
                                lock(&self.live).phase = Phase::Idle;
                            }
                        }
                    }
                }
            }

            {
                let mut live = lock(&self.live);
                live.next_quick = (live.phase != Phase::Waiting).then_some(next_quick);
                live.next_full = next_full;
            }
            let wake = next_full.map_or(next_quick, |full| full.min(next_quick));
            let pause = (wake - Utc::now()).to_std().unwrap_or_default();
            tokio::select! {
                _ = tokio::time::sleep(pause) => {}
                Some(trigger) = triggers.recv() => match trigger {
                    Trigger::Quick => { next_quick = Utc::now(); forced_quick = true; }
                    Trigger::Full => next_full = Some(Utc::now()),
                },
                _ = tokio::signal::ctrl_c() => {
                    log_info!("Stopping.");
                    return Ok(());
                }
            }
        }
    }
}

fn delta(duration: Duration) -> TimeDelta {
    TimeDelta::from_std(duration).unwrap_or(TimeDelta::MAX)
}
