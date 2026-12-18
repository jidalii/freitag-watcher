//! SQLite storage: products with their status, an event log, and scan history.
//!
//! One file, safe against crashes mid-write, queryable from the dashboard
//! and from the `sqlite3` shell, and fast to update one row at a time.

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::Serialize;
use std::{
    collections::HashSet,
    fs,
    path::Path,
    sync::{Mutex, MutexGuard},
};

use crate::model::{Event, EventKind, Price, Product, Status, Tracked};

const SCHEMA: &str = include_str!("schema.sql");
const SCHEMA_VERSION: i32 = 1;

pub struct Db {
    conn: Mutex<Connection>,
}

/// What one round of sightings changed.
#[derive(Debug, Default)]
pub struct Sightings {
    pub new: Vec<Product>,
    pub restocked: Vec<Product>,
    /// Bags recorded as the baseline of a model's first scan.
    pub baseline: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanKind {
    Quick,
    Full,
}

impl ScanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Full => "full",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanRecord {
    pub kind: ScanKind,
    pub started_at: DateTime<Utc>,
    pub duration_ms: i64,
    pub ok: bool,
    pub requests: u32,
    pub seen: i64,
    pub new: i64,
    pub gone: i64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ProductFilter {
    /// Only these models; `None` for all.
    pub models: Option<Vec<String>>,
    /// Only these statuses; empty for all.
    pub statuses: Vec<Status>,
    /// Bags that are no longer available are included only if their status
    /// changed after this moment.
    pub gone_since: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Stats {
    pub available: i64,
    pub sold_out: i64,
    pub delisted: i64,
    pub new_24h: i64,
    pub gone_24h: i64,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).with_context(|| format!("Creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("Opening {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        // WAL lets the dashboard read while a scan writes.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            anyhow::bail!("Database was written by a newer version (schema {version})");
        }
        conn.execute_batch(SCHEMA)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Models whose first scan has been recorded.
    pub fn initialized_models(&self) -> Result<HashSet<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached("SELECT model FROM models")?;
        let models = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(models)
    }

    /// SKUs of `models` the database already has, whatever their status.
    pub fn known_skus(&self, models: &[String]) -> Result<HashSet<String>> {
        let conn = self.conn();
        let sql = format!(
            "SELECT sku FROM products WHERE model IN ({})",
            placeholders(models.len())
        );
        let mut stmt = conn.prepare(&sql)?;
        let skus = stmt
            .query_map(params_from_iter(models), |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(skus)
    }

    /// SKUs of `models` currently marked available.
    pub fn available_skus(&self, models: &[String]) -> Result<Vec<String>> {
        let conn = self.conn();
        let sql = format!(
            "SELECT sku FROM products WHERE status = 'available' AND model IN ({})",
            placeholders(models.len())
        );
        let mut stmt = conn.prepare(&sql)?;
        let skus = stmt
            .query_map(params_from_iter(models), |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(skus)
    }

    /// Record bags seen in stock. `scanned_models` are the models this scan
    /// covered completely: any of them not yet initialized become initialized,
    /// and their bags form the baseline instead of counting as new.
    pub fn record_sightings(
        &self,
        products: &[Product],
        scanned_models: &[String],
        now: DateTime<Utc>,
    ) -> Result<Sightings> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let now_text = ts(now);
        let initialized: HashSet<String> = {
            let mut stmt = tx.prepare_cached("SELECT model FROM models")?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let mut result = Sightings::default();
        {
            let mut lookup = tx.prepare_cached("SELECT status FROM products WHERE sku = ?1")?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO products (sku, model, name, color, category, price_minor, price_digits,
                    currency, url, image, status, baseline, first_seen, last_seen, status_changed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'available', ?11, ?12, ?12, ?12)",
            )?;
            let mut update = tx.prepare_cached(
                "UPDATE products SET name = ?2, color = ?3, category = ?4, price_minor = ?5,
                    price_digits = ?6, currency = ?7, url = ?8, image = ?9, last_seen = ?10,
                    status = 'available',
                    status_changed_at = CASE WHEN status = 'available' THEN status_changed_at ELSE ?10 END
                 WHERE sku = ?1",
            )?;
            let mut event =
                tx.prepare_cached("INSERT INTO events (sku, kind, at) VALUES (?1, ?2, ?3)")?;
            for p in products {
                let previous: Option<String> =
                    lookup.query_row([&p.sku], |row| row.get(0)).optional()?;
                let (minor, digits, currency) = price_columns(p.price);
                match previous {
                    None => {
                        let baseline = !initialized.contains(&p.model);
                        insert.execute(params![
                            p.sku, p.model, p.name, p.color, p.category, minor, digits, currency,
                            p.url, p.image, baseline, now_text
                        ])?;
                        if baseline {
                            result.baseline += 1;
                        } else {
                            event.execute(params![p.sku, EventKind::New.as_str(), now_text])?;
                            result.new.push(p.clone());
                        }
                    }
                    Some(status) => {
                        update.execute(params![
                            p.sku, p.name, p.color, p.category, minor, digits, currency, p.url,
                            p.image, now_text
                        ])?;
                        if status != Status::Available.as_str() {
                            event.execute(params![
                                p.sku,
                                EventKind::Restocked.as_str(),
                                now_text
                            ])?;
                            result.restocked.push(p.clone());
                        }
                    }
                }
            }
            let mut init = tx.prepare_cached(
                "INSERT OR IGNORE INTO models (model, initialized_at) VALUES (?1, ?2)",
            )?;
            for model in scanned_models {
                init.execute(params![model, now_text])?;
            }
        }
        tx.commit()?;
        Ok(result)
    }

    /// Mark bags as sold out or delisted, logging an event for each change.
    /// Returns the bags whose status changed.
    pub fn mark_gone(
        &self,
        changes: &[(String, Status)],
        now: DateTime<Utc>,
    ) -> Result<Vec<(Product, Status)>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let now_text = ts(now);
        let mut changed = Vec::new();
        {
            let mut update = tx.prepare_cached(
                "UPDATE products SET status = ?2, status_changed_at = ?3
                 WHERE sku = ?1 AND status <> ?2 RETURNING *",
            )?;
            let mut event =
                tx.prepare_cached("INSERT INTO events (sku, kind, at) VALUES (?1, ?2, ?3)")?;
            for (sku, status) in changes {
                let product = update
                    .query_row(params![sku, status.as_str(), now_text], product_from_row)
                    .optional()?;
                if let Some(product) = product {
                    event.execute(params![sku, EventKind::from(*status).as_str(), now_text])?;
                    changed.push((product, *status));
                }
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Note that the store confirmed these bags are still for sale.
    pub fn touch(&self, skus: &[String], now: DateTime<Utc>) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("UPDATE products SET last_seen = ?2 WHERE sku = ?1")?;
            let now_text = ts(now);
            for sku in skus {
                stmt.execute(params![sku, now_text])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn products(&self, filter: &ProductFilter) -> Result<Vec<Tracked>> {
        let mut sql = String::from("SELECT * FROM products WHERE 1 = 1");
        let mut args: Vec<String> = Vec::new();
        if let Some(models) = &filter.models {
            sql += &format!(" AND model IN ({})", placeholders(models.len()));
            args.extend(models.iter().cloned());
        }
        if !filter.statuses.is_empty() {
            sql += &format!(" AND status IN ({})", placeholders(filter.statuses.len()));
            args.extend(filter.statuses.iter().map(|s| s.as_str().to_owned()));
        }
        if let Some(since) = filter.gone_since {
            sql += " AND (status = 'available' OR status_changed_at >= ?)";
            args.push(ts(since));
        }
        sql += " ORDER BY first_seen DESC, sku";
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(&args), tracked_from_row)?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Latest events first, for `models` (all if `None`).
    pub fn events(&self, models: Option<&[String]>, limit: usize) -> Result<Vec<Event>> {
        let mut sql = String::from(
            "SELECT e.id AS event_id, e.kind AS event_kind, e.at AS event_at, p.*
             FROM events e JOIN products p ON p.sku = e.sku",
        );
        let mut args: Vec<String> = Vec::new();
        if let Some(models) = models {
            sql += &format!(" WHERE p.model IN ({})", placeholders(models.len()));
            args.extend(models.iter().cloned());
        }
        sql += &format!(" ORDER BY e.at DESC, e.id DESC LIMIT {limit}");
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(&args), |row| {
                Ok(Event {
                    id: row.get("event_id")?,
                    kind: parse_col(row, "event_kind")?,
                    at: time_col(row, "event_at")?,
                    product: product_from_row(row)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn record_scan(&self, scan: &ScanRecord) -> Result<()> {
        self.conn().execute(
            "INSERT INTO scans (kind, started_at, duration_ms, ok, requests, seen, new, gone, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                scan.kind.as_str(),
                ts(scan.started_at),
                scan.duration_ms,
                scan.ok,
                scan.requests,
                scan.seen,
                scan.new,
                scan.gone,
                scan.error
            ],
        )?;
        Ok(())
    }

    /// Start of the last successful scan of this kind.
    pub fn last_ok_scan(&self, kind: ScanKind) -> Result<Option<DateTime<Utc>>> {
        let conn = self.conn();
        let text: Option<String> = conn.query_row(
            "SELECT max(started_at) FROM scans WHERE kind = ?1 AND ok = 1",
            [kind.as_str()],
            |row| row.get(0),
        )?;
        text.map(|t| parse_ts(&t)).transpose()
    }

    pub fn recent_scans(&self, limit: usize) -> Result<Vec<ScanRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT kind, started_at, duration_ms, ok, requests, seen, new, gone, error
             FROM scans ORDER BY started_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit as i64], |row| {
                let kind: String = row.get(0)?;
                Ok(ScanRecord {
                    kind: if kind == "full" {
                        ScanKind::Full
                    } else {
                        ScanKind::Quick
                    },
                    started_at: time_col(row, "started_at")?,
                    duration_ms: row.get(2)?,
                    ok: row.get(3)?,
                    requests: row.get(4)?,
                    seen: row.get(5)?,
                    new: row.get(6)?,
                    gone: row.get(7)?,
                    error: row.get(8)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn stats(&self, models: &[String], now: DateTime<Utc>) -> Result<Stats> {
        let conn = self.conn();
        let day_ago = ts(now - chrono::TimeDelta::hours(24));
        let ph = placeholders(models.len());
        let sql = format!(
            "SELECT
                count(*) FILTER (WHERE status = 'available'),
                count(*) FILTER (WHERE status = 'sold_out'),
                count(*) FILTER (WHERE status = 'delisted'),
                count(*) FILTER (WHERE baseline = 0 AND first_seen >= ?1),
                count(*) FILTER (WHERE status <> 'available' AND status_changed_at >= ?1)
             FROM products WHERE model IN ({ph})"
        );
        let mut args = vec![day_ago];
        args.extend(models.iter().cloned());
        let stats = conn.query_row(&sql, params_from_iter(&args), |row| {
            Ok(Stats {
                available: row.get(0)?,
                sold_out: row.get(1)?,
                delisted: row.get(2)?,
                new_24h: row.get(3)?,
                gone_24h: row.get(4)?,
            })
        })?;
        Ok(stats)
    }
}

/// Fixed-width UTC timestamps, so text order is time order.
pub fn ts(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_ts(text: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(text)
        .with_context(|| format!("bad timestamp {text:?}"))?
        .with_timezone(&Utc))
}

fn placeholders(n: usize) -> String {
    // `IN ()` is a syntax error; `IN (NULL)` matches nothing.
    if n == 0 {
        return "NULL".to_owned();
    }
    vec!["?"; n].join(", ")
}

fn price_columns(price: Option<Price>) -> (Option<i64>, Option<u8>, Option<String>) {
    match price {
        Some(p) => (
            Some(p.minor),
            Some(p.digits),
            Some(p.currency.as_str().to_owned()),
        ),
        None => (None, None, None),
    }
}

fn conversion_error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
}

fn time_col(row: &Row, name: &str) -> rusqlite::Result<DateTime<Utc>> {
    let text: String = row.get(name)?;
    parse_ts(&text).map_err(|e| conversion_error(e.to_string()))
}

fn parse_col<T: std::str::FromStr<Err = String>>(row: &Row, name: &str) -> rusqlite::Result<T> {
    let text: String = row.get(name)?;
    text.parse().map_err(conversion_error)
}

fn product_from_row(row: &Row) -> rusqlite::Result<Product> {
    let minor: Option<i64> = row.get("price_minor")?;
    let digits: Option<u8> = row.get("price_digits")?;
    let currency: Option<String> = row.get("currency")?;
    let price = match (minor, digits, currency.and_then(|c| c.parse().ok())) {
        (Some(minor), Some(digits), Some(currency)) => Some(Price {
            minor,
            digits,
            currency,
        }),
        _ => None,
    };
    Ok(Product {
        sku: row.get("sku")?,
        model: row.get("model")?,
        name: row.get("name")?,
        color: row.get("color")?,
        category: row.get("category")?,
        price,
        url: row.get("url")?,
        image: row.get("image")?,
    })
}

fn tracked_from_row(row: &Row) -> rusqlite::Result<Tracked> {
    Ok(Tracked {
        product: product_from_row(row)?,
        status: parse_col(row, "status")?,
        baseline: row.get("baseline")?,
        first_seen: time_col(row, "first_seen")?,
        last_seen: time_col(row, "last_seen")?,
        status_changed_at: time_col(row, "status_changed_at")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn bag(sku: &str) -> Product {
        Product {
            sku: sku.to_owned(),
            model: sku.split('_').next().unwrap().to_owned(),
            name: "DEXTER".to_owned(),
            color: "blue".to_owned(),
            category: Some("Messenger".to_owned()),
            price: Some(Price {
                minor: 37000,
                digits: 2,
                currency: "USD".parse().unwrap(),
            }),
            url: Some("https://freitag.ch/en_US/products/f14-dexter?v=1".to_owned()),
            image: None,
        }
    }

    fn models(list: &[&str]) -> Vec<String> {
        list.iter().map(|m| m.to_string()).collect()
    }

    #[test]
    fn first_scan_is_a_baseline_then_new_bags_are_reported_once() {
        let db = Db::open_in_memory().unwrap();
        let t0 = Utc::now();
        let first = db
            .record_sightings(&[bag("F14_1")], &models(&["F14"]), t0)
            .unwrap();
        assert_eq!(first.baseline, 1);
        assert!(first.new.is_empty());

        let t1 = t0 + TimeDelta::minutes(15);
        let second = db
            .record_sightings(&[bag("F14_1"), bag("F14_2")], &models(&["F14"]), t1)
            .unwrap();
        assert_eq!(second.new.len(), 1);
        assert_eq!(second.new[0].sku, "F14_2");

        let third = db
            .record_sightings(&[bag("F14_2")], &models(&["F14"]), t1)
            .unwrap();
        assert!(third.new.is_empty() && third.restocked.is_empty());

        let stats = db.stats(&models(&["F14"]), t1).unwrap();
        assert_eq!((stats.available, stats.new_24h), (2, 1));
        let events = db.events(None, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::New);
    }

    #[test]
    fn a_model_without_a_first_scan_does_not_report_new() {
        let db = Db::open_in_memory().unwrap();
        // A quick scan that did not cover F155 completely passes no scanned models.
        let result = db
            .record_sightings(&[bag("F155_1")], &[], Utc::now())
            .unwrap();
        assert_eq!(result.baseline, 1);
        assert!(db.initialized_models().unwrap().is_empty());
    }

    #[test]
    fn sold_out_delisted_and_restocked() {
        let db = Db::open_in_memory().unwrap();
        let t0 = Utc::now();
        let f14 = models(&["F14"]);
        db.record_sightings(&[bag("F14_1"), bag("F14_2")], &f14, t0)
            .unwrap();
        assert_eq!(db.available_skus(&f14).unwrap().len(), 2);

        let t1 = t0 + TimeDelta::hours(24);
        let changed = db
            .mark_gone(
                &[
                    ("F14_1".into(), Status::SoldOut),
                    ("F14_2".into(), Status::Delisted),
                ],
                t1,
            )
            .unwrap();
        assert_eq!(changed.len(), 2);
        // Marking again changes nothing and logs nothing.
        assert!(db
            .mark_gone(&[("F14_1".into(), Status::SoldOut)], t1)
            .unwrap()
            .is_empty());
        assert!(db.available_skus(&f14).unwrap().is_empty());

        let stats = db.stats(&f14, t1).unwrap();
        assert_eq!((stats.sold_out, stats.delisted, stats.gone_24h), (1, 1, 2));

        let t2 = t1 + TimeDelta::hours(1);
        let back = db.record_sightings(&[bag("F14_1")], &f14, t2).unwrap();
        assert_eq!(back.restocked.len(), 1);

        let kinds: Vec<_> = db
            .events(Some(&f14), 10)
            .unwrap()
            .iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                EventKind::Restocked,
                EventKind::Delisted,
                EventKind::SoldOut
            ]
        );

        let gone_recently = db
            .products(&ProductFilter {
                models: Some(f14.clone()),
                statuses: vec![],
                gone_since: Some(t2),
            })
            .unwrap();
        assert_eq!(gone_recently.len(), 1, "only the available bag");
        let all = db.products(&ProductFilter::default()).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|t| t.baseline));
    }

    #[test]
    fn scans_are_recorded_and_the_last_full_scan_is_found() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.last_ok_scan(ScanKind::Full).unwrap(), None);
        let t0 = Utc::now();
        for (kind, ok, at) in [
            (ScanKind::Full, true, t0),
            (ScanKind::Full, false, t0 + TimeDelta::hours(1)),
            (ScanKind::Quick, true, t0 + TimeDelta::hours(2)),
        ] {
            db.record_scan(&ScanRecord {
                kind,
                started_at: at,
                duration_ms: 400,
                ok,
                requests: 1,
                seen: 3,
                new: 0,
                gone: 0,
                error: None,
            })
            .unwrap();
        }
        let last = db.last_ok_scan(ScanKind::Full).unwrap().unwrap();
        assert_eq!(ts(last), ts(t0));
        assert_eq!(db.recent_scans(10).unwrap().len(), 3);
    }

    #[test]
    fn reopening_a_file_keeps_data() {
        let dir = std::env::temp_dir().join(format!("freitag-db-{}", std::process::id()));
        let path = dir.join("nested/freitag.db");
        {
            let db = Db::open(&path).unwrap();
            db.record_sightings(&[bag("F14_1")], &models(&["F14"]), Utc::now())
                .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.known_skus(&models(&["F14"])).unwrap().len(), 1);
        assert!(db.initialized_models().unwrap().contains("F14"));
        fs::remove_dir_all(dir).unwrap();
    }
}
