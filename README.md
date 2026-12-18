# FREITAG Watcher

A Rust program for macOS or Linux. It watches **every** in-stock bag of the FREITAG models you pick on the official site, alerts you when new ones arrive, and runs a full scan once a day to mark bags that have sold out or been delisted. Data is stored in SQLite, and a web dashboard with filters is included.

## Quick start

Requires Rust and Cargo (stable).

```bash
cargo build --release
./target/release/freitag-watcher
```

All settings live in `freitag.toml`, so you don't have to type flags every time. Without that file, built-in defaults are used. `freitag-watcher init` writes a commented template (the same as `config.example.toml`).

The first scan of a model only records the current stock as a baseline, so **existing stock is never reported as new**. Only SKUs that show up after that count as new arrivals.

## Configuration (freitag.toml)

```toml
models = ["F306", "F155", "F553", "F14", "F41", "F42"]   # model codes; `freitag-watcher models` lists them
currency = "usd"                 # usd / cny / chf / eur / gbp / jpy
database = "data/freitag.db"     # relative paths are resolved against the config file's directory

[scan]
interval = "15m"                 # quick-scan interval, at least 10s, e.g. "30s", "5m"
jitter_percent = 10              # each interval varies randomly by ±10%
page_size = 48                   # items per page in a quick scan (newest first)
window = [3, 12]                 # New York time [start, end) hours
all_hours = false                # true = around the clock
weekends = false                 # true = scan on weekends too
# outside_window = "2h"          # slower interval outside the window; if unset, scanning pauses outside it
concurrency = 4                  # concurrent requests during a full scan
timeout = "20s"

[full_scan]
enabled = true
every = "24h"                    # full-scan interval; runs at startup if the last one is older than this

[notify]
desktop = true                   # macOS notifications: new arrivals and restocks
sold_out = false                 # also notify when bags sell out or are delisted

[server]
enabled = true
addr = "127.0.0.1:8787"
```

High-frequency example: `interval = "30s"`, `all_hours = true`, `weekends = true`.

## Commands

| Command | What it does |
|---|---|
| `freitag-watcher` / `freitag-watcher run` | Watch continuously (default) |
| `freitag-watcher scan` | Run one quick scan and exit |
| `freitag-watcher scan --full` | Run one full scan now (including sold-out/delisted checks) |
| `freitag-watcher scan --list` | Scan, then list every in-stock bag |
| `freitag-watcher list [--status available\|sold_out\|delisted\|all] [--new-within 24h]` | List bags from the database |
| `freitag-watcher models` | List model codes currently in stock on the site (`*` = watched) |
| `freitag-watcher init [path] [--force]` | Write a config template |

Global flags, which override the config file for this run only: `--config FILE` (or the `FREITAG_CONFIG` environment variable), `--models F14,F155`, `--currency cny`, `--database PATH`, `--interval 30s`, `--all-hours`, `--weekends`, `--serve [ADDR]`, `--no-serve`, `--no-notify`.

## How it works

A model page's HTML embeds only the first 24 bags; the rest are loaded by the page's "Load more" button through a public product query endpoint. This program calls that same endpoint directly (no login, no cookies), so it is:

- **Complete**: every in-stock bag of each model is fetched (for example, all 36 for F14 instead of 24).
- **Fast**: one request can cover several models (`product=F14,F155,…`) with up to 500 items per page. Gzipped, 6 models come to about 50 KB (an HTML page is about 600 KB each). Measured: a full scan of 275 bags took 1 request and about 0.5 s; a quick scan takes about 0.3 s. The connection is kept open between scans, so there's no new handshake each time.

There are two kinds of scan:

1. **Quick scan** (every `interval`): reads the first page sorted by most recently modified, and reads the next page only while the current one still has unseen SKUs. Usually that's a single small request. When a model is scanned for the first time, its full stock is read as the baseline.
2. **Full scan** (once a day by default): reads all in-stock bags concurrently. Bags the database marks as available but that are missing from this listing are checked in batches against the site's availability endpoint:
   - the site still knows the SKU but it can't be bought → **sold_out**
   - the site no longer knows the SKU → **delisted**
   - still purchasable (for example, visible only to early-access members) → stays available

   A sold-out bag that shows up again is recorded as **restocked**.

On HTTP 403/429 the program stops immediately and backs off exponentially, starting at 15 minutes and capped at 4 hours (a `Retry-After` header is honoured). Network errors and 5xx responses are retried once.

## Storage (SQLite)

The database is at `data/freitag.db` by default and can be queried directly with `sqlite3`:

| Table | Contents |
|---|---|
| `products` | Every SKU ever seen: model, name, colour, price, link, image, status (available / sold_out / delisted), baseline flag, first/last seen, status-change time |
| `events` | Changes: new / restocked / sold_out / delisted, with time |
| `models` | Models whose first (baseline) scan is done |
| `scans` | Each scan's kind, duration, request count, items seen, new, gone, error |

Compared with a JSON state file: only changed rows are written, writes are transactional (a crash can't corrupt the data), history never needs truncating, and the dashboard and CLI can query by status, model and time.

```bash
sqlite3 data/freitag.db "SELECT model, status, count(*) FROM products GROUP BY 1, 2"
sqlite3 data/freitag.db "SELECT e.at, e.kind, p.model, p.color FROM events e JOIN products p USING (sku) ORDER BY e.at DESC LIMIT 20"
```

## Web dashboard

At http://127.0.0.1:8787 by default:

- Current phase, countdowns to the next quick and full scan, and "Scan now" and "Full scan" buttons
- Stats: bags available, new in the last 24 hours, gone in the last 24 hours, last scan duration
- **New arrivals**: switch between 24 hours / 3 days / 7 days / 30 days
- **Filters**: keyword, model, colour, status (available / sold out or delisted / sold out / delisted / all), arrival time, price range, sort. Filters are kept in the URL, so they survive a reload or a bookmark
- **Activity**: new, sold out, delisted, restocked, filterable by kind
- Recent scans

Sold-out and delisted bags stay on the dashboard for 30 days. Times are New York time. Images are lazy-loaded straight from FREITAG's image server.

JSON API: `GET /api/status`, `GET /api/products?status=available,sold_out&gone_days=30&model=F14`, `GET /api/events?limit=200`, `POST /api/scan` (body `{"full": true}`, must be JSON).

## Code layout

```
freitag.toml            # your config (config.example.toml is the template)
data/                   # runtime data: freitag.db (gitignored)
web/index.html          # dashboard (embedded at compile time)
src/
├── main.rs             # entry point
├── lib.rs              # module overview
├── cli.rs              # subcommands and override flags
├── config.rs           # loads and validates freitag.toml
├── model.rs            # shared types: Product, Status, Event, …
├── log.rs              # logging with New York timestamps
├── scrape/
│   ├── mod.rs          # HTTP client: paging, concurrency, availability checks, backoff
│   └── api.rs          # the site API's data format and conversion
├── store/
│   ├── mod.rs          # SQLite reads and writes
│   └── schema.sql      # table definitions
├── watch/
│   ├── mod.rs          # main loop: scheduling, backoff, notifications, live status
│   ├── scan.rs         # quick and full scans
│   ├── schedule.rs     # time window and jittered intervals
│   └── notify.rs       # macOS notifications
└── web/
    └── mod.rs          # dashboard and JSON API (axum)
```

## Running in the background (macOS)

```bash
cargo build --release
caffeinate -i ./target/release/freitag-watcher
```

Or keep it running after the terminal closes:

```bash
nohup ./target/release/freitag-watcher > watcher.log 2>&1 &
echo $! > watcher.pid
```

```bash
kill "$(cat watcher.pid)"
```

Run only one instance per database.

## Tests

```bash
cargo test
```

Covers config parsing and validation, API data conversion, link safety, the database logic for baseline/new/restocked/sold-out/delisted, the time window and jittered intervals, CLI overrides, dashboard routes and scan triggers.

## Limitations

- The product endpoint is the public one the site's own frontend calls, but it is not a documented API and may change. If parsing fails, the program reports an error and does not wipe any data.
- Quick scans rely on the "most recently modified first" sort to find new bags; anything they miss is caught by the next full scan.
- Bags marked early access are not returned by the endpoint by default.
- It only works while the computer running it is on and online. It never logs in, places orders or buys anything.
