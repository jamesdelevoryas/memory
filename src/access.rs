//! Who can connect: AI tools, each with its own token, and the owner's
//! browsers. Only hashes of tokens and sessions are stored.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};

use crate::{
    db::Db,
    notes::{Caller, Error, NAME_LIMIT, OWNER, refuse},
};

pub const SESSION_DAYS: i64 = 30;
pub const LINK_MINUTES: i64 = 10;

#[derive(Clone)]
pub struct Access {
    db: Db,
}

/// An AI tool that can connect.
pub struct Tool {
    pub name: String,
    /// The owner lets it see private notes.
    pub private: bool,
    pub last_used: Option<DateTime<Utc>>,
}

impl Access {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Adds a tool and returns its token, which isn't kept anywhere.
    pub fn add_tool(&self, name: &str) -> Result<String, Error> {
        let slug = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if name.is_empty() || name.len() > NAME_LIMIT || !name.chars().all(slug) || name == OWNER {
            refuse!("Use lowercase letters, digits and hyphens, like claude-code.");
        }
        let secret = random_hex();
        let token = format!("mem_{secret}");
        let db = self.db.lock().unwrap();
        let added = db.execute(
            "INSERT INTO tools (name, token_hash) VALUES (?1, ?2) ON CONFLICT (name) DO NOTHING",
            (name, hash(&token)),
        )?;
        if added == 0 {
            refuse!(
                "{name} is already connected. To change its token, add it again under another \
                 name, switch it over, and only then remove this one."
            );
        }
        Ok(token)
    }

    pub fn tools(&self) -> Result<Vec<Tool>, Error> {
        let db = self.db.lock().unwrap();
        let mut select = db.prepare("SELECT name, private, last_used FROM tools ORDER BY name")?;
        let tools = select.query_map([], |row| {
            Ok(Tool {
                name: row.get("name")?,
                private: row.get("private")?,
                last_used: row.get("last_used")?,
            })
        })?;
        Ok(tools.collect::<Result<_, _>>()?)
    }

    pub fn set_private(&self, tool: &str, private: bool) -> Result<(), Error> {
        let db = self.db.lock().unwrap();
        db.execute(
            "UPDATE tools SET private = ?2 WHERE name = ?1",
            (tool, private),
        )?;
        Ok(())
    }

    pub fn remove_tool(&self, tool: &str) -> Result<(), Error> {
        let db = self.db.lock().unwrap();
        db.execute("DELETE FROM tools WHERE name = ?1", [tool])?;
        Ok(())
    }

    /// The tool a token belongs to.
    fn caller(&self, token: &str) -> Result<Option<Caller>, Error> {
        let db = self.db.lock().unwrap();
        let caller = db
            .query_row(
                "UPDATE tools SET last_used = ?2 WHERE token_hash = ?1 RETURNING name, private",
                (hash(token), Utc::now()),
                |row| {
                    Ok(Caller {
                        name: row.get("name")?,
                        private: row.get("private")?,
                    })
                },
            )
            .optional()?;
        Ok(caller)
    }

    /// Signs a browser in. The token returned goes in its cookie.
    pub fn sign_in(&self) -> Result<String, Error> {
        self.start(false, TimeDelta::days(SESSION_DAYS))
    }

    /// A token for a link that signs one browser in, once.
    pub fn link(&self) -> Result<String, Error> {
        self.start(true, TimeDelta::minutes(LINK_MINUTES))
    }

    fn start(&self, link: bool, lasts: TimeDelta) -> Result<String, Error> {
        let token = random_hex();
        let now = Utc::now();
        let db = self.db.lock().unwrap();
        db.execute("DELETE FROM sessions WHERE expires_at < ?1", [now])?;
        db.execute(
            "INSERT INTO sessions (token_hash, link, expires_at) VALUES (?1, ?2, ?3)",
            (hash(&token), link, now + lasts),
        )?;
        Ok(token)
    }

    /// Uses up a sign-in link. False if it's unknown, used or expired.
    pub fn open_link(&self, token: &str) -> Result<bool, Error> {
        let db = self.db.lock().unwrap();
        let used = db.execute(
            "DELETE FROM sessions WHERE token_hash = ?1 AND link AND expires_at > ?2",
            (hash(token), Utc::now()),
        )?;
        Ok(used == 1)
    }

    pub fn signed_in(&self, token: &str) -> Result<bool, Error> {
        let db = self.db.lock().unwrap();
        let found = db.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM sessions WHERE token_hash = ?1 AND NOT link AND expires_at > ?2
             )",
            (hash(token), Utc::now()),
            |row| row.get(0),
        )?;
        Ok(found)
    }

    pub fn sign_out(&self, token: &str) -> Result<(), Error> {
        let db = self.db.lock().unwrap();
        db.execute("DELETE FROM sessions WHERE token_hash = ?1", [hash(token)])?;
        Ok(())
    }
}

/// Lets a request through to the MCP tools only with a tool's token, and tells
/// them whose it is.
pub async fn require_token(
    State(access): State<Access>,
    mut request: Request,
    next: Next,
) -> Result<Response, Error> {
    let caller = match bearer(request.headers()) {
        Some(token) => access.caller(token)?,
        None => None,
    };
    let Some(caller) = caller else {
        return Ok((StatusCode::UNAUTHORIZED, "missing or unknown token\n").into_response());
    };
    request.extensions_mut().insert(caller);
    Ok(next.run(request).await)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    value.strip_prefix("Bearer ")
}

fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token))
}

pub fn random_hex() -> String {
    let bytes: [u8; 32] = rand::random();
    hex::encode(bytes)
}
