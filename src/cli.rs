//! Command line: subcommands, plus a few flags that override the config file.

use anyhow::{bail, Context, Result};
use chrono::{TimeDelta, Utc};
use clap::{Args, Parser, Subcommand};
use std::{fs, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::mpsc;

use crate::{
    config::{Config, Currency, DEFAULT_FILE, EXAMPLE},
    log::log_info,
    model::Status,
    scrape::Scraper,
    store::{Db, ProductFilter, ScanKind},
    watch::{Live, Watcher},
    web,
};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Watch FREITAG's store for newly delivered one-off bags"
)]
pub struct Cli {
    /// Config file. Default: ./freitag.toml if it exists, else built-in defaults.
    #[arg(long, short, global = true, env = "FREITAG_CONFIG")]
    pub config: Option<PathBuf>,

    #[command(flatten)]
    pub overrides: Overrides,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// One-off overrides of settings in the config file.
#[derive(Args, Debug, Default)]
pub struct Overrides {
    /// Models to watch, comma-separated (e.g. F14,F155).
    #[arg(long, global = true, value_delimiter = ',')]
    pub models: Option<Vec<String>>,
    /// Price currency / regional store.
    #[arg(long, global = true, value_enum, ignore_case = true)]
    pub currency: Option<Currency>,
    /// SQLite database file.
    #[arg(long, global = true)]
    pub database: Option<PathBuf>,
    /// Quick-scan interval, e.g. 30s, 5m, 1h.
    #[arg(long, global = true, value_parser = humantime::parse_duration)]
    pub interval: Option<Duration>,
    /// Scan around the clock.
    #[arg(long, global = true)]
    pub all_hours: bool,
    /// Also scan on weekends.
    #[arg(long, global = true)]
    pub weekends: bool,
    /// Serve the dashboard on this address (default 127.0.0.1:8787).
    #[arg(long, global = true, value_name = "ADDR", num_args = 0..=1,
          default_missing_value = "127.0.0.1:8787", conflicts_with = "no_serve")]
    pub serve: Option<SocketAddr>,
    /// Don't serve the dashboard.
    #[arg(long, global = true)]
    pub no_serve: bool,
    /// Don't show desktop notifications.
    #[arg(long, global = true)]
    pub no_notify: bool,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Watch continuously (the default).
    Run,
    /// Scan once and exit.
    Scan {
        /// Full scan: every bag, and check which ones sold out.
        #[arg(long)]
        full: bool,
        /// Print every available bag afterwards.
        #[arg(long)]
        list: bool,
    },
    /// Print bags from the database.
    List {
        /// available, sold_out, delisted or all.
        #[arg(long, default_value = "available")]
        status: String,
        /// Only bags first seen within this long, e.g. 24h or 7d (baseline bags excluded).
        #[arg(long, value_parser = humantime::parse_duration)]
        new_within: Option<Duration>,
    },
    /// List the model numbers the store has in stock.
    Models,
    /// Write a commented starter config file.
    Init {
        /// Where to write it.
        #[arg(default_value = DEFAULT_FILE)]
        path: PathBuf,
        /// Replace an existing file.
        #[arg(long)]
        force: bool,
    },
}

impl Overrides {
    fn apply(&self, config: &mut Config) {
        if let Some(models) = &self.models {
            config.models = models.clone();
        }
        if let Some(currency) = self.currency {
            config.currency = currency;
        }
        if let Some(database) = &self.database {
            config.database = database.clone();
        }
        if let Some(interval) = self.interval {
            config.scan.interval = interval;
        }
        config.scan.all_hours |= self.all_hours;
        config.scan.weekends |= self.weekends;
        if let Some(addr) = self.serve {
            config.server.enabled = true;
            config.server.addr = addr;
        }
        if self.no_serve {
            config.server.enabled = false;
        }
        if self.no_notify {
            config.notify.desktop = false;
        }
    }
}

pub async fn run(cli: Cli) -> Result<()> {
    if let Some(Command::Init { path, force }) = &cli.command {
        return init(path, *force);
    }
    let (mut config, source) = Config::load(cli.config.as_deref())?;
    cli.overrides.apply(&mut config);
    config.validate()?;
    match source {
        Some(path) => log_info!("Config: {}", path.display()),
        None => log_info!("Config: built-in defaults (run `freitag-watcher init` to customise)"),
    }
    let config = Arc::new(config);

    match cli.command.unwrap_or(Command::Run) {
        Command::Run => watch(config).await,
        Command::Scan { full, list } => {
            let watcher = watcher(config.clone())?;
            let kind = if full {
                ScanKind::Full
            } else {
                ScanKind::Quick
            };
            let outcome = watcher.scan(kind).await;
            outcome.result?;
            if list {
                print_products(&watcher.db, &config, vec![Status::Available], None)?;
            }
            Ok(())
        }
        Command::List { status, new_within } => {
            let statuses = match status.as_str() {
                "all" => vec![],
                other => vec![other.parse::<Status>().map_err(anyhow::Error::msg)?],
            };
            let db = Db::open(&config.database)?;
            print_products(&db, &config, statuses, new_within)
        }
        Command::Models => {
            let scraper = Scraper::new(&config)?;
            let mut models = scraper.models().await?;
            models.sort_by(|a, b| {
                (a.subcategory_en(), &a.model).cmp(&(b.subcategory_en(), &b.model))
            });
            for m in models {
                let watched = if config.models.contains(&m.model) {
                    "*"
                } else {
                    " "
                };
                println!(
                    "{watched} {:<8} {:<24} {}",
                    m.model,
                    m.name.as_deref().unwrap_or(""),
                    m.subcategory_en()
                );
            }
            println!("\n* = watched");
            Ok(())
        }
        Command::Init { .. } => unreachable!(),
    }
}

fn watcher(config: Arc<Config>) -> Result<Watcher> {
    Ok(Watcher {
        db: Arc::new(Db::open(&config.database)?),
        scraper: Scraper::new(&config)?,
        live: Live::default(),
        config,
    })
}

async fn watch(config: Arc<Config>) -> Result<()> {
    let watcher = watcher(config.clone())?;
    lock_started(&watcher.live);
    log_info!(
        "Watching {} ({} store, prices in {})",
        config.models.join(", "),
        config.currency.locale(),
        config.currency.code()
    );
    log_info!("Database: {}", config.database.display());
    let scan = &config.scan;
    let window = if scan.all_hours {
        "around the clock".to_owned()
    } else {
        format!(
            "{:02}:00–{:02}:00 New York time",
            scan.window[0], scan.window[1]
        )
    };
    log_info!(
        "Quick scan every {} ({}{}); full scan {}",
        humantime::format_duration(scan.interval),
        window,
        if scan.weekends {
            ", every day"
        } else {
            ", Mon–Fri"
        },
        if config.full_scan.enabled {
            format!(
                "every {}",
                humantime::format_duration(config.full_scan.every)
            )
        } else {
            "off".to_owned()
        }
    );
    let (trigger, triggers) = mpsc::channel(1);
    if config.server.enabled {
        web::spawn(
            config.server.addr,
            web::AppState {
                config: config.clone(),
                db: watcher.db.clone(),
                live: watcher.live.clone(),
                trigger,
            },
        )
        .await?;
        log_info!("Dashboard: http://{}", config.server.addr);
    }
    watcher.run(triggers).await
}

fn lock_started(live: &Live) {
    crate::watch::lock(live).started_at = Some(Utc::now());
}

fn print_products(
    db: &Db,
    config: &Config,
    statuses: Vec<Status>,
    new_within: Option<Duration>,
) -> Result<()> {
    let mut products = db.products(&ProductFilter {
        models: Some(config.models.clone()),
        statuses,
        gone_since: None,
    })?;
    if let Some(within) = new_within {
        let since = Utc::now() - TimeDelta::from_std(within).unwrap_or(TimeDelta::MAX);
        products.retain(|t| !t.baseline && t.first_seen >= since);
    }
    for t in &products {
        let p = &t.product;
        println!(
            "{:<9} {:<18} {:<28} {:>12}  {}  {}",
            t.status.as_str(),
            p.title(),
            p.color,
            p.price_text(),
            t.first_seen.format("%Y-%m-%d %H:%M"),
            p.url.as_deref().unwrap_or(&p.sku)
        );
    }
    println!("{} bag(s)", products.len());
    Ok(())
}

fn init(path: &PathBuf, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists; pass --force to replace it",
            path.display()
        );
    }
    fs::write(path, EXAMPLE).with_context(|| format!("Writing {}", path.display()))?;
    println!("Wrote {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse_from(std::iter::once("freitag-watcher").chain(args.iter().copied()))
    }

    #[test]
    fn no_arguments_means_run_with_the_config_file() {
        let cli = parse(&[]);
        assert!(cli.command.is_none());
        assert!(cli.config.is_none() || std::env::var("FREITAG_CONFIG").is_ok());
    }

    #[test]
    fn flags_override_the_config() {
        let cli = parse(&[
            "scan",
            "--full",
            "--models",
            "f14,f155",
            "--interval",
            "30s",
            "--no-serve",
            "--currency",
            "CNY",
        ]);
        let mut config = Config::default();
        cli.overrides.apply(&mut config);
        config.validate().unwrap();
        assert_eq!(config.models, ["F14", "F155"]);
        assert_eq!(config.scan.interval, Duration::from_secs(30));
        assert_eq!(config.currency, Currency::Cny);
        assert!(!config.server.enabled);
        assert!(matches!(
            cli.command,
            Some(Command::Scan {
                full: true,
                list: false
            })
        ));
    }

    #[test]
    fn serve_has_a_default_address() {
        let mut config = Config::default();
        config.server.enabled = false;
        parse(&["--serve"]).overrides.apply(&mut config);
        assert!(config.server.enabled);
        assert_eq!(config.server.addr, "127.0.0.1:8787".parse().unwrap());
        assert!(Cli::try_parse_from(["fw", "--serve", "--no-serve"]).is_err());
    }
}
