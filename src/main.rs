//! A small shared memory for AI tools, with a page where its owner reads,
//! corrects and undoes what they save.

mod access;
mod db;
mod google;
mod mcp;
mod notes;
mod page;
mod search;
#[cfg(test)]
mod tests;

use std::{
    env, fs,
    path::{Path, PathBuf},
    process,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router, extract::State, http::StatusCode, middleware::from_fn_with_state, routing::get,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};
use tokio::net::TcpListener;
use tracing::Level;

use crate::{
    access::{Access, LINK_MINUTES, require_token},
    google::Google,
    mcp::Tools,
    notes::Notes,
    page::Page,
};

const USAGE: &str = "\
memory serve    run the server
memory link     print a link that signs one browser in to the notes page

Settings, from the environment:
MEMORY_DB              the database file (memory.db)
MEMORY_ADDR            the address to listen on (127.0.0.1:8750)
MEMORY_URL             the address browsers and tools use (http://<MEMORY_ADDR>)
MEMORY_OWNER           the Google account that owns the notes
MEMORY_GOOGLE_ID       the Google OAuth client that signs it in
MEMORY_GOOGLE_SECRET
MEMORY_LAST_BACKUP     a file touched after each backup; /health watches its age";

/// Backups run nightly, so one this old means a night was missed.
const BACKUP_MAX_HOURS: u64 = 26;

struct Settings {
    db: PathBuf,
    addr: String,
    url: String,
    last_backup: Option<PathBuf>,
}

impl Settings {
    fn from_env() -> Self {
        let setting = |name| env::var(name).ok().filter(|value| !value.is_empty());
        let addr = setting("MEMORY_ADDR").unwrap_or("127.0.0.1:8750".to_string());
        let url = setting("MEMORY_URL").unwrap_or(format!("http://{addr}"));
        let db = setting("MEMORY_DB").unwrap_or("memory.db".to_string());
        Self {
            db: db.into(),
            addr,
            url: url.trim_end_matches('/').to_string(),
            last_backup: setting("MEMORY_LAST_BACKUP").map(PathBuf::from),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_max_level(Level::WARN).init();

    let settings = Settings::from_env();
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["serve"] => serve(settings).await,
        ["link"] => link(&settings),
        _ => {
            eprintln!("{USAGE}");
            process::exit(2);
        }
    }
}

async fn serve(settings: Settings) -> Result<()> {
    ensure!(
        settings.url.starts_with("http"),
        "MEMORY_URL has to start with https://, or http:// for a local server"
    );
    let db = db::open(&settings.db)?;
    let app = app(&settings, Notes::new(db.clone()), Access::new(db));
    let addr = &settings.addr;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("listening on {addr}"))?;
    println!("Listening on {addr} for {}", settings.url);
    axum::serve(listener, app).await?;
    Ok(())
}

fn app(settings: &Settings, notes: Notes, access: Access) -> Router {
    let config = StreamableHttpServerConfig::default()
        // Every request needs a token, so it doesn't matter which name it came to.
        .disable_allowed_hosts()
        // Every request stands alone, so a restart never strands a client.
        .with_legacy_session_mode(false)
        .with_json_response(true);
    let tools = Tools::new(notes.clone());
    let sessions = Arc::new(NeverSessionManager::default());
    let mcp = StreamableHttpService::new(move || Ok(tools.clone()), sessions, config);
    let mcp = Router::new()
        .nest_service("/mcp", mcp)
        .layer(from_fn_with_state(access.clone(), require_token));

    let health = Router::new()
        .route("/health", get(health))
        .with_state((notes.clone(), settings.last_backup.clone()));
    let page = Page {
        notes,
        access,
        google: Google::from_env(&settings.url),
        url: settings.url.clone(),
    };
    page::router(page).merge(mcp).merge(health)
}

/// For an uptime monitor, so it needs no token and says nothing about the
/// notes, not even how many there are.
async fn health(
    State((notes, last_backup)): State<(Notes, Option<PathBuf>)>,
) -> (StatusCode, String) {
    match check(&notes, last_backup.as_deref()) {
        Ok(()) => (StatusCode::OK, "ok\n".to_string()),
        Err(e) => {
            let why = format!("{e:#}\n");
            (StatusCode::SERVICE_UNAVAILABLE, why)
        }
    }
}

fn check(notes: &Notes, last_backup: Option<&Path>) -> Result<()> {
    notes.works().context("the database doesn't work")?;
    if let Some(file) = last_backup {
        let changed = fs::metadata(file)
            .and_then(|file| file.modified())
            .context("there's no backup yet")?;
        let hours = changed.elapsed().unwrap_or_default().as_secs() / 3600;
        ensure!(
            hours < BACKUP_MAX_HOURS,
            "the last backup was {hours} hours ago"
        );
    }
    Ok(())
}

fn link(settings: &Settings) -> Result<()> {
    // Opening a database that isn't there would create an empty one, and a
    // link to that signs nobody in.
    ensure!(
        settings.db.exists(),
        "there's no database at {}; set MEMORY_DB to the server's",
        settings.db.display()
    );
    let db = db::open(&settings.db)?;
    let token = Access::new(db).link()?;
    println!("{}/signin/link/{token}", settings.url);
    eprintln!("It works once, for {LINK_MINUTES} minutes.");
    Ok(())
}
