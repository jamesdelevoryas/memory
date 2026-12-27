//! The notes: reading and saving them, the limits that keep them few and
//! accurate, and undo.

use std::collections::BTreeSet;

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{
    Connection, OptionalExtension, Row, TransactionBehavior, named_params,
    types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef},
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::db::Db;

/// Characters in the index every tool loads at the start of a task: about
/// 1,500 tokens.
pub const INDEX_LIMIT: usize = 6_000;
pub const NAME_LIMIT: usize = 40;
pub const DESCRIPTION_LIMIT: usize = 120;
pub const QUOTE_LIMIT: usize = 1_000;
pub const BODY_LIMIT: usize = 12_000;
/// How long a replaced or deleted version can still be brought back.
pub const UNDO_DAYS: i64 = 30;
/// Who a change is credited to when the notes' owner makes it on the page.
pub const OWNER: &str = "owner";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Preference,
    About,
    Project,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Preference, Kind::About, Kind::Project];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Preference => "preference",
            Kind::About => "about",
            Kind::Project => "project",
        }
    }
}

impl ToSql for Kind {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for Kind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        let kind = Kind::ALL.into_iter().find(|kind| kind.as_str() == text);
        kind.ok_or(FromSqlError::InvalidType)
    }
}

/// What a note says.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Note {
    pub name: String,
    pub kind: Kind,
    /// The one line the index shows. For a preference, the rule itself.
    pub description: String,
    /// The owner's exact words; every preference has them.
    pub quote: Option<String>,
    pub body: String,
    pub private: bool,
    pub archived: bool,
}

impl Note {
    /// The note's line in the index.
    pub fn index_line(&self) -> String {
        let private = if self.private { " (private)" } else { "" };
        format!("- {}{private}: {}\n", self.name, self.description)
    }

    /// How many of the index's characters the note takes up. The private mark
    /// isn't counted, so a full index never keeps a note from being hidden.
    fn index_size(&self) -> usize {
        if self.archived {
            return 0;
        }
        let line = format!("- {}: {}\n", self.name, self.description);
        line.chars().count()
    }
}

/// One saved version of a note.
#[derive(Debug, Clone)]
pub struct Saved {
    pub note: Note,
    pub version: i64,
    pub at: DateTime<Utc>,
    pub by: String,
}

/// A saved version next to the one it replaced.
pub struct Change {
    /// What was saved or, for a deletion, what was deleted.
    pub saved: Saved,
    pub deleted: bool,
    /// None when the note didn't exist before.
    pub before: Option<Note>,
    /// The version the note's last change made.
    pub last: i64,
    /// There's a note with this name now.
    pub exists: bool,
}

/// A change to part of a note; anything left out stays as it is.
#[derive(Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub name: String,
    /// The passage to replace, copied exactly. Leave out to add `new` at the end.
    pub old: Option<String>,
    /// What to put there. Leave out to remove the passage.
    pub new: Option<String>,
    /// A new one-line description.
    pub description: Option<String>,
    /// The user's exact words, needed to change what a preference says. They replace the ones in
    /// the note, so repeat what still counts.
    pub quote: Option<String>,
    /// True hides the note from tools that may not see private notes. Only the user can undo it.
    pub private: Option<bool>,
    /// True takes the note out of the index; false puts it back.
    pub archived: Option<bool>,
}

/// Whoever is asking: a connected tool, or the owner on the page.
#[derive(Debug, Clone)]
pub struct Caller {
    pub name: String,
    /// May see private notes.
    pub private: bool,
}

impl Caller {
    pub fn owner() -> Self {
        Self {
            name: OWNER.to_string(),
            private: true,
        }
    }

    fn is_owner(&self) -> bool {
        self.name == OWNER
    }

    fn sees(&self, note: &Note) -> bool {
        self.private || !note.private
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The request can't be done as asked. The text says why and what to do.
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Broken(#[from] rusqlite::Error),
}

/// Like `bail!`, for a request that can't be done as asked.
macro_rules! refuse {
    ($($why:tt)*) => {
        return Err($crate::notes::Error::Refused(format!($($why)*)))
    };
}
pub(crate) use refuse;

#[derive(Clone)]
pub struct Notes {
    db: Db,
}

impl Notes {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Every current note the caller may see, by name.
    pub fn all(&self, caller: &Caller) -> Result<Vec<Saved>, Error> {
        let db = self.db.lock().unwrap();
        let mut notes = all(&db)?;
        notes.retain(|saved| caller.sees(&saved.note));
        Ok(notes)
    }

    pub fn read(&self, caller: &Caller, name: &str) -> Result<Saved, Error> {
        let db = self.db.lock().unwrap();
        visible(&db, caller, name)
    }

    /// Creates a note, or replaces the version the caller read.
    pub fn write(&self, caller: &Caller, note: Note, read: Option<i64>) -> Result<Saved, Error> {
        let note = tidy(note);
        self.change(|db| {
            let name = &note.name;
            let found = current(db, name)?;
            let hidden = found.as_ref().is_some_and(|old| !caller.sees(&old.note));
            let before = found.filter(|_| !hidden);
            match (&before, read) {
                // It says this already, as when the same request comes twice.
                (Some(old), _) if old.note == note => return Ok(old.clone()),
                (Some(_), None) => refuse!(
                    "{name} already exists. Read it first, then replace the version you read or \
                     change part of it."
                ),
                (Some(old), Some(read)) if old.version != read => refuse!(
                    "{name} isn't at version {read} any more. Read it again and redo your change \
                     on top."
                ),
                (None, Some(_)) => refuse!(
                    "There's no note named {name}. Leave out expected_version to save a new one."
                ),
                _ => {}
            }
            let before = before.map(|old| old.note);
            check(db, caller, &note, before.as_ref())?;
            // This comes last because it gives a hidden note away. Trying names
            // to see which are taken then leaves notes the owner will notice.
            if hidden {
                refuse!(
                    "There's a private note named {name}, and you can't see it. Don't save a \
                     second one: ask the user to change it on the notes page."
                );
            }
            append(db, &note, false, &caller.name)
        })
    }

    /// Changes part of a note.
    pub fn edit(&self, caller: &Caller, edit: Edit) -> Result<Saved, Error> {
        self.change(|db| {
            let before = visible(db, caller, &edit.name)?.note;
            let quoted = given(edit.quote.clone()).is_some();
            let note = tidy(edited(&before, edit)?);
            let name = &note.name;
            if note == before {
                refuse!("That leaves {name} as it was; nothing was saved.");
            }
            let reworded = note.description != before.description || note.body != before.body;
            if note.kind == Kind::Preference && reworded && !quoted && !caller.is_owner() {
                refuse!(
                    "{name} is a preference, so changing what it says needs `quote`: the user's \
                     exact words. If they didn't say it, don't change it."
                );
            }
            check(db, caller, &note, Some(&before))?;
            append(db, &note, false, &caller.name)
        })
    }

    /// Deletes a note. It can be brought back on the page for 30 days.
    pub fn forget(&self, caller: &Caller, name: &str) -> Result<Saved, Error> {
        self.change(|db| {
            let before = visible(db, caller, name)?;
            append(db, &before.note, true, &caller.name)
        })
    }

    /// Changes from the last 30 days, newest first, to one note or to all.
    pub fn changes(&self, name: Option<&str>) -> Result<Vec<Change>, Error> {
        let db = self.db.lock().unwrap();
        let mut select = db.prepare(
            "SELECT *, (SELECT max(id) FROM versions WHERE name = v.name) AS last,
                 EXISTS (SELECT 1 FROM notes WHERE name = v.name) AS note_exists
             FROM versions AS v
             WHERE at >= :since AND (:name IS NULL OR name = :name)
             ORDER BY id DESC",
        )?;
        let params = named_params! { ":since": undo_cutoff(), ":name": name };
        let changes = select.query_map(params, |row| {
            let saved = saved(row)?;
            let before = before(&db, &saved.note.name, saved.version)?;
            Ok(Change {
                saved,
                deleted: row.get("deleted")?,
                before,
                last: row.get("last")?,
                exists: row.get("note_exists")?,
            })
        })?;
        Ok(changes.collect::<Result<_, _>>()?)
    }

    /// Puts a note back to how it was before a change: the version it
    /// replaced, or gone if the change created it. This is a change too, so it
    /// can be undone as well.
    ///
    /// `last` is the note's last change as far as the owner knows. If there's
    /// been another since, undoing would lose it unseen, so nothing happens.
    pub fn undo(&self, version: i64, last: i64) -> Result<Saved, Error> {
        self.change(|db| {
            let change = db
                .query_row(
                    "SELECT * FROM versions WHERE id = ?1 AND at >= ?2",
                    (version, undo_cutoff()),
                    saved,
                )
                .optional()?;
            let Some(change) = change else {
                refuse!("That change is more than {UNDO_DAYS} days old, so it can't be undone.");
            };
            let name = &change.note.name;
            let newest: i64 = db.query_row(
                "SELECT max(id) FROM versions WHERE name = ?1",
                [name],
                |row| row.get(0),
            )?;
            if newest != last {
                refuse!("{name} has changed again since you opened that page. Reload it first.");
            }
            match before(db, name, version)? {
                Some(mut note) => {
                    // An older version may be from before the note was hidden.
                    // Only undoing that very change shows it to every tool.
                    note.private |= hidden_since(db, name, version)?;
                    append(db, &note, false, OWNER)
                }
                None => {
                    let now = visible(db, &Caller::owner(), name)?;
                    append(db, &now.note, true, OWNER)
                }
            }
        })
    }

    /// Whether a note was private at any time after one of its versions.
    pub fn hidden_since(&self, name: &str, version: i64) -> Result<bool, Error> {
        let db = self.db.lock().unwrap();
        hidden_since(&db, name, version)
    }

    /// Fails if the notes can't be read, or a change to them couldn't be saved.
    pub fn works(&self) -> Result<(), Error> {
        let db = self.db.lock().unwrap();
        all(&db)?;
        // Reading goes on when the disk is full or read-only, so this also
        // writes a number that nothing uses.
        db.pragma_update(None, "user_version", 1)?;
        Ok(())
    }

    /// Runs one change in a transaction, so a refusal saves nothing. Each one
    /// also drops what was replaced or deleted more than 30 days ago.
    fn change(
        &self,
        run: impl FnOnce(&Connection) -> Result<Saved, Error>,
    ) -> Result<Saved, Error> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let saved = run(&tx)?;
        tx.execute(
            "DELETE FROM versions AS v
             WHERE at < ?1 AND (deleted OR EXISTS (
                 SELECT 1 FROM versions WHERE name = v.name AND id > v.id AND at < ?1
             ))",
            [undo_cutoff()],
        )?;
        tx.commit()?;
        Ok(saved)
    }
}

/// How many characters the notes take up in the index.
pub fn index_size(notes: &[Saved]) -> usize {
    notes.iter().map(|saved| saved.note.index_size()).sum()
}

fn check(
    db: &Connection,
    caller: &Caller,
    note: &Note,
    before: Option<&Note>,
) -> Result<(), Error> {
    check_text(note)?;
    let was_private = before.is_some_and(|before| before.private);
    if was_private && !note.private && !caller.is_owner() {
        refuse!("Only the user can make a private note visible again, on the notes page.");
    }
    let mut others = all(db)?;
    others.retain(|other| other.note.name != note.name);
    let size = index_size(&others) + note.index_size();
    // Private notes count towards the size, but a refusal gives nothing else
    // about them away.
    others.retain(|other| caller.sees(&other.note));
    if before.is_none() && !caller.is_owner() {
        check_topic(note, &others)?;
    }
    if note.index_size() > before.map_or(0, Note::index_size) {
        check_index(size, &others)?;
    }
    Ok(())
}

fn check_text(note: &Note) -> Result<(), Error> {
    let name = &note.name;
    let slug = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    let hyphen_end = name.starts_with('-') || name.ends_with('-');
    if name.is_empty() || name.len() > NAME_LIMIT || hyphen_end || !name.chars().all(slug) {
        refuse!(
            "A name is lowercase letters, digits and hyphens, at most {NAME_LIMIT} characters."
        );
    }
    if note.description.is_empty() || note.description.contains(['\n', '\r']) {
        refuse!("The description is one line that says what's in the note.");
    }
    let quote = note.quote.as_deref().unwrap_or_default();
    for (part, text, limit) in [
        ("description", note.description.as_str(), DESCRIPTION_LIMIT),
        ("quote", quote, QUOTE_LIMIT),
        ("note", &note.body, BODY_LIMIT),
    ] {
        let length = text.chars().count();
        if length > limit {
            refuse!("The {part} is {length} characters; the most is {limit}. Shorten it.");
        }
    }
    if note.kind == Kind::Preference && quote.is_empty() {
        refuse!(
            "A preference needs `quote`: the user's exact words. If they didn't say it, it's a \
             guess, so don't save it as a preference."
        );
    }
    Ok(())
}

/// One note per topic: a new name that shares most of its words with an
/// existing one is nearly always the same topic.
fn check_topic(note: &Note, others: &[Saved]) -> Result<(), Error> {
    let twin = others
        .iter()
        .map(|other| &other.note)
        .find(|other| alike(&other.name, &note.name));
    if let Some(twin) = twin {
        let archived = if twin.archived { " (archived)" } else { "" };
        refuse!(
            "{}{archived} looks like the same topic: \"{}\". Add to that note with memory_edit, \
             or pick a name that shows how this one differs.",
            twin.name,
            twin.description
        );
    }
    Ok(())
}

/// Whether two names share at least two words, and half of all they have.
fn alike(a: &str, b: &str) -> bool {
    let a: BTreeSet<&str> = a.split('-').collect();
    let b: BTreeSet<&str> = b.split('-').collect();
    let shared = a.intersection(&b).count();
    shared >= 2 && shared * 2 >= a.union(&b).count()
}

fn check_index(size: usize, others: &[Saved]) -> Result<(), Error> {
    if size <= INDEX_LIMIT {
        return Ok(());
    }
    let mut projects: Vec<&Saved> = others
        .iter()
        .filter(|other| other.note.kind == Kind::Project && !other.note.archived)
        .collect();
    projects.sort_by_key(|project| project.at);
    let oldest = projects
        .iter()
        .take(5)
        .map(|project| project.note.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let oldest = match oldest.as_str() {
        "" => String::new(),
        names => format!(" Projects untouched the longest: {names}."),
    };
    refuse!(
        "The index is full: this would make it {size} of {INDEX_LIMIT} characters. First merge \
         notes, or archive something that's over.{oldest}"
    );
}

/// Drops blank ends, and a quote with nothing in it.
pub fn tidy(note: Note) -> Note {
    let quote = given(note.quote).map(|quote| quote.trim().to_string());
    Note {
        description: note.description.trim().to_string(),
        quote,
        body: note.body.trim_end().to_string(),
        ..note
    }
}

/// Some models fill in every parameter and leave the ones they don't need
/// blank, so blank counts as left out.
fn given(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}

fn edited(note: &Note, edit: Edit) -> Result<Note, Error> {
    let body = match (given(edit.old), edit.new) {
        (Some(old), new) => match note.body.matches(&old).count() {
            1 => {
                let new = new.unwrap_or_default();
                note.body.replacen(&old, &new, 1)
            }
            0 => refuse!(
                "`old` isn't in the note's body. Read it again and copy the passage exactly. The \
                 line under the name is the description: pass `description` to change that."
            ),
            n => refuse!("`old` appears {n} times. Include more of the text around it."),
        },
        (None, new) => match given(new) {
            Some(new) => {
                let body = format!("{}\n\n{}", note.body, new.trim());
                body.trim_start().to_string()
            }
            None => note.body.clone(),
        },
    };
    Ok(Note {
        name: note.name.clone(),
        kind: note.kind,
        description: given(edit.description).unwrap_or(note.description.clone()),
        quote: given(edit.quote).or(note.quote.clone()),
        body,
        private: edit.private.unwrap_or(note.private),
        archived: edit.archived.unwrap_or(note.archived),
    })
}

fn all(db: &Connection) -> Result<Vec<Saved>, Error> {
    let mut select = db.prepare("SELECT * FROM notes ORDER BY name")?;
    let notes = select.query_map([], saved)?;
    Ok(notes.collect::<Result<_, _>>()?)
}

fn current(db: &Connection, name: &str) -> Result<Option<Saved>, Error> {
    let found = db
        .query_row("SELECT * FROM notes WHERE name = ?1", [name], saved)
        .optional()?;
    Ok(found)
}

/// A note the caller may see. One they may not looks the same as none at all.
fn visible(db: &Connection, caller: &Caller, name: &str) -> Result<Saved, Error> {
    match current(db, name)? {
        Some(saved) if caller.sees(&saved.note) => Ok(saved),
        _ => refuse!("There's no note named {name}."),
    }
}

/// What a change replaced: None if there was no note at the time.
fn before(db: &Connection, name: &str, version: i64) -> rusqlite::Result<Option<Note>> {
    let previous = db
        .query_row(
            "SELECT * FROM versions WHERE name = ?1 AND id < ?2 ORDER BY id DESC LIMIT 1",
            (name, version),
            |row| {
                let deleted: bool = row.get("deleted")?;
                Ok((saved(row)?.note, deleted))
            },
        )
        .optional()?;
    Ok(previous.and_then(|(note, deleted)| (!deleted).then_some(note)))
}

/// Counts versions from before the note was deleted and its name used again.
fn hidden_since(db: &Connection, name: &str, version: i64) -> Result<bool, Error> {
    let hidden = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM versions WHERE name = ?1 AND id > ?2 AND private)",
        (name, version),
        |row| row.get(0),
    )?;
    Ok(hidden)
}

fn append(db: &Connection, note: &Note, deleted: bool, by: &str) -> Result<Saved, Error> {
    let at = Utc::now();
    let params = named_params! {
        ":name": note.name, ":kind": note.kind, ":description": note.description,
        ":quote": note.quote, ":body": note.body, ":private": note.private,
        ":archived": note.archived, ":deleted": deleted, ":at": at, ":by": by,
    };
    db.execute(
        "INSERT INTO versions
             (name, kind, description, quote, body, private, archived, deleted, at, by)
         VALUES
             (:name, :kind, :description, :quote, :body, :private, :archived, :deleted, :at, :by)",
        params,
    )?;
    Ok(Saved {
        note: note.clone(),
        version: db.last_insert_rowid(),
        at,
        by: by.to_string(),
    })
}

fn saved(row: &Row<'_>) -> rusqlite::Result<Saved> {
    let note = Note {
        name: row.get("name")?,
        kind: row.get("kind")?,
        description: row.get("description")?,
        quote: row.get("quote")?,
        body: row.get("body")?,
        private: row.get("private")?,
        archived: row.get("archived")?,
    };
    Ok(Saved {
        note,
        version: row.get("id")?,
        at: row.get("at")?,
        by: row.get("by")?,
    })
}

fn undo_cutoff() -> DateTime<Utc> {
    Utc::now() - TimeDelta::days(UNDO_DAYS)
}
