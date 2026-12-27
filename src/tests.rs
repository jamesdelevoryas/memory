use std::{
    fs::File,
    time::{Duration, SystemTime},
};

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{Client, RequestBuilder, StatusCode, header, redirect::Policy};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

use super::*;
use crate::{
    db::Db,
    notes::{
        BODY_LIMIT, Caller, DESCRIPTION_LIMIT, Edit, Error, INDEX_LIMIT, Kind, NAME_LIMIT, Note,
        QUOTE_LIMIT, Saved, UNDO_DAYS, index_size,
    },
    search::search,
};

// ---- The notes ----

struct Store {
    notes: Notes,
    db: Db,
    _dir: TempDir,
}

fn store() -> Store {
    let dir = tempdir().unwrap();
    let db = db::open(&dir.path().join("memory.db")).unwrap();
    Store {
        notes: Notes::new(db.clone()),
        db,
        _dir: dir,
    }
}

fn note(name: &str) -> Note {
    Note {
        name: name.to_string(),
        kind: Kind::About,
        description: format!("What there is to know about {name}"),
        quote: None,
        body: String::new(),
        private: false,
        archived: false,
    }
}

/// A tool without access to private notes.
fn tool() -> Caller {
    Caller {
        name: "claude-code".to_string(),
        private: false,
    }
}

fn trusted() -> Caller {
    Caller {
        name: "codex".to_string(),
        private: true,
    }
}

fn refused<T>(result: Result<T, Error>) -> String {
    match result {
        Ok(_) => panic!("that should have been refused"),
        Err(Error::Refused(why)) => why,
        Err(Error::Broken(e)) => panic!("{e:#}"),
    }
}

fn names(saved: &[Saved]) -> Vec<&str> {
    saved.iter().map(|saved| saved.note.name.as_str()).collect()
}

/// The names a search finds for a caller, best first.
fn find(notes: &Notes, caller: &Caller, words: &str) -> Vec<String> {
    let notes = notes.all(caller).unwrap();
    let hits = search(&notes, words);
    hits.iter().map(|hit| hit.note.name.clone()).collect()
}

/// Makes everything saved so far look `days` older.
fn age(db: &Db, days: i64) {
    let db = db.lock().unwrap();
    let mut select = db.prepare("SELECT id, at FROM versions").unwrap();
    let versions: Vec<(i64, DateTime<Utc>)> = select
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for (id, at) in versions {
        let older = at - TimeDelta::days(days);
        db.execute("UPDATE versions SET at = ?2 WHERE id = ?1", (id, older))
            .unwrap();
    }
}

/// An edit of a note that changes nothing yet.
fn edit(name: &str) -> Edit {
    Edit {
        name: name.to_string(),
        ..Edit::default()
    }
}

fn add(name: &str, text: &str) -> Edit {
    Edit {
        new: Some(text.to_string()),
        ..edit(name)
    }
}

fn hide(name: &str) -> Edit {
    Edit {
        private: Some(true),
        ..edit(name)
    }
}

fn archive(name: &str) -> Edit {
    Edit {
        archived: Some(true),
        ..edit(name)
    }
}

/// Undoes a change, as the page does right after loading.
fn undo(notes: &Notes, change: &Saved) -> Result<Saved, Error> {
    let changes = notes.changes(Some(&change.note.name)).unwrap();
    let last = changes.first().map_or(0, |change| change.last);
    notes.undo(change.version, last)
}

#[test]
fn a_note_is_replaced_only_by_someone_who_read_it() {
    let Store { notes, .. } = store();
    let first = notes.write(&tool(), note("bike"), None).unwrap();
    assert!(refused(notes.write(&tool(), note("boat"), Some(1))).contains("no note named boat"));
    let mut better = note("bike");
    better.body = "Steel frame.".to_string();
    assert!(refused(notes.write(&tool(), better.clone(), None)).contains("already exists"));
    let second = notes
        .write(&tool(), better.clone(), Some(first.version))
        .unwrap();

    let why = refused(notes.write(&tool(), note("bike"), Some(first.version)));
    // It has to read the note to learn the new version.
    let version = format!("version {}", second.version);
    assert!(
        why.contains("Read it again") && !why.contains(&version),
        "{why}"
    );
    // The same request sent twice works and adds nothing to its history.
    for read in [None, Some(first.version), Some(second.version)] {
        let same = notes.write(&tool(), better.clone(), read).unwrap();
        assert_eq!(same.version, second.version);
    }
    assert_eq!(notes.changes(None).unwrap().len(), 2);
    assert_eq!(notes.read(&tool(), "bike").unwrap().note, better);
}

#[test]
fn a_preference_needs_the_users_words() {
    let Store { notes, .. } = store();
    let mut rule = note("tabs");
    rule.kind = Kind::Preference;
    for quote in [None, Some(String::new()), Some("  ".to_string())] {
        rule.quote = quote;
        assert!(refused(notes.write(&tool(), rule.clone(), None)).contains("exact words"));
    }
    rule.quote = Some("use tabs".to_string());
    notes.write(&tool(), rule, None).unwrap();

    // So does changing what one says, in either place.
    let spaces = |quote: Option<&str>| Edit {
        description: Some("Use spaces.".to_string()),
        quote: quote.map(str::to_string),
        ..edit("tabs")
    };
    for guess in [
        spaces(None),
        spaces(Some(" ")),
        add("tabs", "In Python too."),
    ] {
        assert!(refused(notes.edit(&tool(), guess)).contains("exact words"));
    }
    let said = spaces(Some("spaces from now on"));
    notes.edit(&tool(), said).unwrap();
    // Archiving one isn't changing what it says, and the owner needs no quote.
    notes.edit(&tool(), archive("tabs")).unwrap();
    notes
        .edit(&Caller::owner(), add("tabs", "In Python too."))
        .unwrap();
}

#[test]
fn a_tool_without_access_never_sees_a_private_note() {
    let Store { notes, .. } = store();
    let mut secret = note("passport");
    secret.body = "Number X123".to_string();
    secret.private = true;
    // It may save one, but not read it back.
    notes.write(&tool(), secret, None).unwrap();
    notes.write(&tool(), note("bike"), None).unwrap();

    assert_eq!(names(&notes.all(&tool()).unwrap()), ["bike"]);
    assert!(find(&notes, &tool(), "passport X123").is_empty());
    assert!(refused(notes.read(&tool(), "passport")).contains("no note"));
    assert!(refused(notes.edit(&tool(), archive("passport"))).contains("no note"));
    assert!(refused(notes.forget(&tool(), "passport")).contains("no note"));
    let guess = refused(notes.write(&tool(), note("passport"), Some(1)));
    assert!(guess.contains("no note"), "{guess}");
    // Only a note that would otherwise be saved finds out, so that a tool
    // doesn't go on to save a second one under another name.
    let mut bad = note("passport");
    bad.description = String::new();
    assert!(refused(notes.write(&tool(), bad, None)).contains("one line"));
    let why = refused(notes.write(&tool(), note("passport"), None));
    assert!(why.contains("ask the user"), "{why}");

    assert_eq!(names(&notes.all(&trusted()).unwrap()), ["bike", "passport"]);
    assert_eq!(find(&notes, &trusted(), "X123"), ["passport"]);
}

/// Otherwise a tool could learn a private note's words by saving notes with
/// guesses in them and watching their order change.
#[test]
fn a_private_note_doesnt_change_what_others_find() {
    let Store { notes, .. } = store();
    let write = |name: &str, body: &str, private: bool| {
        let mut note = note(name);
        note.body = body.to_string();
        note.private = private;
        notes.write(&Caller::owner(), note, None).unwrap()
    };
    write("guess", "asthma", false);
    write("yardstick", "zyzzyva", false);
    let order = || find(&notes, &tool(), "asthma zyzzyva");
    let before = order();
    for n in 0..5 {
        write(&format!("health{n}"), "asthma", true);
    }
    assert_eq!(order(), before);
}

#[test]
fn only_the_owner_makes_a_private_note_visible_again() {
    let Store { notes, .. } = store();
    notes.write(&tool(), note("health"), None).unwrap();
    notes.edit(&tool(), hide("health")).unwrap();
    let show = || Edit {
        private: Some(false),
        ..edit("health")
    };
    assert!(refused(notes.edit(&trusted(), show())).contains("Only the user"));
    let version = notes.read(&trusted(), "health").unwrap().version;
    let mut visible = note("health");
    visible.body = "Asthma.".to_string();
    let why = refused(notes.write(&trusted(), visible, Some(version)));
    assert!(why.contains("Only the user"), "{why}");
    notes.edit(&Caller::owner(), show()).unwrap();
    notes.read(&tool(), "health").unwrap();
}

/// The versions from before a note was hidden were visible to every tool.
#[test]
fn going_back_keeps_a_private_note_private() {
    let Store { notes, .. } = store();
    notes.write(&tool(), note("health"), None).unwrap();
    let wrong = notes.edit(&tool(), add("health", "Wrong.")).unwrap();
    let hidden = notes.edit(&Caller::owner(), hide("health")).unwrap();

    let back = undo(&notes, &wrong).unwrap();
    assert!(back.note.private && back.note.body.is_empty());
    undo(&notes, &back).unwrap();
    // The same once it's deleted and a tool has used its name again.
    notes.forget(&Caller::owner(), "health").unwrap();
    notes.write(&tool(), note("health"), None).unwrap();
    assert!(undo(&notes, &wrong).unwrap().note.private);

    // Undoing the very change that hid it does show it.
    notes
        .edit(&Caller::owner(), add("health", "More."))
        .unwrap();
    assert!(undo(&notes, &hidden).unwrap().note.private);
    notes.write(&tool(), note("boat"), None).unwrap();
    let hidden = notes.edit(&tool(), hide("boat")).unwrap();
    assert!(!undo(&notes, &hidden).unwrap().note.private);
}

#[test]
fn the_index_grows_only_while_it_fits() {
    let Store { notes, .. } = store();
    let project = |n: usize| {
        let mut project = note(&format!("project{n}"));
        project.kind = Kind::Project;
        project.description = "x".repeat(110);
        // A tool can't see these, but they take up room for those that can.
        project.private = n % 2 == 1;
        project
    };
    let mut n = 0;
    let why = loop {
        match notes.write(&tool(), project(n), None) {
            Ok(_) => n += 1,
            Err(e) => break e.to_string(),
        }
    };
    let size = index_size(&notes.all(&trusted()).unwrap());
    assert!(size <= INDEX_LIMIT && size > INDEX_LIMIT - 140, "{size}");
    assert!(
        why.contains("full") && why.contains("project0, project2"),
        "{why}"
    );

    // A note can still change or be hidden, and archiving one makes room.
    notes.edit(&tool(), add("project0", "More.")).unwrap();
    notes.edit(&Caller::owner(), hide("project0")).unwrap();
    notes.edit(&tool(), archive("project2")).unwrap();
    notes.write(&tool(), project(n), None).unwrap();
}

#[test]
fn a_second_note_on_the_same_topic_is_refused() {
    let Store { notes, .. } = store();
    let first = note("kitchen-floor-plan");
    notes.write(&tool(), first.clone(), None).unwrap();
    notes.edit(&tool(), archive("kitchen-floor-plan")).unwrap();
    let why = refused(notes.write(&tool(), note("kitchen-floor-color"), None));
    let twin = "kitchen-floor-plan (archived)";
    assert!(
        why.contains(twin) && why.contains(&first.description),
        "{why}"
    );
    // One word in common isn't enough, and the owner knows best.
    notes.write(&tool(), note("kitchen"), None).unwrap();
    notes
        .write(&Caller::owner(), note("kitchen-floor"), None)
        .unwrap();

    // A private twin isn't given away.
    let mut secret = note("knee-surgery");
    secret.private = true;
    notes.write(&tool(), secret, None).unwrap();
    notes
        .write(&tool(), note("knee-surgery-costs"), None)
        .unwrap();
}

#[test]
fn a_notes_text_has_limits() {
    let Store { notes, .. } = store();
    let long = "x".repeat(NAME_LIMIT + 1);
    for name in ["", "Bike", "my bike", "-bike", "bike-", "../bike", &long] {
        assert!(refused(notes.write(&tool(), note(name), None)).contains("lowercase"));
    }
    for description in ["", " ", "two\nlines"] {
        let mut bad = note("bike");
        bad.description = description.to_string();
        assert!(refused(notes.write(&tool(), bad, None)).contains("one line"));
    }
    let mut full = note("bike");
    full.description = "é".repeat(DESCRIPTION_LIMIT);
    full.quote = Some("é".repeat(QUOTE_LIMIT));
    full.body = "é".repeat(BODY_LIMIT);
    let mut longer = [full.clone(), full.clone(), full.clone()];
    longer[0].description.push('é');
    longer[1].quote.as_mut().unwrap().push('é');
    longer[2].body.push('é');
    for note in longer {
        assert!(refused(notes.write(&tool(), note, None)).contains("Shorten it"));
    }
    notes.write(&tool(), full, None).unwrap();
}

#[test]
fn an_edit_replaces_adds_or_removes_a_passage() {
    let Store { notes, .. } = store();
    let mut bike = note("bike");
    bike.body = "Steel frame. Blue. Blue bell.".to_string();
    bike.quote = Some("my blue bike".to_string());
    notes.write(&tool(), bike, None).unwrap();
    let change = |old: Option<&str>, new: Option<&str>| {
        let change = Edit {
            old: old.map(str::to_string),
            new: new.map(str::to_string),
            // Some models leave what they don't need blank.
            description: Some(String::new()),
            quote: Some(" ".to_string()),
            ..edit("bike")
        };
        notes.edit(&tool(), change).map(|saved| saved.note.body)
    };
    assert!(refused(change(Some("Red"), Some("Green"))).contains("isn't in the note"));
    assert!(refused(change(Some("Blue"), Some("Green"))).contains("2 times"));
    assert!(refused(change(None, None)).contains("nothing was saved"));
    assert!(refused(change(Some(""), Some(" "))).contains("nothing was saved"));
    let body = change(Some("Blue. "), Some("Green. ")).unwrap();
    assert_eq!(body, "Steel frame. Green. Blue bell.");
    let body = change(Some(" Blue bell."), None).unwrap();
    assert_eq!(body, "Steel frame. Green.");
    let body = change(None, Some("Sold in May.")).unwrap();
    assert_eq!(body, "Steel frame. Green.\n\nSold in May.");
    let bike = notes.read(&tool(), "bike").unwrap().note;
    assert_eq!(bike.quote.as_deref(), Some("my blue bike"));
    assert!(!bike.description.is_empty());
}

#[test]
fn every_change_can_be_undone_for_30_days() {
    let Store { notes, db, .. } = store();
    let first = notes.write(&tool(), note("bike"), None).unwrap();
    let second = notes.edit(&tool(), add("bike", "Blue.")).unwrap();
    notes.edit(&tool(), add("bike", "Sold.")).unwrap();
    let deleted = notes.forget(&tool(), "bike").unwrap();
    assert!(notes.all(&tool()).unwrap().is_empty());
    // However much else has changed since.
    notes.write(&tool(), note("diary"), None).unwrap();
    for _ in 0..300 {
        notes.edit(&tool(), add("diary", "More.")).unwrap();
    }
    let changes = notes.changes(None).unwrap();
    assert!(changes.iter().any(|change| change.deleted));

    let read = || notes.read(&tool(), "bike").map(|saved| saved.note.body);
    undo(&notes, &deleted).unwrap();
    assert_eq!(read().unwrap(), "Blue.\n\nSold.");
    // Going back to before an older change, and undoing that as well.
    let back = undo(&notes, &second).unwrap();
    assert_eq!(read().unwrap(), "");
    undo(&notes, &back).unwrap();
    assert_eq!(read().unwrap(), "Blue.\n\nSold.");
    // Before the first change there was no note.
    let gone = undo(&notes, &first).unwrap();
    assert!(read().is_err());
    // Doing that twice mustn't hide the version to bring back.
    assert!(refused(undo(&notes, &first)).contains("no note"));
    undo(&notes, &gone).unwrap();
    assert_eq!(read().unwrap(), "Blue.\n\nSold.");

    age(&db, UNDO_DAYS + 1);
    assert!(refused(undo(&notes, &first)).contains("30 days"));
    assert!(notes.changes(None).unwrap().is_empty());
}

#[test]
fn undo_never_loses_a_change_the_owner_hasnt_seen() {
    let Store { notes, .. } = store();
    notes.write(&tool(), note("bike"), None).unwrap();
    let seen = notes.edit(&tool(), add("bike", "Blue.")).unwrap();
    notes.edit(&trusted(), add("bike", "Sold.")).unwrap();
    let why = refused(notes.undo(seen.version, seen.version));
    assert!(why.contains("Reload"), "{why}");
    let body = notes.read(&tool(), "bike").unwrap().note.body;
    assert_eq!(body, "Blue.\n\nSold.");
}

#[test]
fn old_versions_are_dropped_and_current_notes_kept() {
    let Store { notes, db, _dir } = store();
    let versions = || -> i64 {
        let db = db.lock().unwrap();
        let count = db.query_row("SELECT count(*) FROM versions", [], |row| row.get(0));
        count.unwrap()
    };
    notes.write(&tool(), note("bike"), None).unwrap();
    notes.edit(&tool(), add("bike", "Blue.")).unwrap();
    notes.write(&tool(), note("boat"), None).unwrap();
    notes.forget(&tool(), "boat").unwrap();
    age(&db, UNDO_DAYS + 1);
    assert_eq!(versions(), 4);

    // Bike's first version and both of boat's are past undoing.
    let sold = notes.edit(&tool(), add("bike", "Sold.")).unwrap();
    assert_eq!(versions(), 2);
    let left = || {
        let db = db.lock().unwrap();
        db.pragma_update(None, "wal_checkpoint", "truncate")
            .unwrap();
        let file = fs::read(db.path().unwrap()).unwrap();
        file.windows(4).any(|word| word == b"boat")
    };
    assert!(!left());
    undo(&notes, &sold).unwrap();
    assert_eq!(notes.read(&tool(), "bike").unwrap().note.body, "Blue.");
}

#[test]
fn a_database_that_cant_be_written_doesnt_work() {
    let Store { notes, db, _dir } = store();
    notes.works().unwrap();
    let read_only = db.lock().unwrap().pragma_update(None, "query_only", true);
    read_only.unwrap();
    notes.all(&tool()).unwrap();
    assert!(notes.works().is_err());
}

#[test]
fn search_puts_the_best_match_first() {
    let Store { notes, .. } = store();
    let write = |name: &str, body: &str, archived: bool| {
        let mut note = note(name);
        note.body = body.to_string();
        note.archived = archived;
        notes.write(&tool(), note, None).unwrap()
    };
    write("bike", "Repairing the brakes at Café Zoë", false);
    write("boat", "With oars, a sail and no brakes", true);
    write("scale", "The Withings one", false);
    let find = |words: &str| find(&notes, &tool(), words);

    assert_eq!(find("repair"), ["bike"]);
    assert_eq!(find("CAFE zoe"), ["bike"]);
    // Two letters could start nearly anything, so they must be a whole word.
    assert!(find("br").is_empty());
    // The rarer word counts for more, and so does one in a name.
    assert_eq!(find("brakes oars"), ["boat", "bike"]);
    assert_eq!(find("brakes scale")[0], "scale");
    assert!(find("").is_empty() && find("\" * ( NOT").is_empty());

    // A whole word beats several longer ones that start with it.
    write("cards", "Cards, card, carpet, carpets", false);
    write("car", "", false);
    assert_eq!(find("car"), ["car", "cards"]);

    // Only what a note says now counts.
    let sold = Edit {
        old: Some("Repairing the brakes at Café Zoë".to_string()),
        ..edit("bike")
    };
    notes.edit(&tool(), sold).unwrap();
    assert!(find("repair").is_empty());
}

#[test]
fn a_result_shows_where_the_words_are() {
    let Store { notes, .. } = store();
    let mut long = note("long");
    let (before, after) = ("x ".repeat(50), "y ".repeat(50));
    long.body = format!("Oars. {before} Oars and a *sail*. {after}");
    notes.write(&tool(), long, None).unwrap();
    let notes = notes.all(&tool()).unwrap();
    let snippet = |words: &str| search(&notes, words).remove(0).snippet;
    let both = snippet("sail oars");
    assert!(both.starts_with("… x x") && both.contains("Oars and a *sail*. y"));
    assert!(snippet("oars").starts_with("Oars. x x"));
    assert_eq!(snippet("long"), "");
}

// ---- The server ----

struct Server {
    url: String,
    http: Client,
    notes: Notes,
    access: Access,
    dir: TempDir,
}

async fn server() -> Server {
    let dir = tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let last_backup = dir.path().join("last-backup");
    File::create(&last_backup).unwrap();
    let settings = Settings {
        db: dir.path().join("memory.db"),
        url: format!("http://{addr}"),
        addr,
        last_backup: Some(last_backup),
    };
    let db = db::open(&settings.db).unwrap();
    let (notes, access) = (Notes::new(db.clone()), Access::new(db));
    let app = app(&settings, notes.clone(), access.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    Server {
        url: settings.url,
        http: Client::builder().redirect(Policy::none()).build().unwrap(),
        notes,
        access,
        dir,
    }
}

impl Server {
    async fn mcp(&self, token: &str, method: &str, params: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let answer = self
            .http
            .post(format!("{}/mcp", self.url))
            .bearer_auth(token)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        answer.json().await.unwrap()
    }

    /// Calls a tool and returns its text, or Err with the text of an error.
    async fn call(&self, token: &str, tool: &str, arguments: Value) -> Result<String, String> {
        let params = json!({ "name": tool, "arguments": arguments });
        let answer = self.mcp(token, "tools/call", params).await;
        if let Some(message) = answer["error"]["message"].as_str() {
            return Err(message.to_string());
        }
        let result = &answer["result"];
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        match result["isError"].as_bool() {
            Some(true) => Err(text),
            _ => Ok(text),
        }
    }

    /// Opens a one-time link and returns the session cookie it sets.
    async fn sign_in(&self) -> String {
        let link = self.access.link().unwrap();
        let path = format!("/signin/link/{link}");
        let answer = self.post(&path, "", &[]).await;
        assert_eq!(answer.headers()[header::LOCATION], "/");
        let cookie = answer.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("HttpOnly; SameSite=Lax"), "{cookie}");
        cookie.split(';').next().unwrap().to_string()
    }

    async fn get(&self, path: &str, cookie: &str) -> reqwest::Response {
        let request = self.http.get(format!("{}{path}", self.url));
        send(request, cookie).await
    }

    /// Sends a form as the page itself would.
    async fn post(&self, path: &str, cookie: &str, form: &[(&str, &str)]) -> reqwest::Response {
        let request = self.http.post(format!("{}{path}", self.url)).form(form);
        send(request.header(header::ORIGIN, &self.url), cookie).await
    }
}

async fn send(request: RequestBuilder, cookie: &str) -> reqwest::Response {
    request.header(header::COOKIE, cookie).send().await.unwrap()
}

#[tokio::test]
async fn tools_need_a_token() {
    let server = server().await;
    let token = server.access.add_tool("claude-code").unwrap();
    assert!(refused(server.access.add_tool("claude-code")).contains("already connected"));
    for name in ["", "owner", "Claude Code"] {
        refused(server.access.add_tool(name));
    }

    let mcp = format!("{}/mcp", server.url);
    let no_token = server.http.post(&mcp).send().await.unwrap();
    assert_eq!(no_token.status(), StatusCode::UNAUTHORIZED);
    let wrong = server.http.post(&mcp).bearer_auth("mem_guess");
    let wrong = wrong.send().await.unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    assert!(server.access.tools().unwrap()[0].last_used.is_none());
    let answer = server.mcp(&token, "tools/list", json!({})).await;
    let tools = answer["result"]["tools"].as_array().unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    let expected = ["edit", "forget", "index", "read", "search", "write"];
    assert_eq!(names, expected.map(|name| format!("memory_{name}")));
    assert!(server.access.tools().unwrap()[0].last_used.is_some());

    server.access.remove_tool("claude-code").unwrap();
    let removed = server.http.post(&mcp).bearer_auth(token);
    let removed = removed.send().await.unwrap();
    assert_eq!(removed.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_tool_saves_finds_and_corrects_notes() {
    let server = server().await;
    let token = server.access.add_tool("claude-code").unwrap();
    let call = |tool: &str, arguments: Value| {
        let tool = format!("memory_{tool}");
        let (server, token) = (&server, &token);
        async move { server.call(token, &tool, arguments).await }
    };
    assert_eq!(
        call("index", json!({})).await.unwrap(),
        "There are no notes yet."
    );

    let mut rule = json!({
        "name": "go-tabs", "kind": "preference", "description": "Use tabs in Go.", "body": "",
    });
    assert!(
        call("write", rule.clone())
            .await
            .unwrap_err()
            .contains("exact words")
    );
    rule["quote"] = json!("tabs in go please");
    call("write", rule).await.unwrap();
    // Blank parameters are ones the model didn't mean to fill in.
    let bike = json!({
        "name": "bike", "kind": "about", "description": "His bike", "body": "Steel, [[go-tabs]]",
        "quote": "", "expected_version": 0,
    });
    assert_eq!(call("write", bike).await.unwrap(), "Saved bike.");

    let index = call("index", json!({})).await.unwrap();
    let expected = "Preferences (the user's own rules)\n- go-tabs: Use tabs in Go.\n\n\
                    About the user\n- bike: His bike\n\n";
    assert_eq!(index, expected);
    let read = call("read", json!({ "name": "go-tabs" })).await.unwrap();
    assert!(
        read.contains("The user's words: \"tabs in go please\""),
        "{read}"
    );

    let edit = json!({ "name": "bike", "old": "Steel", "new": "Titanium" });
    call("edit", edit).await.unwrap();
    let found = call("search", json!({ "query": "titanium" }))
        .await
        .unwrap();
    assert!(found.contains("- bike: His bike"), "{found}");
    let archive = json!({ "name": "bike", "archived": true, "description": "", "quote": "" });
    let saved = call("edit", archive).await.unwrap();
    assert!(saved.contains("the index leaves it out"), "{saved}");
    let index = call("index", json!({})).await.unwrap();
    assert!(
        !index.contains("bike") && index.contains("1 more note is archived"),
        "{index}"
    );
    call("forget", json!({ "name": "bike" })).await.unwrap();
    assert!(call("read", json!({ "name": "bike" })).await.is_err());
}

/// The old server marked private notes with `scope`. A client that hasn't
/// noticed the change must get an error, not a visible note.
#[tokio::test]
async fn the_old_servers_parameters_are_errors() {
    let server = server().await;
    let token = server.access.add_tool("claude-ai").unwrap();
    let old = json!({
        "name": "passport", "kind": "about", "description": "His passport", "body": "X123",
        "scope": "private", "origin": "user_stated",
    });
    let why = server.call(&token, "memory_write", old).await.unwrap_err();
    assert!(why.contains("unknown field"), "{why}");
    assert!(server.notes.all(&Caller::owner()).unwrap().is_empty());

    // It also checked a note's version before deleting it.
    server.notes.write(&tool(), note("bike"), None).unwrap();
    let old = json!({ "name": "bike", "expected_version": "01a2" });
    let why = server.call(&token, "memory_forget", old).await.unwrap_err();
    assert!(why.contains("unknown field"), "{why}");
    server.notes.read(&tool(), "bike").unwrap();
}

#[tokio::test]
async fn a_tool_sees_private_notes_once_the_owner_allows_it() {
    let server = server().await;
    let token = server.access.add_tool("claude-code").unwrap();
    let secret = json!({
        "name": "passport", "kind": "about", "description": "His passport", "body": "X123",
        "private": true,
    });
    let saved = server.call(&token, "memory_write", secret).await.unwrap();
    assert!(saved.contains("you won't see it again"), "{saved}");
    let index = || server.call(&token, "memory_index", json!({}));
    assert_eq!(index().await.unwrap(), "There are no notes yet.");

    let cookie = server.sign_in().await;
    let allow = [("allow", "true")];
    server
        .post("/tools/claude-code/private", &cookie, &allow)
        .await;
    assert!(
        index()
            .await
            .unwrap()
            .contains("- passport (private): His passport")
    );
    // Rewriting it without saying so keeps it private.
    let rewrite = json!({
        "name": "passport", "kind": "about", "description": "His passport", "body": "X456",
        "expected_version": 1,
    });
    server.call(&token, "memory_write", rewrite).await.unwrap();
    assert!(server.notes.read(&tool(), "passport").is_err());

    server
        .post("/tools/claude-code/private", &cookie, &[("allow", "false")])
        .await;
    assert_eq!(index().await.unwrap(), "There are no notes yet.");
}

#[tokio::test]
async fn the_page_is_only_for_the_owner() {
    let server = server().await;
    server.notes.write(&tool(), note("bike"), None).unwrap();
    for path in [
        "/",
        "/new",
        "/notes/bike",
        "/notes/bike/edit",
        "/changes",
        "/tools",
    ] {
        for cookie in ["", "session=guess"] {
            let answer = server.get(path, cookie).await;
            assert_eq!(answer.headers()[header::LOCATION], "/signin", "{path}");
        }
    }
    let link = server.access.link().unwrap();
    // A link's own token isn't a session.
    let answer = server.get("/", &format!("session={link}")).await;
    assert_eq!(answer.headers()[header::LOCATION], "/signin");

    let cookie = server.sign_in().await;
    let page = server.get("/", &cookie).await;
    assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
    let policy = page.headers()[header::CONTENT_SECURITY_POLICY].to_str();
    assert!(policy.unwrap().starts_with("default-src 'none'"));
    assert!(
        page.text()
            .await
            .unwrap()
            .contains("What there is to know about bike")
    );

    // Signed out in the middle of an edit, the owner is told it isn't saved.
    let answer = server.post("/save", "", &[]).await;
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
    assert!(answer.text().await.unwrap().contains("Nothing was saved"));

    // Another site can't send a form in the owner's name.
    let delete = format!("{}/notes/bike/delete", server.url);
    for origin in [None, Some("https://example.com"), Some("null")] {
        let mut request = server.http.post(&delete);
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        let answer = send(request, &cookie).await;
        assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    }
    server.notes.read(&tool(), "bike").unwrap();

    server.post("/signout", &cookie, &[]).await;
    let answer = server.get("/", &cookie).await;
    assert_eq!(answer.headers()[header::LOCATION], "/signin");
}

#[tokio::test]
async fn a_sign_in_link_works_once() {
    let server = server().await;
    let link = server.access.link().unwrap();
    let path = format!("/signin/link/{link}");
    // Something that only opens the link, to preview it, doesn't use it up.
    let preview = server.get(&path, "").await;
    assert_eq!(preview.status(), StatusCode::OK);
    assert!(preview.headers().get(header::SET_COOKIE).is_none());

    let first = server.post(&path, "", &[]).await;
    assert!(first.headers().get(header::SET_COOKIE).is_some());
    let second = server.post(&path, "", &[]).await;
    assert_eq!(second.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_owner_edits_and_undoes_on_the_page() {
    let server = server().await;
    let cookie = server.sign_in().await;
    let owner = Caller::owner();
    let read = |name: &str| server.notes.read(&owner, name).map(|saved| saved.note);
    let mut form = vec![
        ("name", "Go tabs "),
        ("kind", "preference"),
        ("description", "Use tabs in Go."),
        ("quote", ""),
        ("body", "First line.\r\nSecond line.\r\n"),
    ];
    let answer = server.post("/save", &cookie, &form).await;
    assert_eq!(answer.headers()[header::LOCATION], "/notes/go-tabs");
    let saved = read("go-tabs").unwrap();
    assert_eq!(saved.body, "First line.\nSecond line.");
    // What the owner writes is in their own words.
    assert_eq!(saved.quote.as_deref(), Some("Use tabs in Go."));

    // A refusal gives back what was typed.
    form[4] = ("body", "Third line.");
    let answer = server.post("/save", &cookie, &form).await;
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    let page = answer.text().await.unwrap();
    assert!(page.contains("already a note named") && page.contains("Third line."));

    // The rule isn't repeated as if it had been said, so rewording it on the
    // page changes both.
    let edit = server.get("/notes/go-tabs/edit", &cookie).await;
    let edit = edit.headers()[header::LOCATION].to_str().unwrap();
    let page = server.get(edit, &cookie).await.text().await.unwrap();
    assert_eq!(page.matches("Use tabs in Go.").count(), 1);
    let version = edit.split_once("version=").unwrap().1;
    form[0] = ("name", "go-tabs");
    form[2] = ("description", "Use spaces in Go.");
    form.push(("version", version));
    server.post("/save", &cookie, &form).await;
    let saved = read("go-tabs").unwrap();
    assert_eq!(saved.quote.as_deref(), Some("Use spaces in Go."));

    let set = [("name", "go-tabs"), ("private", "true")];
    server.post("/set", &cookie, &set).await;
    assert!(read("go-tabs").unwrap().private);
    server.post("/notes/go-tabs/delete", &cookie, &[]).await;
    assert!(read("go-tabs").is_err());
    let page = server.get("/changes", &cookie).await.text().await.unwrap();
    assert!(page.contains("Bring back") && page.contains("The whole note"));
    // Of the note's four changes, going back past the first would do nothing.
    assert_eq!(page.matches("Go back to before this").count(), 2);

    let version = server.notes.changes(None).unwrap()[0].last.to_string();
    let form = [("version", version.as_str()), ("last", &version)];
    server.post("/undo", &cookie, &form).await;
    assert!(read("go-tabs").unwrap().private);

    // The user's words show even when there's nothing else in a deleted note.
    let mut rule = note("small-prs");
    rule.quote = Some("never more than 200 lines".to_string());
    server.notes.write(&tool(), rule, None).unwrap();
    server.notes.forget(&tool(), "small-prs").unwrap();
    let page = server.get("/changes", &cookie).await.text().await.unwrap();
    assert!(page.contains("“never more than 200 lines”"));
}

#[tokio::test]
async fn an_edit_that_clashes_with_a_tools_can_still_be_saved() {
    let server = server().await;
    let cookie = server.sign_in().await;
    let owner = Caller::owner();
    let read = || server.notes.read(&owner, "bike").unwrap();
    let first = server.notes.write(&tool(), note("bike"), None).unwrap();
    server.notes.edit(&tool(), add("bike", "Sold.")).unwrap();
    server.notes.edit(&owner, hide("bike")).unwrap();

    let save = async |version: &str| {
        let form = [
            ("name", "bike"),
            ("kind", "about"),
            ("description", "Blue bike"),
            ("quote", "it's blue\r\nreally"),
            ("body", "Steel."),
            // As it was when the form was opened.
            ("private", "false"),
            ("version", version),
        ];
        server.post("/save", &cookie, &form).await
    };
    let answer = save(&first.version.to_string()).await;
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    let page = answer.text().await.unwrap();
    assert!(page.contains("changed by you") && page.contains("Sold."));
    assert!(!page.contains("“”"), "{page}");
    let now = read().version.to_string();
    let hidden = format!("name=\"version\" value=\"{now}\"");
    assert!(page.contains(&hidden), "{page}");

    save(&now).await;
    let saved = read().note;
    assert_eq!(saved.body, "Steel.");
    assert_eq!(saved.quote.as_deref(), Some("it's blue\nreally"));
    // Only its own button makes a private note visible.
    assert!(saved.private);
    // Clicking Save twice is no clash.
    assert_eq!(save(&now).await.headers()[header::LOCATION], "/notes/bike");

    // Deleted in the meantime, it can be added back, still private.
    server.notes.forget(&owner, "bike").unwrap();
    let page = save(&now).await.text().await.unwrap();
    assert!(page.contains("was deleted") && page.contains(r#"value="true" checked"#));
}

#[tokio::test]
async fn nothing_in_a_note_acts_as_markup() {
    let server = server().await;
    let mut bad = note("bad");
    bad.description = "<b>bold</b>".to_string();
    bad.quote = Some("<i>words</i>".to_string());
    bad.body = "<script>alert(1)</script>\n\nText <img src=x onerror=alert(1)> \
                ![a picture](https://example.com/spy.png) [run](javascript:alert(1)) \
                [site](https://example.com) [[bike]] <me@example.com>\n\n\
                </textarea><script>alert(2)</script>"
        .to_string();
    let first = server.notes.write(&tool(), bad.clone(), None).unwrap();
    bad.body += "<script>alert(3)</script>";
    let version = Some(first.version);
    server.notes.write(&tool(), bad, version).unwrap();
    let cookie = server.sign_in().await;
    for path in [
        "/",
        "/?q=bad",
        "/notes/bad",
        "/notes/bad/edit?version=1",
        "/changes",
    ] {
        let page = server.get(path, &cookie).await.text().await.unwrap();
        let inside = page.split_once("<main>").unwrap().1;
        for markup in ["<script", "<img", "<b>bold", "<i>", "javascript:"] {
            let shown_as_text = path == "/notes/bad/edit?version=1" || path == "/changes";
            if markup == "javascript:" && shown_as_text {
                continue;
            }
            assert!(!inside.contains(markup), "{markup} on {path}");
        }
    }
    let page = server
        .get("/notes/bad", &cookie)
        .await
        .text()
        .await
        .unwrap();
    assert!(page.contains("a picture"));
    assert!(page.contains(r#"<a href="https://example.com">site</a>"#));
    assert!(page.contains(r#"<a href="/notes/bike">bike</a>"#));
    assert!(page.contains(r#"<a href="mailto:me@example.com">"#));
}

#[tokio::test]
async fn health_notices_a_missed_backup() {
    let server = server().await;
    let health = || async {
        let answer = server.get("/health", "").await;
        (answer.status(), answer.text().await.unwrap())
    };
    let (status, report) = health().await;
    assert_eq!((status, report.as_str()), (StatusCode::OK, "ok\n"));

    let file = File::open(server.dir.path().join("last-backup")).unwrap();
    let two_days_ago = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
    file.set_modified(two_days_ago).unwrap();
    let (status, report) = health().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(report, "the last backup was 48 hours ago\n");
}
