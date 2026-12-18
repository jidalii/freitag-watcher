-- FREITAG Watcher database. Times are UTC, stored as text that sorts in time order.

-- Every bag ever seen in stock for a watched model, with its current status.
CREATE TABLE IF NOT EXISTS products (
    sku               TEXT PRIMARY KEY,
    model             TEXT NOT NULL,
    name              TEXT NOT NULL,
    color             TEXT NOT NULL,
    category          TEXT,
    price_minor       INTEGER,
    price_digits      INTEGER,
    currency          TEXT,
    url               TEXT,
    image             TEXT,
    status            TEXT NOT NULL CHECK (status IN ('available', 'sold_out', 'delisted')),
    -- 1 when the bag was already in stock at its model's first scan.
    baseline          INTEGER NOT NULL DEFAULT 0,
    first_seen        TEXT NOT NULL,
    last_seen         TEXT NOT NULL,
    status_changed_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS products_model_status ON products (model, status);
CREATE INDEX IF NOT EXISTS products_first_seen ON products (first_seen);

-- Activity feed: arrivals, restocks, sell-outs and delistings.
CREATE TABLE IF NOT EXISTS events (
    id   INTEGER PRIMARY KEY,
    sku  TEXT NOT NULL REFERENCES products (sku),
    kind TEXT NOT NULL CHECK (kind IN ('new', 'restocked', 'sold_out', 'delisted')),
    at   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_at ON events (at);

-- Models whose first scan is done: later finds count as new.
CREATE TABLE IF NOT EXISTS models (
    model          TEXT PRIMARY KEY,
    initialized_at TEXT NOT NULL
);

-- One row per scan, for the dashboard and for scheduling the full scan.
CREATE TABLE IF NOT EXISTS scans (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN ('quick', 'full')),
    started_at  TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    ok          INTEGER NOT NULL,
    requests    INTEGER NOT NULL DEFAULT 0,
    seen        INTEGER NOT NULL DEFAULT 0,
    new         INTEGER NOT NULL DEFAULT 0,
    gone        INTEGER NOT NULL DEFAULT 0,
    error       TEXT
);
CREATE INDEX IF NOT EXISTS scans_kind_started ON scans (kind, started_at);
