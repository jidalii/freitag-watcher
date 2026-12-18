//! The two kinds of scan.
//!
//! * **Quick** — newest bags first, stopping at the first page with nothing
//!   unseen. Usually one request of a few KB. Finds new arrivals.
//! * **Full** — every in-stock bag of every watched model, pages fetched in
//!   parallel. Bags the database thinks are available but that are missing
//!   from the list are checked with the store, which tells sold out
//!   (still known, not buyable) from delisted (unknown to the store).

use anyhow::Result;
use chrono::{DateTime, Utc};
use std::{collections::HashSet, time::Instant};

use crate::{
    model::{Product, Status},
    scrape::Scraper,
    store::{Db, ScanKind},
};

#[derive(Debug, Default)]
pub struct Report {
    /// In-stock bags the scan looked at.
    pub seen: usize,
    pub baseline: usize,
    pub new: Vec<Product>,
    pub restocked: Vec<Product>,
    pub gone: Vec<(Product, Status)>,
    /// Bags missing from the list that the store says are still for sale.
    pub hidden: usize,
}

pub struct Outcome {
    pub kind: ScanKind,
    pub started_at: DateTime<Utc>,
    pub elapsed: std::time::Duration,
    pub requests: u32,
    pub result: Result<Report>,
}

pub async fn run(kind: ScanKind, scraper: &Scraper, db: &Db, models: &[String]) -> Outcome {
    let started_at = Utc::now();
    let clock = Instant::now();
    scraper.take_request_count();
    let result = match kind {
        ScanKind::Quick => quick(scraper, db, models).await,
        ScanKind::Full => full(scraper, db, models).await,
    };
    Outcome {
        kind,
        started_at,
        elapsed: clock.elapsed(),
        requests: scraper.take_request_count(),
        result,
    }
}

async fn quick(scraper: &Scraper, db: &Db, models: &[String]) -> Result<Report> {
    let initialized = db.initialized_models()?;
    let (ready, fresh): (Vec<String>, Vec<String>) = models
        .iter()
        .cloned()
        .partition(|m| initialized.contains(m));
    let mut report = Report::default();
    // A model seen for the first time needs its whole stock as a baseline,
    // or bags beyond the first page would later look new.
    if !fresh.is_empty() {
        let products = scraper.all_in_stock(&fresh).await?;
        report.absorb(
            db.record_sightings(&products, &fresh, Utc::now())?,
            products.len(),
        );
    }
    if !ready.is_empty() {
        let known = db.known_skus(&ready)?;
        let products = scraper.newest(&ready, &known).await?;
        report.absorb(
            db.record_sightings(&products, &[], Utc::now())?,
            products.len(),
        );
    }
    Ok(report)
}

async fn full(scraper: &Scraper, db: &Db, models: &[String]) -> Result<Report> {
    let products = scraper.all_in_stock(models).await?;
    let now = Utc::now();
    let mut report = Report::default();
    report.absorb(db.record_sightings(&products, models, now)?, products.len());

    let listed: HashSet<&str> = products.iter().map(|p| p.sku.as_str()).collect();
    let missing: Vec<String> = db
        .available_skus(models)?
        .into_iter()
        .filter(|sku| !listed.contains(sku.as_str()))
        .collect();
    if missing.is_empty() {
        return Ok(report);
    }
    let answers = scraper.availability(&missing).await?;
    let mut still_for_sale = Vec::new();
    let mut changes = Vec::new();
    for sku in missing {
        match answers.get(&sku) {
            // Buyable but not listed, e.g. held for early access: leave it.
            Some(true) => still_for_sale.push(sku),
            Some(false) => changes.push((sku, Status::SoldOut)),
            None => changes.push((sku, Status::Delisted)),
        }
    }
    report.hidden = still_for_sale.len();
    db.touch(&still_for_sale, now)?;
    report.gone = db.mark_gone(&changes, now)?;
    Ok(report)
}

impl Report {
    fn absorb(&mut self, sightings: crate::store::Sightings, seen: usize) {
        self.seen += seen;
        self.baseline += sightings.baseline;
        self.new.extend(sightings.new);
        self.restocked.extend(sightings.restocked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absorb_adds_up() {
        let mut report = Report::default();
        report.absorb(
            crate::store::Sightings {
                new: vec![],
                restocked: vec![],
                baseline: 3,
            },
            5,
        );
        report.absorb(crate::store::Sightings::default(), 2);
        assert_eq!((report.seen, report.baseline), (7, 3));
    }
}
