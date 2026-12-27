//! The page where the notes' owner reads, corrects and undoes them.

use axum::{
    Form, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{Next, from_fn, from_fn_with_state},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use maud::{DOCTYPE, Html, html};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd, html::push_html};
use serde::Deserialize;
use similar::{ChangeTag, TextDiff};

use crate::{
    access::{Access, LINK_MINUTES, SESSION_DAYS},
    google::Google,
    notes::{
        Caller, Change, Edit, Error, INDEX_LIMIT, Kind, Note, Notes, OWNER, Saved, UNDO_DAYS,
        index_size, refuse, tidy,
    },
    search::search,
};

/// The cookie that keeps a browser signed in.
const SESSION: &str = "session";
/// The cookie that waits while the browser is at Google.
const TRIP: &str = "signin";

#[derive(Clone)]
pub struct Page {
    pub notes: Notes,
    pub access: Access,
    pub google: Option<Google>,
    /// The page's own address, like `https://memory.example.com`.
    pub url: String,
}

pub fn router(page: Page) -> Router {
    let owner_only = from_fn_with_state(page.clone(), owner_only);
    Router::new()
        .route("/", get(list))
        .route("/new", get(new))
        .route("/save", post(save))
        .route("/set", post(set))
        .route("/undo", post(undo))
        .route("/notes/{name}", get(show))
        .route("/notes/{name}/edit", get(edit))
        .route("/notes/{name}/delete", post(delete))
        .route("/changes", get(changes))
        .route("/tools", get(tools).post(add_tool))
        .route("/tools/{name}/private", post(set_private))
        .route("/tools/{name}/remove", post(remove_tool))
        .route("/signout", post(sign_out))
        .route_layer(owner_only)
        .route("/signin", get(sign_in))
        .route("/signin/google", get(to_google))
        .route("/signin/callback", get(from_google))
        .route("/signin/link/{token}", get(show_link).post(open_link))
        .route("/page.css", get(css))
        .route("/page.js", get(js))
        .layer(from_fn(headers))
        .with_state(page)
}

type Answer<T = Html> = Result<T, Error>;

/// What the page shows when a request fails.
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, why) = match self {
            Error::Refused(why) => (StatusCode::BAD_REQUEST, why),
            Error::Broken(e) => {
                tracing::error!("{e}");
                let why = "Something went wrong on the server. Nothing was changed.".to_string();
                (StatusCode::INTERNAL_SERVER_ERROR, why)
            }
        };
        let content = html! {
            h1 { "That didn't work" }
            p { (why) }
            p { a href="/" { "Back to the notes" } }
        };
        (status, shell("That didn't work", None, content)).into_response()
    }
}

// ---- Who may see what ----

async fn owner_only(State(page): State<Page>, request: Request, next: Next) -> Answer<Response> {
    let headers = request.headers();
    let signed_in = match cookie(headers, SESSION) {
        Some(token) => page.access.signed_in(token)?,
        None => false,
    };
    let sent = !request.method().is_safe();
    if !signed_in && sent {
        let content = html! {
            h1 { "You're signed out" }
            p {
                "Nothing was saved. " a href="/signin" target="_blank" { "Sign in in another tab" }
                ", then reload this page to send it again."
            }
        };
        let page = shell("You're signed out", None, content);
        return Ok((StatusCode::UNAUTHORIZED, page).into_response());
    }
    if !signed_in {
        return Ok(Redirect::to("/signin").into_response());
    }
    // A browser says which site a form was on, so another site can't send one
    // in the owner's name.
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if sent && origin != Some(page.url.as_str()) {
        refuse!("Open the page at {} to make changes.", page.url);
    }
    Ok(next.run(request).await)
}

/// The page loads nothing from other sites, runs no script but its own, can't
/// be put in a frame, and isn't kept by the browser.
async fn headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let policy = "default-src 'none'; style-src 'self'; script-src 'self'; form-action 'self'; \
                  base-uri 'none'; frame-ancestors 'none'";
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, policy),
        (header::REFERRER_POLICY, "same-origin"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn sign_in(State(page): State<Page>) -> Html {
    let content = html! {
        h1 { "Memory" }
        @if page.google.is_some() {
            p { a.button href="/signin/google" { "Sign in with Google" } }
        } @else {
            p { "Run " code { "deploy/link.sh" } " to get a link that signs you in." }
        }
    };
    shell("Sign in", None, content)
}

async fn to_google(State(page): State<Page>) -> Answer<Response> {
    let Some(google) = &page.google else {
        return Ok(Redirect::to("/signin").into_response());
    };
    let trip = google.start();
    let value = format!("{}.{}", trip.state, trip.verifier);
    let cookie = page.cookie(TRIP, &value, LINK_MINUTES * 60);
    let answer = ([(header::SET_COOKIE, cookie)], Redirect::to(&trip.url));
    Ok(answer.into_response())
}

#[derive(Deserialize)]
struct Returned {
    #[serde(default)]
    state: String,
    #[serde(default)]
    code: String,
}

async fn from_google(
    State(page): State<Page>,
    Query(returned): Query<Returned>,
    headers: HeaderMap,
) -> Answer<Response> {
    let trip = cookie(&headers, TRIP)
        .and_then(|trip| trip.split_once('.'))
        .filter(|(state, _)| *state == returned.state);
    let (Some(google), Some((_, verifier))) = (&page.google, trip) else {
        return Ok(Redirect::to("/signin").into_response());
    };
    if let Err(e) = google.finish(&returned.code, verifier).await {
        tracing::warn!("sign-in refused: {e:#}");
        refuse!("Google didn't confirm that you own these notes.");
    }
    page.let_in()
}

/// Opening a link only shows a button. Messaging apps open the links people
/// send to preview them, and that would use this one up.
async fn show_link() -> Html {
    let content = html! {
        h1 { "Memory" }
        form method="post" { button.main { "Sign in on this browser" } }
    };
    shell("Sign in", None, content)
}

async fn open_link(State(page): State<Page>, Path(token): Path<String>) -> Answer<Response> {
    if !page.access.open_link(&token)? {
        refuse!(
            "That link was already used, or is more than {LINK_MINUTES} minutes old. Get a new \
             one the same way."
        );
    }
    page.let_in()
}

async fn sign_out(State(page): State<Page>, headers: HeaderMap) -> Answer<Response> {
    if let Some(token) = cookie(&headers, SESSION) {
        page.access.sign_out(token)?;
    }
    let cookie = page.cookie(SESSION, "", 0);
    let answer = ([(header::SET_COOKIE, cookie)], Redirect::to("/signin"));
    Ok(answer.into_response())
}

impl Page {
    /// Signs this browser in and shows it the notes.
    fn let_in(&self) -> Answer<Response> {
        let token = self.access.sign_in()?;
        let cookie = self.cookie(SESSION, &token, SESSION_DAYS * 24 * 60 * 60);
        let answer = ([(header::SET_COOKIE, cookie)], Redirect::to("/"));
        Ok(answer.into_response())
    }

    fn cookie(&self, name: &str, value: &str, seconds: i64) -> String {
        let secure = if self.url.starts_with("https:") {
            "; Secure"
        } else {
            ""
        };
        format!("{name}={value}; Path=/; Max-Age={seconds}; HttpOnly; SameSite=Lax{secure}")
    }
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split("; "))
        .filter_map(|cookie| cookie.split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

// ---- Notes ----

#[derive(Deserialize)]
struct Find {
    #[serde(default)]
    q: String,
}

async fn list(State(page): State<Page>, Query(find): Query<Find>) -> Answer {
    let notes = page.notes.all(&Caller::owner())?;
    let search_form = html! {
        form.search action="/" {
            input type="search" name="q" value=(find.q) placeholder="Search notes" aria-label="Search notes";
            a.button href="/new" { "New note" }
        }
    };
    if !find.q.trim().is_empty() {
        let hits = search(&notes, &find.q);
        let content = html! {
            (search_form)
            h2 { "Results for “" (find.q) "”" }
            @if hits.is_empty() { p { "No notes have any of those words." } }
            ul.list {
                @for hit in &hits {
                    li {
                        (heading(hit.note))
                        p { (hit.note.description) }
                        p.snippet { (hit.snippet) }
                    }
                }
            }
        };
        return Ok(shell("Search", Some("notes"), content));
    }

    let used = index_size(&notes);
    let (archived, current): (Vec<&Saved>, Vec<&Saved>) =
        notes.iter().partition(|saved| saved.note.archived);
    let content = html! {
        (search_form)
        @for kind in Kind::ALL {
            @let notes: Vec<_> = current.iter().copied().filter(|saved| saved.note.kind == kind).collect();
            (group(title(kind), &notes))
        }
        (group("Archived", &archived))
        @if notes.is_empty() { p { "There are no notes yet." } }
        p.aside {
            "Tools read the lines above at the start of a task, without the archived ones. They \
             take up " (used) " of " (INDEX_LIMIT) " characters."
        }
    };
    Ok(shell("Memory", Some("notes"), content))
}

fn title(kind: Kind) -> &'static str {
    match kind {
        Kind::Preference => "Preferences",
        Kind::About => "About you",
        Kind::Project => "Projects",
    }
}

fn group(title: &str, notes: &[&Saved]) -> Html {
    html! {
        @if !notes.is_empty() {
            h2 { (title) span.count { (notes.len()) } }
            ul.list {
                @for saved in notes {
                    li {
                        (heading(&saved.note))
                        p { (saved.note.description) }
                        @if saved.note.kind == Kind::Preference { (quote(&saved.note)) }
                    }
                }
            }
        }
    }
}

fn heading(note: &Note) -> Html {
    html! {
        a.name href={ "/notes/" (note.name) } { (note.name) }
        @if note.private { span.tag.private { "Private" } }
        @if note.archived { span.tag { "Archived" } }
    }
}

fn quote(note: &Note) -> Html {
    html! {
        @if let Some(quote) = own_words(note) { blockquote { "“" (quote) "”" } }
    }
}

/// What the owner said, unless it's only the rule itself, written on the page.
fn own_words(note: &Note) -> Option<&str> {
    let quote = note.quote.as_deref();
    quote.filter(|quote| *quote != note.description)
}

async fn show(State(page): State<Page>, Path(name): Path<String>) -> Answer {
    let saved = page.notes.read(&Caller::owner(), &name)?;
    let changes = page.notes.changes(Some(&name))?;
    let note = &saved.note;
    let set = |field: &str, on: bool, label: &str| {
        html! {
            form method="post" action="/set" {
                input type="hidden" name="name" value=(name);
                button name=(field) value=(!on) { (label) }
            }
        }
    };
    let archive = if note.archived {
        "Unarchive"
    } else {
        "Archive"
    };
    let private = if note.private {
        "Make visible to every tool"
    } else {
        "Make private"
    };
    let content = html! {
        article {
            h1 {
                (note.name)
                @if note.private { span.tag.private { "Private" } }
                @if note.archived { span.tag { "Archived" } }
            }
            p.description { (note.description) }
            (quote(note))
            (markdown(&note.body))
        }
        p.aside { (title(note.kind)) ", saved " (ago(saved.at)) " by " (who(&saved.by)) }
        div.actions {
            a.button href={ "/notes/" (name) "/edit" } { "Edit" }
            (set("archived", note.archived, archive))
            (set("private", note.private, private))
            form method="post" action={ "/notes/" (name) "/delete" } { button { "Delete" } }
        }
        @if !changes.is_empty() {
            h2 { "Changes in the last " (UNDO_DAYS) " days" }
            @for change in &changes { (entry(change)) }
        }
    };
    Ok(shell(&note.name, Some("notes"), content))
}

async fn new() -> Html {
    form(&Note::default(), None, None)
}

#[derive(Deserialize)]
struct Editing {
    version: Option<i64>,
}

/// The version being edited is part of the address. A browser that goes back
/// to the form fills in what was typed, and that mustn't be taken for an edit
/// of whatever the note says by then.
async fn edit(
    State(page): State<Page>,
    Path(name): Path<String>,
    Query(editing): Query<Editing>,
) -> Answer<Response> {
    let saved = page.notes.read(&Caller::owner(), &name)?;
    if editing.version.is_none() {
        let path = format!("/notes/{name}/edit?version={}", saved.version);
        return Ok(Redirect::to(&path).into_response());
    }
    Ok(form(&saved.note, editing.version, None).into_response())
}

fn form(note: &Note, version: Option<i64>, problem: Option<Html>) -> Html {
    let heading = match version {
        Some(_) => format!("Edit {}", note.name),
        None => "New note".to_string(),
    };
    let content = html! {
        h1 { (heading) }
        @if let Some(problem) = problem { div.problem role="alert" { (problem) } }
        form.note method="post" action="/save" {
            @if let Some(version) = version {
                input type="hidden" name="version" value=(version);
                input type="hidden" name="name" value=(note.name);
                input type="hidden" name="private" value=(note.private);
            } @else {
                label {
                    "Name"
                    small { "Lowercase words joined by hyphens, like " code { "kitchen-remodel" } }
                    input name="name" value=(note.name) autocapitalize="none" required autofocus;
                }
            }
            label {
                "Kind"
                select name="kind" {
                    @for kind in Kind::ALL {
                        option value=(kind.as_str()) selected[kind == note.kind] { (title(kind)) }
                    }
                }
            }
            label {
                "In one line"
                small { "What tools see first. For a preference, the rule itself." }
                input name="description" value=(note.description) required;
            }
            // Browsers drop a newline right after the tag, so these add one to lose.
            label {
                "Your words"
                small { "What you said, exactly. For a preference you write here, leave it empty." }
                textarea name="quote" rows="2" { "\n" (own_words(note).unwrap_or_default()) }
            }
            label {
                "Note"
                small { "Markdown. Link another note as " code { "[[its-name]]" } "." }
                textarea name="body" rows="18" { "\n" (note.body) }
            }
            @if version.is_none() {
                label.check {
                    input type="checkbox" name="private" value="true" checked[note.private];
                    "Private: only the tools you allow can see it"
                }
            }
            div.actions {
                button.main { "Save" }
                @if version.is_some() {
                    a.button href={ "/notes/" (note.name) } { "Cancel" }
                } @else {
                    a.button href="/" { "Cancel" }
                }
            }
        }
    };
    shell(&heading, Some("notes"), content)
}

#[derive(Deserialize)]
struct Typed {
    name: String,
    kind: Kind,
    description: String,
    quote: String,
    body: String,
    #[serde(default)]
    private: bool,
    version: Option<i64>,
}

async fn save(State(page): State<Page>, Form(typed): Form<Typed>) -> Answer<Response> {
    let owner = Caller::owner();
    let now = match typed.version {
        Some(_) => page.notes.read(&owner, &typed.name).ok(),
        None => None,
    };
    // Browsers send line breaks as \r\n.
    let quote = typed.quote.replace("\r\n", "\n");
    let body = typed.body.replace("\r\n", "\n");
    // A preference the owner writes is in their own words already.
    let own_rule = typed.kind == Kind::Preference && quote.trim().is_empty();
    let quote = if own_rule {
        typed.description.clone()
    } else {
        quote
    };
    let private = match (&now, typed.version) {
        // An existing note is hidden, shown and archived with its own buttons.
        (Some(now), _) => now.note.private,
        // It may have been hidden before it was deleted.
        (None, Some(read)) => page.notes.hidden_since(&typed.name, read)?,
        (None, None) => typed.private,
    };
    let note = Note {
        name: slug(&typed.name),
        kind: typed.kind,
        description: typed.description,
        quote: Some(quote),
        body,
        private,
        archived: now.as_ref().is_some_and(|now| now.note.archived),
    };
    let note = tidy(note);
    let why = match page.notes.write(&owner, note.clone(), typed.version) {
        Ok(saved) => {
            let path = format!("/notes/{}", saved.note.name);
            return Ok(Redirect::to(&path).into_response());
        }
        Err(Error::Refused(why)) => why,
        Err(e) => return Err(e),
    };

    // Give back what was typed, and let a second save go ahead if all that was
    // wrong is that the note had changed.
    let (version, problem) = match (typed.version, now) {
        (Some(read), Some(now)) if now.version != read => {
            let problem = html! {
                p {
                    "This note was changed by " (who(&now.by)) " while you were editing it. Save \
                     again to replace that version. This is what would change:"
                }
                (difference(&now.note, &note))
            };
            (Some(now.version), problem)
        }
        (Some(_), None) => {
            let problem = html! {
                p { "This note was deleted while you were editing it. Save again to add it back." }
            };
            (None, problem)
        }
        (None, _) if page.notes.read(&owner, &note.name).is_ok() => {
            let path = format!("/notes/{}/edit", note.name);
            let problem = html! {
                p { "There's already a note named " a href=(path) { (note.name) } "." }
            };
            (None, problem)
        }
        (version, _) => (version, html! { p { (why) } }),
    };
    let form = form(&note, version, Some(problem));
    Ok((StatusCode::BAD_REQUEST, form).into_response())
}

async fn set(State(page): State<Page>, Form(edit): Form<Edit>) -> Answer<Redirect> {
    let saved = page.notes.edit(&Caller::owner(), edit)?;
    let path = format!("/notes/{}", saved.note.name);
    Ok(Redirect::to(&path))
}

async fn delete(State(page): State<Page>, Path(name): Path<String>) -> Answer<Redirect> {
    page.notes.forget(&Caller::owner(), &name)?;
    Ok(Redirect::to("/changes"))
}

// ---- Changes ----

async fn changes(State(page): State<Page>) -> Answer {
    let changes = page.notes.changes(None)?;
    let content = html! {
        h1 { "Changes" }
        p.aside { "What you and your tools changed in the last " (UNDO_DAYS) " days, newest first." }
        @if changes.is_empty() { p { "Nothing has changed." } }
        @for change in &changes { (entry(change)) }
    };
    Ok(shell("Changes", Some("changes"), content))
}

#[derive(Deserialize)]
struct Undo {
    version: i64,
    last: i64,
}

async fn undo(State(page): State<Page>, Form(undo): Form<Undo>) -> Answer<Redirect> {
    page.notes.undo(undo.version, undo.last)?;
    Ok(Redirect::to("/changes"))
}

fn entry(change: &Change) -> Html {
    let Saved { note, version, .. } = &change.saved;
    let verb = match (change.deleted, &change.before) {
        (true, _) => "deleted",
        (false, None) => "added",
        (false, Some(_)) => "changed",
    };
    let undo = match (*version == change.last, change.deleted) {
        (true, true) => Some("Bring back"),
        (true, false) => Some("Undo"),
        // It wasn't there before this change, and it isn't now.
        _ if change.before.is_none() && !change.exists => None,
        _ => Some("Go back to before this"),
    };
    html! {
        section.change {
            header {
                p {
                    @if change.exists { a.name href={ "/notes/" (note.name) } { (note.name) } }
                    @else { b { (note.name) } }
                    " " (verb) " by " (who(&change.saved.by)) ", " (ago(change.saved.at))
                }
                @if let Some(undo) = undo {
                    form method="post" action="/undo" {
                        input type="hidden" name="version" value=(version);
                        input type="hidden" name="last" value=(change.last);
                        button { (undo) }
                    }
                }
            }
            @if let (Some(before), false) = (&change.before, change.deleted) {
                (difference(before, note))
            } @else {
                p { (note.description) }
                (quote(note))
                @if !note.body.is_empty() {
                    details { summary { "The whole note" } (markdown(&note.body)) }
                }
            }
        }
    }
}

/// The lines that differ between two versions, with the changed words marked.
fn difference(before: &Note, after: &Note) -> Html {
    let (old, new) = (plain(before), plain(after));
    let diff = TextDiff::from_lines(old.as_str(), new.as_str());
    html! {
        div.diff {
            @for group in diff.grouped_ops(1) {
                div.hunk {
                    @for change in group.iter().flat_map(|op| diff.iter_inline_changes(op)) {
                        @let class = match change.tag() {
                            ChangeTag::Delete => "gone",
                            ChangeTag::Insert => "new",
                            ChangeTag::Equal => "same",
                        };
                        div class=(class) {
                            @for (changed, text) in change.iter_strings_lossy() {
                                @if changed { mark { (text) } } @else { (text) }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Everything a note says, as lines of text to compare.
fn plain(note: &Note) -> String {
    let private = if note.private { "Private\n" } else { "" };
    let archived = if note.archived { "Archived\n" } else { "" };
    let quote = match &note.quote {
        Some(quote) => format!("“{quote}”\n"),
        None => String::new(),
    };
    format!(
        "{}\n{private}{archived}{}\n{quote}{}\n",
        title(note.kind),
        note.description,
        note.body
    )
}

// ---- Tools ----

async fn tools(State(page): State<Page>) -> Answer {
    let tools = page.access.tools()?;
    let content = html! {
        h1 { "Tools" }
        p.aside { "The AI tools that can read and change your notes. Private notes stay hidden from a tool until you allow it." }
        @if tools.is_empty() { p { "None yet." } }
        ul.list {
            @for tool in &tools {
                li.tool {
                    div {
                        b { (tool.name) }
                        @if tool.private { span.tag.private { "Sees private notes" } }
                        p.aside {
                            @match tool.last_used {
                                Some(at) => { "Last used " (ago(at)) }
                                None => { "Never used" }
                            }
                        }
                    }
                    form method="post" action={ "/tools/" (tool.name) "/private" } {
                        button name="allow" value=(!tool.private) {
                            @if tool.private { "Hide private notes" } @else { "Allow private notes" }
                        }
                    }
                    form method="post" action={ "/tools/" (tool.name) "/remove" }
                        data-confirm={ "Disconnect " (tool.name) "? Its token stops working right away." } {
                        button { "Disconnect" }
                    }
                }
            }
        }
        h2 { "Connect a tool" }
        form.search method="post" action="/tools" {
            input name="name" placeholder="claude-code" autocapitalize="none" required aria-label="The tool's name";
            button { "Get a token" }
        }
    };
    Ok(shell("Tools", Some("tools"), content))
}

#[derive(Deserialize)]
struct NewTool {
    name: String,
}

async fn add_tool(State(page): State<Page>, Form(new): Form<NewTool>) -> Answer {
    let name = slug(&new.name);
    let token = page.access.add_tool(&name)?;
    let url = format!("{}/mcp", page.url);
    let command = format!(
        "claude mcp remove --scope user memory; claude mcp add --scope user --transport http \
         memory {url} --header \"Authorization: Bearer {token}\""
    );
    let content = html! {
        h1 { "Connect " (name) }
        p { "Copy this now. The server keeps only a fingerprint of the token, so it can't show it again." }
        dl {
            dt { "Address" } dd { code { (url) } }
            dt { "Header" } dd { code { "Authorization: Bearer " (token) } }
            dt { "Or, for Claude Code, run" } dd { code { (command) } }
        }
        p { a.button href="/tools" { "Done" } }
    };
    Ok(shell("Connect a tool", Some("tools"), content))
}

#[derive(Deserialize)]
struct Allow {
    allow: bool,
}

async fn set_private(
    State(page): State<Page>,
    Path(name): Path<String>,
    Form(form): Form<Allow>,
) -> Answer<Redirect> {
    page.access.set_private(&name, form.allow)?;
    Ok(Redirect::to("/tools"))
}

async fn remove_tool(State(page): State<Page>, Path(name): Path<String>) -> Answer<Redirect> {
    page.access.remove_tool(&name)?;
    Ok(Redirect::to("/tools"))
}

// ---- Shared pieces ----

/// A whole page. The menu, with the tab `here` marked, is only for someone
/// who's signed in.
fn shell(title: &str, here: Option<&str>, content: Html) -> Html {
    let tab = |path: &str, name: &str, label: &str| {
        let current = (here == Some(name)).then_some("page");
        html! { a href=(path) aria-current=[current] { (label) } }
    };
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="robots" content="noindex";
                title { (title) }
                link rel="stylesheet" href="/page.css";
                script src="/page.js" {}
            }
            body {
                header.top {
                    @if here.is_some() {
                        nav {
                            (tab("/", "notes", "Notes"))
                            (tab("/changes", "changes", "Changes"))
                            (tab("/tools", "tools", "Tools"))
                        }
                    }
                    button #theme type="button" { "Dark" }
                    @if here.is_some() {
                        form method="post" action="/signout" { button { "Sign out" } }
                    }
                }
                main { (content) }
            }
        }
    }
}

/// A name as people type it: "Kitchen remodel" means kitchen-remodel.
fn slug(typed: &str) -> String {
    typed.trim().to_lowercase().replace(' ', "-")
}

fn who(by: &str) -> &str {
    if by == OWNER { "you" } else { by }
}

fn ago(at: DateTime<Utc>) -> Html {
    let minutes = (Utc::now() - at).num_minutes();
    let (hours, days) = (minutes / 60, minutes / (24 * 60));
    let text = match (days, hours, minutes) {
        (31.., _, _) => at.format("%-d %b %Y").to_string(),
        (2.., _, _) => format!("{days} days ago"),
        (1, _, _) => "yesterday".to_string(),
        (_, 1.., _) => format!("{hours} h ago"),
        (_, _, 1..) => format!("{minutes} min ago"),
        _ => "just now".to_string(),
    };
    let exact = at.format("%Y-%m-%d %H:%M UTC").to_string();
    html! { span title=(exact) { (text) } }
}

/// Renders a note. Tools write notes, sometimes from what they read elsewhere,
/// so HTML in one shows as text, pictures as their description, and links work
/// only if they go to a website, an email address or another note.
fn markdown(text: &str) -> Html {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_WIKILINKS;
    let events = Parser::new_ext(text, options).filter_map(|event| match event {
        Event::Html(html) | Event::InlineHtml(html) => Some(Event::Text(html)),
        Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => None,
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            let external = ["https://", "http://", "mailto:"];
            let dest_url = match link_type {
                LinkType::WikiLink { .. } => format!("/notes/{dest_url}").into(),
                LinkType::Email => format!("mailto:{dest_url}").into(),
                _ if external.iter().any(|start| dest_url.starts_with(start)) => dest_url,
                _ => "".into(),
            };
            let link = Tag::Link {
                link_type: LinkType::Inline,
                dest_url,
                title,
                id,
            };
            Some(Event::Start(link))
        }
        event => Some(event),
    });
    let mut html = String::new();
    push_html(&mut html, events);
    Html::from_already_escaped(html)
}

async fn css() -> impl IntoResponse {
    let kind = [(header::CONTENT_TYPE, "text/css; charset=utf-8")];
    (kind, include_str!("page.css"))
}

async fn js() -> impl IntoResponse {
    let kind = [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")];
    (kind, include_str!("page.js"))
}
