//! The one SQLite file everything lives in.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use rusqlite::Connection;

pub type Db = Arc<Mutex<Connection>>;

const SCHEMA: &str = "
-- Every version of every note. Rows are only ever added, and purged once
-- they've been out of date for 30 days. The newest row for a name is the note.
CREATE TABLE IF NOT EXISTS versions (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL,
    description TEXT NOT NULL,
    quote       TEXT,
    body        TEXT NOT NULL,
    private     INTEGER NOT NULL,
    archived    INTEGER NOT NULL,
    deleted     INTEGER NOT NULL,
    at          TEXT NOT NULL,
    by          TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS versions_by_name ON versions (name, id);

CREATE VIEW IF NOT EXISTS notes AS
    SELECT * FROM versions AS v
    WHERE NOT deleted AND id = (SELECT max(id) FROM versions WHERE name = v.name);

-- The tools allowed to connect. Only a hash of each token is kept.
CREATE TABLE IF NOT EXISTS tools (
    name       TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    private    INTEGER NOT NULL DEFAULT 0,
    last_used  TEXT
) STRICT;

-- Browser sign-ins, and one-time sign-in links waiting to be opened.
CREATE TABLE IF NOT EXISTS sessions (
    token_hash TEXT PRIMARY KEY,
    link       INTEGER NOT NULL,
    expires_at TEXT NOT NULL
) STRICT;
";

pub fn open(path: &Path) -> Result<Db> {
    let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    db.busy_timeout(Duration::from_secs(5))?;
    // Lets a backup read the file while the server writes to it.
    db.pragma_update(None, "journal_mode", "wal")?;
    // Overwrites what's purged, instead of leaving it in the file's free space.
    db.pragma_update(None, "secure_delete", true)?;
    db.execute_batch(SCHEMA)
        .context("setting up the database")?;
    Ok(Arc::new(Mutex::new(db)))
}
