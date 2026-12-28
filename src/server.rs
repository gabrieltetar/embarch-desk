
use crate::claude;
use crate::connectors::Connectors;
use crate::db::Db;
use crate::events::{self, HookEvent};
use crate::store::{self, Days, LocalDays, TimeTarget, MailboxEntry, PendingLaunch, RealGit, State, TakeError, TileStatus};
use crate::clockify as tracker;
use crate::{brief, draftedit, github, images, linear, linear_mcp, localrepo, mcpreg, refs, uri};
use axum::extract::{Path, Query, State as Ax};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct App {
    pub db: Db,
    /// Every desk's reference index (decision 56).
    pub refs: refs::Store,
    pub token: String,
    pub cache: Mutex<Cache>,
    pub wsl_distro: Option<String>,
    pub window_days: i64,
    pub model: String,
    /// The login this instance's sessions run under (decision 82); none without `HOME`.
    pub login: Option<crate::mcpreg::Login>,
}

#[derive(Default)]
pub struct Cache {
    pub connectors: Vec<Value>,
    pub time_targets: Option<(i64, Vec<tracker::Target>)>,
    pub time_recent: Option<(i64, Vec<Value>)>,
    pub pr_checked: HashMap<String, i64>,
    pub last_status_ms: i64,
    pub logged_fetched: HashMap<String, i64>,
    /// `claude agents --json`, by session id: live state of every session.
    pub agents: HashMap<String, Value>,
    /// When `agents` was read.
    pub agents_ms: i64,
    pub wsl_distro: Option<String>,
    /// When each folder was last polled for its mailbox, by normalised path:
    /// a window shows a folder while it polls for it (decision 84).
    pub polled: HashMap<String, i64>,
    /// When this desk started; 0 on a default cache. Absence is measured
    /// from the later of a folder's last poll and this.
    pub started_ms: i64,
    /// Linear sign-ins through its MCP server, by the state each handed out.
    pub signins: HashMap<String, SignIn>,
    /// `promptu desk --json` and when it was read: `GET /promptu` is cached 60 s.
    pub promptu_desk: Option<(i64, Value)>,
}

/// A Linear sign-in through Linear's MCP server, from the link the desk hands
/// out to the browser coming back (decision 68).
pub struct SignIn {
    label: String,
    client_id: String,
    /// PKCE's verifier; emptied when the browser comes back, so a link works once.
    verifier: String,
    redirect: String,
    started_ms: i64,
    /// Once the browser came back: the account's check, or why it failed.
    outcome: Option<Result<String, String>>,
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}"))
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

fn missing(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, msg.into())
}

/// A 404 for a key no connected workspace has, saying which case it is: the
/// team belongs to another desk (named, with its folder), or no connected
/// workspace has the team (EMB-9).
async fn no_key(app: &App, headers: &HeaderMap, accounts: &[crate::connectors::Account], key: &str) -> ApiError {
    let teams = linear::teams(accounts).await.ok();
    let caller = caller_desk(app, headers, None);
    let msg = app.db.read(|st| {
        let desks: Vec<&store::Desk> = st.desks.values().collect();
        linear::no_key_message(key, teams.as_deref(), &desks, caller.as_deref())
    });
    let tried: Vec<&str> = accounts.iter().map(|a| a.label.as_str()).collect();
    missing(format!("{msg} (workspaces asked: {})", tried.join(", ")))
}

/// An error from a call on `key`: [`no_key`]'s message when no workspace has
/// it, else the error as it came.
async fn key_error(app: &App, headers: &HeaderMap, accounts: &[crate::connectors::Account], key: &str, e: anyhow::Error) -> ApiError {
    if e.downcast_ref::<linear::NoWorkspaceHas>().is_some() {
        no_key(app, headers, accounts, key).await
    } else {
        e.into()
    }
}

type ApiResult = Result<Json<Value>, ApiError>;
type Shared = Arc<App>;

pub fn router(app: Shared) -> Router {
    let authed = Router::new()
        .route("/hook", post(hook))
        .route("/view", get(view))
        .route("/refs", get(refs_route))
        .route("/items", post(create_item))
        .route("/items/{id}/pin", post(pin_item))
        .route("/items/{id}/archive", post(archive_item))
        .route("/items/{id}/link", post(link_item))
        .route("/items/{id}/states", get(item_states))
        .route("/items/{id}/status", post(item_status))
        .route("/items/{id}/launch", post(launch_item))
        .route("/sessions/{sid}", get(get_session))
        .route("/sessions/{sid}/assign", post(assign_session))
        .route("/sessions/{sid}/line", post(session_line))
        .route("/sessions/{sid}/line/{nid}", delete(session_unline))
        .route("/sessions/{sid}/desk-note", post(session_desk_note))
        .route("/tiles/{id}", axum::routing::patch(patch_tile))
        .route("/tiles/{id}/line", post(tile_line))
        .route("/tiles/{id}/polish", post(polish_tile))
        .route("/tiles/{id}/approve", post(approve_tile))
        .route("/tiles/{id}/discard", post(discard_tile))
        .route("/tiles/{id}/fold", post(fold_tile))
        .route("/tiles/{id}/move", post(move_tile))
        .route("/tiles/{id}/hours", post(set_tile_hours))
        .route("/time/targets", get(time_targets))
        .route("/connectors", get(list_connectors).post(add_connector))
        .route("/connectors/{kind}/{label}", delete(remove_connector))
        .route("/linear/signin", post(start_linear_signin))
        .route("/linear/signin/{state}", get(linear_signin_status))
        .route("/ignore", get(get_ignore).put(put_ignore))
        .route("/linear/issue/{key}", get(linear_issue))
        .route("/linear/issue/{key}/states", get(linear_issue_states))
        .route("/linear/issue/{key}/file", post(linear_issue_file))
        .route("/linear/issue/{key}/blocked-by", post(linear_issue_blocked_by))
        .route("/linear/mine", get(linear_mine))
        .route("/linear/open", get(linear_open))
        .route("/linear/search", post(linear_search))
        .route("/linear/issues", post(linear_issues))
        .route("/linear/status", post(linear_status))
        .route("/linear/issue/{key}/archive", post(linear_archive))
        .route("/drafts", post(create_draft))
        .route("/drafts/{id}", axum::routing::patch(patch_draft).get(get_draft))
        .route("/drafts/{id}/revise", post(revise_draft))
        .route("/drafts/{id}/send", post(send_draft))
        .route("/drafts/{id}/discard", post(discard_draft))
        .route("/time/entries", post(time_entries))
        .route("/timer/start", post(timer_start))
        .route("/timer/stop", post(timer_stop))
        .route("/desks", get(list_desks).post(put_desk))
        .route("/desks/{id}", delete(delete_desk))
        .route("/desks/{id}/notes", get(list_desk_notes).post(add_desk_note))
        .route("/desks/{id}/notes/{nid}", axum::routing::patch(edit_desk_note).delete(remove_desk_note))
        .route("/open", get(get_open).post(set_open))
        .route("/day/{date}", get(day))
        .route("/linear/projects", get(linear_projects))
        .route("/linear/teams", get(linear_teams))
        .route("/github/repos", get(github_repos))
        .route("/github/pr-threads", post(github_pr_threads))
        .route("/time/entry/{workspace}/{id}", axum::routing::patch(edit_entry).delete(remove_entry))
        .route("/pickup", get(pickup))
        .route("/promptu", get(promptu_desk))
        .route("/promptu/sheet", get(promptu_sheet))
        .route("/promptu/sheet/{week}/{line}", post(promptu_mark))
        .route("/promptu/feel/{week}", post(promptu_feel))
        .route("/promptu/apply/{week}", post(promptu_apply))
        .route("/items/{id}/start", post(start_work))
        .route("/items/{id}/finish", post(finish_item))
        .route("/items/{id}/repos", post(add_repo))
        .route("/items/{id}/brief", get(item_brief))
        .route("/items/{id}/notes", get(item_notes))
        .route("/mailbox", get(get_mailbox).post(post_mailbox))
        .route("/mailbox/{id}/take", post(take_mailbox))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/sync", post(sync_now))
        .route_layer(axum::middleware::from_fn_with_state(app.clone(), auth));
    Router::new()
        .route("/health", get(|| async { Json(json!({ "ok": true, "service": "embarch-desk", "version": env!("CARGO_PKG_VERSION") })) }))
        .route("/oauth/linear/callback", get(linear_signin_callback))
        .merge(authed)
        .with_state(app)
}

async fn auth(
    Ax(app): Ax<Shared>,
    headers: HeaderMap,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let ok = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| t == app.token);
    if !ok {
        return ApiError(StatusCode::UNAUTHORIZED, "missing or wrong desk token".into()).into_response();
    }
    next.run(req).await
}

// ---------------------------------------------------------------- the view

fn visible(st: &State, item: &store::WorkItem, now: i64, window_days: i64, open_tiles: &[(String, String)]) -> bool {
    !item.archived
        && (item.pinned
            || now - item.last_activity_ms < window_days * 86_400_000
            || open_tiles.iter().any(|(i, d)| i == &item.id && st.tile_seconds(i, d) > 0))
}

/// A tile's lines as the routes hand them out: each note under the field
/// names `/notes` uses (`id`, `ts_ms`), with `ms` kept for the clients
/// that read it (chat-desk proposal, Interface).
fn lines_json(lines: &[store::Line]) -> Vec<Value> {
    lines
        .iter()
        .map(|l| {
            let mut v = json!(l);
            v["ts_ms"] = json!(l.ms);
            v
        })
        .collect()
}

fn tile_json(st: &State, item_id: &str, date: &str) -> Value {
    if let Some(m) = st.more(item_id, date) {
        return more_json(st, item_id, date, &m);
    }
    let id = format!("{item_id}@{date}");
    let seconds = st.tile_seconds(item_id, date);
    let t = st.tiles.get(&id);
    let captured = seconds as f64 / 3600.0;
    let logged = st.logged_hours(item_id, date);
    let computed = st.computed_hours(item_id, date);
    let override_hours = t.and_then(|t| t.hours_override);
    // Its own lines and those of the tiles folded into it, as the polish
    // reads them (decision 58).
    let mut lines: Vec<store::Line> =
        t.into_iter().chain(st.folded_into(item_id, date)).flat_map(|t| t.lines.iter().cloned()).collect();
    lines.sort_by_key(|l| l.ms);
    json!({
        "id": id,
        "date": date,
        "seconds": seconds,
        "hours": override_hours.or(t.and_then(|t| t.sent_hours)).unwrap_or(computed),
        "computed_hours": computed,
        "captured_hours": (captured * 100.0).round() / 100.0,
        "logged_hours": (logged * 100.0).round() / 100.0,
        "lines": lines_json(&lines),
        "note": t.and_then(|t| t.note.clone()),
        "target": st.tile_target(item_id, date).0,
        "target_from_desk": st.tile_target(item_id, date).1,
        "status": t.map(|t| t.status.clone()).unwrap_or_default(),
        "covered": override_hours.is_none() && logged > 0.0 && computed == 0.0,
        "folded_into": t.and_then(|t| t.folded_into.clone()),
        "more": false,
    })
}

fn more_json(st: &State, item_id: &str, date: &str, m: &store::More) -> Value {
    let id = format!("{item_id}@{date}");
    let t = &st.tiles[&id];
    let since = t.acted_ms.unwrap_or(0);
    let lines: Vec<store::Line> = t.lines.iter().filter(|l| l.ms > since).cloned().collect();
    json!({
        "id": id,
        "date": date,
        "seconds": m.seconds,
        "hours": m.hours,
        "computed_hours": m.computed_hours,
        "captured_hours": (m.seconds as f64 / 36.0).round() / 100.0,
        "logged_hours": (st.tracked_hours(item_id, date) * 100.0).round() / 100.0,
        "entry_hours": m.entry_hours,
        "lines": lines_json(&lines),
        "note": t.more_note.clone(),
        "sent_note": t.note.clone(),
        "target": st.tile_target(item_id, date).0,
        "target_from_desk": st.tile_target(item_id, date).1,
        "status": t.status.clone(),
        "covered": false,
        "folded_into": null,
        "more": true,
    })
}

fn covered(st: &State, item_id: &str, date: &str) -> bool {
    tile_json(st, item_id, date)["covered"] == true
}

/// The tiles still waiting for a ✓ or ✕: open and not covered, or approved
/// with a continuation (decision 64).
fn open_tile_keys(st: &State) -> Vec<(String, String)> {
    st.tile_keys()
        .into_iter()
        .filter(|(i, d)| st.waiting(i, d))
        .filter(|(i, d)| !covered(st, i, d))
        .collect()
}

/// How long a session's hooks alone keep it live, when `claude agents` has
/// not answered since them.
const HOOKS_LIVE_MS: i64 = 30 * 60_000;
/// How long after a session's last hook `claude agents` must answer without
/// it before the session is gone: the CLI can send its first hook before it
/// lists itself.
const AGENTS_MISS_MS: i64 = 60_000;

/// A session no SessionEnd closed whose process is gone: `claude agents`
/// answered well after its last hook and does not list it. A window closed
/// mid-turn kills its sessions with no SessionEnd, and the hooks alone
/// would keep one busy for [`HOOKS_LIVE_MS`].
fn vanished(cache: &Cache, s: &store::Session) -> bool {
    !s.ended && cache.agents_ms > 0 && cache.agents_ms - s.last_ms >= AGENTS_MISS_MS && !cache.agents.contains_key(&s.id)
}

/// Ended by its SessionEnd, or with its process gone (see [`vanished`]).
pub fn session_ended(cache: &Cache, s: &store::Session) -> bool {
    s.ended || vanished(cache, s)
}

/// Whether a session runs now: `claude agents` lists it, or it has not
/// ended and a hook came within [`HOOKS_LIVE_MS`] that `claude agents` has
/// not answered past.
pub fn session_live(cache: &Cache, s: &store::Session, now: i64) -> bool {
    cache.agents.contains_key(&s.id) || (!session_ended(cache, s) && now - s.last_ms < HOOKS_LIVE_MS)
}

/// A session's state — `busy`, `waiting`, `idle` or `ended` — and what it
/// waits for: the hooks, which are instant, joined with `claude agents`,
/// read every 30 seconds — whichever saw the session last.
pub fn session_state(cache: &Cache, s: &store::Session) -> (&'static str, Option<String>) {
    let agent = cache.agents.get(&s.id).filter(|_| cache.agents_ms >= s.last_ms);
    let reported = agent.and_then(|a| match a["status"].as_str() {
        Some("busy") => Some("busy"),
        Some("waiting") => Some("waiting"),
        Some("idle") => Some("idle"),
        _ => None,
    });
    match reported {
        Some(st) => {
            let waiting = (st == "waiting")
                .then(|| agent.and_then(|a| a["waitingFor"].as_str()).map(str::to_string).or_else(|| s.waiting.clone()))
                .flatten();
            (st, waiting)
        }
        None if session_ended(cache, s) => ("ended", None),
        None if s.waiting.is_some() => ("waiting", s.waiting.clone()),
        None if s.busy => ("busy", None),
        None => ("idle", None),
    }
}

/// A card keeps this many of its ended panel chats.
const ENDED_CHATS_KEPT: usize = 5;

/// A card's live sessions (`embarch-desk-sessions-proposal.md` 6–8): the
/// state `claude agents --json` reports, the last reply and what it waits
/// for from the hooks, an Answer link on claude.ai (Remote Control) and a
/// Jump into VS Code. Its ended `embarch-chat` sessions stay too, the
/// newest [`ENDED_CHATS_KEPT`] within the card window, so Open chat can
/// resume one (chat-desk proposal 32).
fn session_rows(cache: &Cache, sessions: &[&store::Session], now: i64, window_days: i64) -> Vec<Value> {
    let live = |s: &store::Session| session_live(cache, s, now);
    let mut ended: Vec<&store::Session> = sessions
        .iter()
        .copied()
        .filter(|s| !live(s) && session_ended(cache, s) && s.client.as_deref() == Some("embarch-chat") && now - s.last_ms < window_days * 86_400_000)
        .collect();
    ended.sort_by_key(|s| std::cmp::Reverse(s.last_ms));
    ended.truncate(ENDED_CHATS_KEPT);
    let mut rows: Vec<(i64, Value)> = sessions
        .iter()
        .copied()
        .filter(|s| live(s))
        .chain(ended)
        .map(|s| {
            let a = cache.agents.get(&s.id);
            let status = a.and_then(|a| a["status"].as_str()).unwrap_or(if session_ended(cache, s) { "ended" } else { "unknown" });
            let name = session_name(cache, s);
            let (state, waiting_for) = session_state(cache, s);
            (
                s.last_ms,
                json!({
                    "session_id": s.id,
                    "name": name,
                    "status": status,
                    "state": state,
                    "waiting_for": waiting_for,
                    "last_ms": s.last_ms,
                    "client": s.client,
                    "last_reply": s.last_reply,
                    "last_reply_ms": s.last_reply_ms,
                    "cwd": s.cwd,
                    "answer_url": format!("https://claude.ai/code/{}", s.id),
                    "folder_uri": folder_link(&s.cwd, cache),
                    "folder_missing": folder_missing(&s.cwd),
                    "session_uri": format!("vscode://anthropic.claude-code/open?session={}", uri::encode(&s.id)),
                }),
            )
        })
        .collect();
    rows.sort_by_key(|(ms, _)| std::cmp::Reverse(*ms));
    rows.into_iter().map(|(_, v)| v).collect()
}

/// A session's `cwd` is set but no longer a directory on disk (decision 71).
fn folder_missing(cwd: &str) -> bool {
    !cwd.is_empty() && !std::path::Path::new(cwd).is_dir()
}

/// The link opening a session's folder: none when `cwd` is unset or gone,
/// since a window opened on a missing folder cannot resume the chat.
fn folder_link(cwd: &str, cache: &Cache) -> Option<String> {
    (!cwd.is_empty() && !folder_missing(cwd)).then(|| window_uri(cwd, cache.wsl_distro.as_deref()))
}

/// The link opening the window for `path`: the window file of the suite
/// issue folder holding it, once Start work wrote one, so the link brings
/// that window up instead of opening the folder alone (decision 91); else
/// the folder itself.
fn window_uri(path: &str, wsl_distro: Option<&str>) -> String {
    match crate::suite::Suite::from_env().and_then(|s| s.workspace_for(std::path::Path::new(path))) {
        Some(file) => uri::folder_uri(&file.to_string_lossy(), wsl_distro),
        None => uri::folder_uri(path, wsl_distro),
    }
}

fn session_name(cache: &Cache, s: &store::Session) -> String {
    cache.agents.get(&s.id).and_then(|a| a["name"].as_str()).map(str::to_string).unwrap_or_else(|| {
        std::path::Path::new(&s.cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "session".into())
    })
}

/// Every live session the desk tracks, on a card or not, for the panel's
/// thread list (chat proposal decisions 9, 20, 32): sessions under an
/// ignored path or marked hidden — the fleet — stay out; one the user untracked
/// shows as such.
fn view_sessions(st: &State, cache: &Cache, now: i64) -> Vec<Value> {
    let mut rows: Vec<&store::Session> = st
        .sessions
        .values()
        .filter(|s| !State::is_timer_session(&s.id))
        .filter(|s| !s.ignored || !store::is_ignored(&s.cwd, &st.ignore))
        .filter(|s| !s.hidden)
        .filter(|s| cache.agents.contains_key(&s.id) || now - s.last_ms < HOOKS_LIVE_MS)
        .collect();
    rows.sort_by_key(|s| std::cmp::Reverse(s.last_ms));
    rows.into_iter()
        .map(|s| {
            let (state, waiting_for) = session_state(cache, s);
            json!({
                "session_id": s.id,
                "name": session_name(cache, s),
                "item_id": s.item_id,
                "desk_id": s.desk_id,
                "untracked": s.ignored,
                "state": state,
                "waiting_for": waiting_for,
                "last_ms": s.last_ms,
                "cwd": s.cwd,
                "client": s.client,
                "folder_uri": folder_link(&s.cwd, cache),
                "folder_missing": folder_missing(&s.cwd),
                "session_uri": format!("vscode://anthropic.claude-code/open?session={}", uri::encode(&s.id)),
            })
        })
        .collect()
}

/// The Desk tab's whole view. `desk` scopes the cards to that desk instead
/// of the UI's, for a window on another desk (chat proposal 9).
pub fn view_json(st: &State, cache: &Cache, now: i64, window_days: i64, desk: Option<&str>, days: &dyn Days) -> Value {
    let today = days.date(now);
    let open = open_tile_keys(st);
    let scope = desk.map(str::to_string).or_else(|| st.ui_desk.clone());
    let in_open = |i: &store::WorkItem| scope.is_none() || i.desk_id == scope;
    let mut items: Vec<&store::WorkItem> =
        st.items.values().filter(|i| visible(st, i, now, window_days, &open) && in_open(i)).collect();
    // The hand (decision 57): every tile waiting for a ✓ or ✕, on every
    // desk, so nothing waits unseen behind a switch — this desk's first,
    // then oldest first.
    let mut hand: Vec<(bool, Value)> = open
        .iter()
        .filter_map(|(i, d)| {
            let item = st.items.get(i)?;
            (!item.archived && (st.tile_seconds(i, d) > 0 || st.tiles.contains_key(&format!("{i}@{d}")))).then(|| {
                let mut t = tile_json(st, i, d);
                t["item_id"] = json!(item.id);
                t["key"] = json!(item.issue.as_ref().map(|r| r.key.clone()));
                t["item_title"] = json!(item.title);
                t["desk_id"] = json!(item.desk_id);
                t["desk"] = json!(item.desk_id.as_ref().and_then(|k| st.desks.get(k)).map(|k| k.name.clone()));
                (in_open(item), t)
            })
        })
        .collect();
    hand.sort_by(|a, b| (!a.0, a.1["date"].as_str()).cmp(&(!b.0, b.1["date"].as_str())));
    let hand: Vec<Value> = hand.into_iter().map(|(_, t)| t).collect();
    items.sort_by_key(|i| (!i.pinned, std::cmp::Reverse(i.last_activity_ms)));
    let cards: Vec<Value> = items
        .iter()
        .map(|item| {
            let mut tiles: Vec<Value> = open
                .iter()
                .filter(|(i, d)| i == &item.id && (d == &today || st.tile_seconds(i, d) > 0 || st.tiles.contains_key(&format!("{i}@{d}"))))
                .map(|(i, d)| tile_json(st, i, d))
                .collect();
            tiles.sort_by(|a, b| b["date"].as_str().cmp(&a["date"].as_str()));
            let sessions: Vec<&store::Session> = st
                .sessions
                .values()
                .filter(|s| !s.ignored && !State::is_timer_session(&s.id) && s.item_id.as_deref() == Some(&item.id))
                .collect();
            let live = sessions.iter().filter(|s| session_live(cache, s, now)).count();
            let today_sessions = sessions.iter().filter(|s| days.date(s.last_ms) == today).count();
            let mut bench: std::collections::BTreeMap<String, (u32, u32)> = Default::default();
            for b in item.bench.iter().filter(|b| now - b.ms < window_days * 86_400_000) {
                let e = bench.entry(b.tool.clone()).or_default();
                e.0 += 1;
                if !b.ok {
                    e.1 += 1;
                }
            }
            json!({
                "id": item.id,
                "title": item.title,
                "issue": item.issue,
                "close_out": item.close_out,
                "repo_path": item.repo_path.clone().or_else(|| {
                    item.desk_id.as_ref().and_then(|k| st.desks.get(k)).and_then(|d| d.firmware_repos.first().cloned())
                }),
                "prs": item.prs,
                "pinned": item.pinned,
                "last_activity_ms": item.last_activity_ms,
                "sessions": { "live": live, "today": today_sessions, "total": sessions.len() },
                "logged_today": (st.logged_hours(&item.id, &today) * 100.0).round() / 100.0,
                "live_sessions": session_rows(cache, &sessions, now, window_days),
                "notes_ms": st.notes_ms(&item.id),
                "bench": bench.iter().map(|(t, (n, f))| json!({ "tool": t, "count": n, "failed": f })).collect::<Vec<_>>(),
                "tiles": tiles,
            })
        })
        .collect();
    let waiting = st
        .sessions
        .values()
        .filter(|s| !s.ignored && s.item_id.is_none() && !State::is_timer_session(&s.id) && session_live(cache, s, now))
        .count();
    json!({
        "now_ms": now,
        "today": today,
        "window_days": window_days,
        "cards": cards,
        "sessions": view_sessions(st, cache, now),
        "settings": st.settings,
        "sessions_waiting": waiting,
        "connectors": cache.connectors,
        "ignore": st.ignore,
        "drafts": st.drafts.values().filter(|d| d.status == "open").collect::<Vec<_>>(),
        "hand": hand,
        "desks": st.desks.values().collect::<Vec<_>>(),
        "open_desk": st.ui_desk.as_ref().and_then(|k| st.desks.get(k)),
        "desk_notes": scope.as_ref().filter(|k| st.desks.contains_key(*k)).map(|k| {
            let mut v = desk_notes_body(st, k);
            v["desk_id"] = json!(k);
            v
        }),
        "day": day_json(st, cache, &today, now),
        "timer": st.timer.as_ref().map(|t| json!({
            "item_id": t.item_id,
            "title": st.items.get(&t.item_id).map(|i| i.issue.as_ref().map(|r| format!("{} {}", r.key, r.title)).unwrap_or(i.title.clone())),
            "started_ms": t.started_ms,
            "seconds": (now - t.started_ms) / 1000,
        })),
    })
}

/// A running timer's span moves up to `now`; with none running, the state
/// stays clean.
fn tick_timer(app: &App, now: i64) {
    if app.db.read(|st| st.timer.is_some()) {
        app.db.write(|st| st.tick_timer(now, &LocalDays));
    }
}

#[derive(Deserialize, Default)]
struct ViewQuery {
    #[serde(default)]
    desk: Option<String>,
}

/// The desk a `?desk=` names (by id or name; 404 when there is none), or
/// none when it names none.
fn named_desk(app: &App, q: &ViewQuery) -> Result<Option<String>, ApiError> {
    match clean(&q.desk) {
        Some(d) => Ok(Some(app.db.read(|st| st.desk_by_name_or_id(&d).map(|k| k.id.clone())).ok_or_else(|| missing(format!("no desk {d}")))?)),
        None => Ok(None),
    }
}

async fn view(Ax(app): Ax<Shared>, Query(q): Query<ViewQuery>) -> ApiResult {
    let now = now_ms();
    let desk = named_desk(&app, &q)?;
    // A read changes nothing, so a polling window never rewrites the state
    // file. A running timer's tile catches up in the sync loop, within 30
    // seconds; the view's timer counts from its start.
    let (mut v, viewed) = {
        let cache = app.cache.lock().expect("cache");
        app.db.read(|st| (view_json(st, &cache, now, app.window_days, desk.as_deref(), &LocalDays), desk.clone().or(st.ui_desk.clone())))
    };
    // When the viewed desk's reference index last changed: a client
    // re-reads `/refs` only when it moves (decision 56).
    v["refs_ms"] = json!(viewed.and_then(|d| app.refs.synced_ms(&d)));
    Ok(Json(v))
}

/// The reference index of the named desk, else the UI's (decision 56):
/// every issue in its Linear scope and every PR in its repos, from memory —
/// the sync loop refreshes it, so a request never waits on Linear or GitHub.
/// With no desk selected in the UI and none named, an empty index naming no desk.
async fn refs_route(Ax(app): Ax<Shared>, Query(q): Query<ViewQuery>) -> ApiResult {
    let desk = named_desk(&app, &q)?.or_else(|| app.db.read(|st| st.ui_desk.clone()));
    Ok(Json(app.refs.json(desk.as_deref())))
}

// ---------------------------------------------------------------- hooks

async fn hook(Ax(app): Ax<Shared>, Json(ev): Json<HookEvent>) -> ApiResult {
    let now = now_ms();
    // A memory file's text is read here, after the write, so `events` stays
    // pure.
    let memory = crate::memory::claude_dir().and_then(|d| {
        let p = events::memory_write(&ev, &d)?;
        crate::memory::read_text(std::path::Path::new(&p), &d).map(|t| (p, t))
    });
    let ctx = app.db.write(|st| {
        let ctx = events::apply(st, &ev, now, &LocalDays, &RealGit, app.window_days);
        if let Some((path, text)) = &memory {
            events::capture_memory(st, &ev.session_id, path, text, now, &LocalDays);
        }
        ctx
    });
    // A session starting in a desk's folder whose login lacks `embarch-api`
    // is told once, beside the standing notes (decision 82). The files are
    // read outside the database lock.
    let ctx = match (&app.login, ev.hook_event_name.as_str()) {
        (Some(login), "SessionStart") if !ev.session_id.is_empty() => {
            let folder = app.db.read(|st| {
                let s = st.sessions.get(&ev.session_id).filter(|s| !st.shut_out(s))?;
                s.start_desk.as_ref().filter(|k| st.desks.contains_key(*k))?;
                s.start_cwd.clone()
            });
            let said = folder.and_then(|f| mcpreg::session_text(login, &f));
            match (ctx, said) {
                (Some(c), Some(s)) => Some(format!("{c}\n\n{s}")),
                (c, s) => c.or(s),
            }
        }
        _ => ctx,
    };
    Ok(Json(json!({ "context": ctx })))
}

// ---------------------------------------------------------------- items

#[derive(Deserialize)]
struct NewItem {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    issue_key: Option<String>,
    #[serde(default)]
    desk: Option<String>,
}

/// Make the card for a key no card carries, after a connected workspace has
/// answered that it is an issue. A key none has is a 404 naming the key and
/// the workspaces asked; Linear failing to answer is the 502 carrying its
/// error, since that says nothing about the key, and no card is made.
async fn adopt_key(app: &App, headers: &HeaderMap, accounts: &[crate::connectors::Account], key: &str, now: i64) -> Result<String, ApiError> {
    if accounts.is_empty() {
        return Err(bad("no Linear workspace is connected; add a Linear API key on the Desk tab first"));
    }
    let issue = match linear::find_issue(accounts, key, now).await? {
        Some(i) => i,
        None => return Err(no_key(app, headers, accounts, key).await),
    };
    let title = issue.title.clone();
    Ok(app.db.write(|st| st.create_item(&title, Some(issue), now)))
}

/// Make (or find) the work item for an issue key, or a standalone one.
async fn ensure_item(app: &App, headers: &HeaderMap, title: Option<&str>, issue_key: Option<&str>, desk: Option<&str>) -> Result<String, ApiError> {
    let now = now_ms();
    if let Some(key) = issue_key.map(str::trim).filter(|k| !k.is_empty()) {
        let key = key.to_ascii_uppercase();
        if let Some(id) = app.db.read(|st| st.item_by_key(&key).map(|i| i.id.clone())) {
            // An existing card the view window has hidden comes back to the board.
            app.db.write(|st| st.items.get_mut(&id).map(|i| i.last_activity_ms = now));
            return Ok(id);
        }
        let conns = Connectors::load()?;
        return adopt_key(app, headers, &conns.linear, &key, now).await;
    }
    let title = title.map(str::trim).filter(|t| !t.is_empty()).ok_or_else(|| bad("give an issue key or a title"))?;
    // A standalone item's desk is asked when it is made (decision 11).
    let desk_id = app.db.read(|st| {
        if st.desks.is_empty() {
            return Ok(None);
        }
        match desk.map(str::trim).filter(|d| !d.is_empty()) {
            Some(d) if d.eq_ignore_ascii_case("none") => Ok(None),
            Some(d) => st.desk_by_name_or_id(d).map(|k| Some(k.id.clone())).ok_or_else(|| missing(format!("no desk {d:?}"))),
            None => {
                let names: Vec<String> = st.desks.values().map(|k| format!("{} ({})", k.name, k.id)).collect();
                Err(bad(format!(
                    "a standalone work item needs its desk — ask the user which: {}, or none",
                    names.join(", ")
                )))
            }
        }
    })?;
    Ok(app.db.write(|st| {
        let id = st.create_item(title, None, now);
        if let Some(i) = st.items.get_mut(&id) {
            i.desk_id = desk_id;
        }
        id
    }))
}

async fn create_item(Ax(app): Ax<Shared>, headers: HeaderMap, Json(b): Json<NewItem>) -> ApiResult {
    let id = ensure_item(&app, &headers, b.title.as_deref(), b.issue_key.as_deref(), b.desk.as_deref()).await?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
struct Flag {
    value: bool,
}

async fn pin_item(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<Flag>) -> ApiResult {
    app.db
        .write(|st| st.items.get_mut(&id).map(|i| i.pinned = b.value))
        .ok_or_else(|| missing("no such work item"))?;
    Ok(Json(json!({ "ok": true })))
}

/// Archive is the user's alone (proposal decision 5): no agent tool calls it.
async fn archive_item(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<Flag>) -> ApiResult {
    app.db
        .write(|st| st.items.get_mut(&id).map(|i| i.archived = b.value))
        .ok_or_else(|| missing("no such work item"))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct Link {
    #[serde(default)]
    issue_key: Option<String>,
    #[serde(default)]
    repo_path: Option<String>,
}

async fn link_item(Ax(app): Ax<Shared>, headers: HeaderMap, Path(id): Path<String>, Json(b): Json<Link>) -> ApiResult {
    if !app.db.read(|st| st.items.contains_key(&id)) {
        return Err(missing("no such work item"));
    }
    if let Some(path) = b.repo_path.map(|p| p.trim().trim_end_matches('/').to_string()).filter(|p| !p.is_empty()) {
        if !std::path::Path::new(&path).is_dir() {
            return Err(bad(format!("{path} is not a folder on this machine")));
        }
        app.db.write(|st| st.items.get_mut(&id).map(|i| i.repo_path = Some(path)));
    }
    if let Some(key) = b.issue_key.filter(|k| !k.trim().is_empty()) {
        let key = key.trim().to_ascii_uppercase();
        let conns = Connectors::load()?;
        let issue = match linear::find_issue(&conns.linear, &key, now_ms()).await? {
            Some(i) => i,
            None => return Err(no_key(&app, &headers, &conns.linear, &key).await),
        };
        app.db.write(|st| {
            if let Some(i) = st.items.get_mut(&id) {
                i.title = issue.title.clone();
                i.issue = Some(issue);
            }
        });
    }
    Ok(Json(json!({ "ok": true })))
}

fn item_issue(app: &App, id: &str) -> Result<store::IssueRef, ApiError> {
    app.db
        .read(|st| st.items.get(id).map(|i| i.issue.clone()))
        .ok_or_else(|| missing("no such work item"))?
        .ok_or_else(|| bad("this work item has no Linear issue"))
}

async fn item_states(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let issue = item_issue(&app, &id)?;
    let conns = Connectors::load()?;
    Ok(Json(json!({ "states": linear::states(&conns.linear, &issue).await? })))
}

#[derive(Deserialize)]
struct SetState {
    state_id: String,
}

/// A status move: straight through, no draft.
async fn item_status(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<SetState>) -> ApiResult {
    let issue = item_issue(&app, &id)?;
    let conns = Connectors::load()?;
    let now = now_ms();
    let updated = linear::set_state(&conns.linear, &issue, &b.state_id, now).await?;
    app.db.write(|st| {
        if let Some(i) = st.items.get_mut(&id) {
            i.issue = Some(updated.clone());
            i.last_activity_ms = now;
        }
    });
    Ok(Json(json!({ "issue": updated })))
}

/// "Open in VS Code": two links for the browser to follow, and a claim the
/// next session starting in the repo takes.
async fn launch_item(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let now = now_ms();
    let (repo, prompt) = app
        .db
        .read(|st| {
            st.items.get(&id).map(|i| {
                // Its own repo first (decision 8), else its desk's.
                let desk_repo = i
                    .desk_id
                    .as_ref()
                    .and_then(|k| st.desks.get(k))
                    .and_then(|d| d.firmware_repos.first().cloned());
                let what = match &i.issue {
                    Some(r) => format!("{}: {} ({})", r.key, r.title, r.url),
                    None => i.title.clone(),
                };
                let prs: Vec<String> = i.prs.iter().filter(|p| p.state == "open").map(|p| p.url.clone()).collect();
                let prs = if prs.is_empty() { String::new() } else { format!(" Open PR: {}.", prs.join(", ")) };
                (i.repo_path.clone().or(desk_repo), format!("Work on {what}.{prs} (EmbArch desk work item {}.)", i.id))
            })
        })
        .ok_or_else(|| missing("no such work item"))?;
    let repo = repo.ok_or_else(|| ApiError(StatusCode::CONFLICT, "this work item has no repo yet; pick its folder first".into()))?;
    app.db.write(|st| {
        st.pending_launches.retain(|p| p.item_id != id);
        st.pending_launches.push(PendingLaunch { item_id: id.clone(), repo: repo.clone(), expires_ms: now + store::LAUNCH_CLAIM_MS });
    });
    Ok(Json(json!({
        "folder_uri": window_uri(&repo, app.wsl_distro.as_deref()),
        "claude_uri": uri::claude_uri(&prompt),
        "repo": repo,
    })))
}

// ---------------------------------------------------------------- sessions

async fn get_session(Ax(app): Ax<Shared>, Path(sid): Path<String>) -> ApiResult {
    let now = now_ms();
    let today = LocalDays.date(now);
    let v = app.db.read(|st| {
        st.sessions.get(&sid).map(|s| {
            let item = s.item_id.as_ref().and_then(|i| st.items.get(i));
            let desk = st.notes_desk(&s.id);
            json!({
                "session_id": s.id,
                "cwd": s.cwd,
                "untracked": s.ignored,
                "client": s.client,
                "work_item": item.map(|i| json!({ "id": i.id, "title": i.title, "issue": i.issue, "close_out": i.close_out, "repo_path": i.repo_path })),
                "today_tile": s.item_id.as_ref().map(|i| tile_json(st, i, &today)),
                "desk_id": desk,
                "desk_notes": desk.as_deref().map(|k| st.desk_notes_of(k)).unwrap_or_default(),
            })
        })
    });
    v.map(Json).ok_or_else(|| missing("the desk has not seen this session; is the plugin installed?"))
}

#[derive(Deserialize)]
struct Assign {
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    issue_key: Option<String>,
    #[serde(default)]
    new_title: Option<String>,
    #[serde(default)]
    desk: Option<String>,
    #[serde(default)]
    untracked: bool,
    /// Untracked and off the session list too (decision 73).
    #[serde(default)]
    hidden: bool,
    /// `embarch-chat` when the panel runs the session (chat proposal 10).
    #[serde(default)]
    client: Option<String>,
}

async fn assign_session(Ax(app): Ax<Shared>, headers: HeaderMap, Path(sid): Path<String>, Json(b): Json<Assign>) -> ApiResult {
    let now = now_ms();
    let client = clean(&b.client).map(|c| c.chars().take(40).collect::<String>());
    app.db.write(|st| {
        let s = st.sessions.entry(sid.clone()).or_insert_with(|| store::Session::new(&sid, "", now));
        if client.is_some() {
            s.client = client;
        }
    });
    if b.hidden {
        app.db.write(|st| st.hide_session(&sid));
        return Ok(Json(json!({ "untracked": true, "hidden": true })));
    }
    if b.untracked {
        app.db.write(|st| st.untrack_session(&sid));
        return Ok(Json(json!({ "untracked": true })));
    }
    let item_id = match b.item_id.filter(|i| !i.is_empty()) {
        Some(i) => i,
        None => ensure_item(&app, &headers, b.new_title.as_deref(), b.issue_key.as_deref(), b.desk.as_deref()).await?,
    };
    let ok = app.db.write(|st| st.assign_session(&sid, &item_id, now, &LocalDays, &RealGit));
    if !ok {
        return Err(missing(format!("no work item {item_id}")));
    }
    let title = app.db.read(|st| st.items.get(&item_id).map(|i| i.title.clone()).unwrap_or_default());
    Ok(Json(json!({ "item_id": item_id, "title": title })))
}

#[derive(Deserialize)]
struct LineBody {
    text: String,
    /// `done` (the default), `finding`, `decision`, `handoff` or `todo`.
    #[serde(default)]
    kind: Option<String>,
    /// Another work item for `session_line` to file the note on: an issue key
    /// or a desk item id, on any desk (decision 78). Absent: the session's own.
    #[serde(default)]
    item: Option<String>,
    /// Every field the desk does not know. A desk older or newer than its
    /// caller would otherwise drop one silently and misfile the note
    /// (decision 85), so any is a 400.
    #[serde(flatten)]
    unknown: std::collections::BTreeMap<String, Value>,
}

impl LineBody {
    /// The note it makes, its kind checked and no unknown field present.
    fn note(&self, ms: i64, source: &str) -> Result<store::Line, ApiError> {
        if !self.unknown.is_empty() {
            let names: Vec<&str> = self.unknown.keys().map(String::as_str).collect();
            return Err(bad(format!(
                "unknown field {}; a line takes text, kind and item, and nothing was written",
                names.join(", ")
            )));
        }
        let mut note = store::Line::new(ms, self.text.trim(), source);
        if let Some(k) = clean(&self.kind) {
            let k = k.to_ascii_lowercase();
            if !store::NOTE_KINDS.contains(&k.as_str()) {
                return Err(bad(format!("unknown kind {k:?}; one of {}", store::NOTE_KINDS.join(", "))));
            }
            note.kind = k;
        }
        Ok(note)
    }
}

async fn session_line(Ax(app): Ax<Shared>, Path(sid): Path<String>, Json(b): Json<LineBody>) -> ApiResult {
    let now = now_ms();
    let today = LocalDays.date(now);
    let mut note = b.note(now, "agent")?;
    note.session_id = Some(sid.clone());
    let target = clean(&b.item);
    let landed = app.db.write(|st| -> Result<Option<Value>, ApiError> {
        if !st.sessions.contains_key(&sid) {
            return Ok(None);
        }
        if let Some(t) = &target {
            let id = st.items.get(t).map(|i| i.id.clone()).or_else(|| st.item_by_key(t).map(|i| i.id.clone()));
            let id = id.ok_or_else(|| missing(format!("no work item {t:?}: not an issue key or a desk item id on any desk; nothing was written")))?;
            let nid = st.add_note(&id, &today, note.clone());
            return Ok(Some(json!({ "tile": format!("{id}@{today}"), "note_id": nid })));
        }
        let sess = st.sessions.get_mut(&sid).expect("checked above");
        Ok(match sess.item_id.clone() {
            Some(item) => {
                let id = st.add_note(&item, &today, note);
                Some(json!({ "tile": format!("{item}@{today}"), "note_id": id }))
            }
            None => {
                sess.held_lines.push(note);
                Some(json!({ "held": true, "note": "the session has no work item yet; the line lands when it gets one" }))
            }
        })
    })?;
    landed.map(Json).ok_or_else(|| missing("the desk has not seen this session"))
}

/// An agent takes back a line its own session wrote, behind
/// `desk_remove_line` (decision 85): by note id, only while its tile is
/// unsent, and never another session's.
async fn session_unline(Ax(app): Ax<Shared>, Path((sid, nid)): Path<(String, String)>) -> ApiResult {
    let now = now_ms();
    let tile = app.db.update(|st| {
        let r = if st.sessions.contains_key(&sid) {
            st.remove_session_line(&sid, &nid, now).map_err(|e| match e {
                store::UnlineError::NoSuchLine => missing(format!("no line {nid:?} on any tile of this desk")),
                store::UnlineError::NotYours => ApiError(StatusCode::FORBIDDEN, "that line was written by another session, or by the user; only the session that wrote a line takes it back".into()),
                store::UnlineError::Sent => bad("that line's tile is already sent to Clockify, folded or discarded, so the line is part of a record and stays; add a correcting line instead"),
            })
        } else {
            Err(missing("the desk has not seen this session"))
        };
        let removed = r.is_ok();
        (r, removed)
    })?;
    Ok(Json(json!({ "removed": nid, "tile": tile })))
}

/// An agent's standing note on the desk whose notes its session's last start
/// gave it, else the one it belongs to now (decision 74), behind
/// `desk_add_desk_note`. Written at once: the user edits or deletes it on the
/// Desk tab.
async fn session_desk_note(Ax(app): Ax<Shared>, Path(sid): Path<String>, Json(b): Json<DeskNoteBody>) -> Result<(StatusCode, Json<Value>), ApiError> {
    let now = now_ms();
    let out = app.db.update(|st| {
        let r = (|| {
            let sess = st.sessions.get(&sid).ok_or_else(|| missing("the desk has not seen this session"))?;
            if st.shut_out(sess) {
                return Err(bad("a hidden session, or one under an ignored path, belongs to no desk and adds no desk notes"));
            }
            let desk = st.notes_desk(&sid).ok_or_else(|| {
                bad("this session belongs to no desk: no desk's repos hold its folder, and its work item, if any, has no desk")
            })?;
            let note = st.add_desk_note(&desk, &b.text, "agent", Some(&sid), now).map_err(desk_note_error)?;
            Ok::<_, ApiError>(json!({ "desk_id": desk, "note": note }))
        })();
        let stored = r.is_ok();
        (r, stored)
    })?;
    Ok((StatusCode::CREATED, Json(out)))
}

// ---------------------------------------------------------------- tiles

fn split_tile_id(id: &str) -> Result<(String, String), ApiError> {
    let (i, d) = id.rsplit_once('@').ok_or_else(|| bad("a tile id is <item>@<date>"))?;
    if !store::is_date(d) {
        return Err(bad("a tile id is <item>@<YYYY-MM-DD>"));
    }
    Ok((i.to_string(), d.to_string()))
}

fn require_open(st: &State, id: &str) -> Result<(), ApiError> {
    match st.tiles.get(id).map(|t| t.status.clone()) {
        Some(TileStatus::Approved) => Err(bad("this tile is already in Clockify")),
        Some(TileStatus::Discarded) => Err(bad("this tile was discarded")),
        Some(TileStatus::Folded) => Err(bad("this tile was folded into a later one")),
        _ => Ok(()),
    }
}

/// [`require_open`], or an approved tile's continuation (decision 64):
/// `true` when the route acts on the continuation.
fn require_waiting(st: &State, id: &str) -> Result<bool, ApiError> {
    let (item, date) = split_tile_id(id)?;
    if st.more(&item, &date).is_some() {
        return Ok(true);
    }
    require_open(st, id).map(|_| false)
}

async fn tile_line(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<LineBody>) -> ApiResult {
    let (item, date) = split_tile_id(&id)?;
    let note = b.note(now_ms(), "user")?;
    app.db.write(|st| {
        require_waiting(st, &id)?;
        st.add_note(&item, &date, note);
        Ok::<_, ApiError>(())
    })?;
    Ok(Json(app.db.read(|st| tile_json(st, &item, &date))))
}

#[derive(Deserialize)]
struct TilePatch {
    #[serde(default)]
    note: Option<String>,
    /// Absent leaves the override alone; a number sets it; `null` clears it
    /// so the tile goes back to computed hours (decision 61).
    #[serde(default, deserialize_with = "some_or_null")]
    hours: Option<Option<f64>>,
    #[serde(default)]
    target: Option<TimeTarget>,
}

fn some_or_null<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<f64>>, D::Error> {
    Option::<f64>::deserialize(d).map(Some)
}

async fn patch_tile(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<TilePatch>) -> ApiResult {
    let (item, date) = split_tile_id(&id)?;
    if b.hours.flatten().is_some_and(|h| !(0.0..=24.0).contains(&h)) {
        return Err(bad("hours must be between 0 and 24"));
    }
    app.db.write(|st| {
        let more = require_waiting(st, &id)?;
        if !st.items.contains_key(&item) {
            return Err(missing("no such work item"));
        }
        let t = st.tile_mut(&item, &date);
        // A continuation edits the entry it adds to, whose project stays.
        if more {
            if let Some(n) = b.note {
                t.more_note = Some(n);
            }
            if let Some(h) = b.hours {
                t.more_hours = h;
            }
            return Ok(());
        }
        if let Some(n) = b.note {
            t.note = Some(n);
        }
        if let Some(h) = b.hours {
            t.hours_override = h;
        }
        if let Some(h) = b.target {
            t.target = Some(h);
        }
        Ok(())
    })?;
    Ok(Json(app.db.read(|st| tile_json(st, &item, &date))))
}

async fn cached_targets(app: &App) -> Result<Vec<tracker::Target>, ApiError> {
    let now = now_ms();
    if let Some((at, t)) = &app.cache.lock().expect("cache").time_targets {
        if now - at < 10 * 60_000 {
            return Ok(t.clone());
        }
    }
    let conns = Connectors::load()?;
    if conns.clockify.is_empty() {
        return Err(bad("no Clockify account is connected; add a Clockify API key on the Desk tab first"));
    }
    let t = tracker::targets(&conns.clockify).await?;
    app.cache.lock().expect("cache").time_targets = Some((now, t.clone()));
    Ok(t)
}

async fn cached_recent(app: &App) -> Vec<Value> {
    let now = now_ms();
    if let Some((at, r)) = &app.cache.lock().expect("cache").time_recent {
        if now - at < 10 * 60_000 {
            return r.clone();
        }
    }
    let Ok(conns) = Connectors::load() else { return vec![] };
    let r = tracker::recent_entries(&conns.clockify, 45).await.map(|e| e.entries).unwrap_or_default();
    app.cache.lock().expect("cache").time_recent = Some((now, r.clone()));
    r
}

async fn time_targets(Ax(app): Ax<Shared>) -> ApiResult {
    Ok(Json(json!({ "targets": cached_targets(&app).await? })))
}

pub fn polish_prompt(item_label: &str, date: &str, hours: f64, lines: &[store::Line], targets: &[tracker::Target], recent: &[Value]) -> String {
    let mut p = format!(
        "Work item: {item_label}\nDate: {date}, about {hours:.2} hours.\n\nWhat was done, from the day's notes \
         (commits, milestones, findings, decisions, handoffs, to-dos, and the memory files the sessions kept):\n"
    );
    if lines.is_empty() {
        p.push_str("- (no notes were recorded; write from the work item alone)\n");
    }
    // The newest 60: a busy day's end — its handoff, its to-dos — is what
    // must not fall off.
    let skip = lines.len().saturating_sub(60);
    if skip > 0 {
        p.push_str(&format!("- ({skip} earlier notes left out)\n"));
    }
    for l in lines.iter().skip(skip) {
        match l.kind.as_str() {
            "done" => p.push_str(&format!("- [{}] {}\n", l.source, l.text)),
            "memory" => {
                let name = l.source_path.as_deref().and_then(|p| p.rsplit('/').next()).unwrap_or("memory");
                let flat = l.text.split_whitespace().collect::<Vec<_>>().join(" ");
                p.push_str(&format!("- [memory file {name}, as it stood] {}\n", crate::brief::cut(&flat, 800)));
            }
            k => p.push_str(&format!("- [{k}] {}\n", l.text)),
        }
    }
    if targets.is_empty() {
        p.push_str(
            "\nWrite `note`: one or two plain sentences in the past tense saying what was done, the way a \
             consultant writes a timesheet line — concrete, no filler, no hype. Start with the issue key \
             when there is one. Reply with exactly one JSON object: {\"note\": \"...\"}",
        );
        return p;
    }
    p.push_str("\nClockify projects and tasks this person can log to (workspace_id / project_id / task_id, - for no task: client / project / task):\n");
    for t in targets.iter().take(80) {
        p.push_str(&format!(
            "- {} / {} / {}: {} / {} / {}\n",
            t.workspace_id,
            t.project_id,
            t.task_id.as_deref().unwrap_or("-"),
            t.client_name,
            t.project_name,
            if t.task_name.is_empty() { "no task" } else { t.task_name.as_str() }
        ));
    }
    if !recent.is_empty() {
        p.push_str("\nTheir recent entries, for how similar work was filed:\n");
        for e in recent.iter().take(40) {
            p.push_str(&format!(
                "- {} / {} / {}: {}\n",
                e["workspace_id"].as_str().unwrap_or("-"),
                e["project_id"].as_str().unwrap_or("-"),
                e["task_id"].as_str().unwrap_or("-"),
                e["notes"].as_str().unwrap_or("").chars().take(140).collect::<String>()
            ));
        }
    }
    p.push_str(
        "\nWrite `note`: one or two plain sentences in the past tense saying what was done, the way a \
         consultant writes a timesheet line — concrete, no filler, no hype. Start with the issue key \
         when there is one. Pick the workspace_id, project_id and task_id the time belongs to, from the \
         list only, with task_id null for a row whose task is -. Reply with exactly one JSON object: \
         {\"note\": \"...\", \"workspace_id\": \"...\", \"project_id\": \"...\", \"task_id\": null}",
    );
    p
}

async fn polish_tile(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let (item, date) = split_tile_id(&id)?;
    let (label, hours, lines, more) = app.db.read(|st| {
        let more = require_waiting(st, &id)?;
        let w = st.items.get(&item).ok_or_else(|| missing("no such work item"))?;
        let label = match &w.issue {
            Some(r) => format!("{} {} (Linear issue)", r.key, r.title),
            None => format!("{} (no Linear issue)", w.title),
        };
        let t = tile_json(st, &item, &date);
        // A continuation's note replaces the entry's, so it covers the day's
        // whole entry, the hours already in it included (decision 64).
        let hours = t["hours"].as_f64().unwrap_or(0.0) + t["entry_hours"].as_f64().unwrap_or(0.0);
        // That day's notes of every kind (proposal 43).
        let lines = st.day_notes(&item, &date, &LocalDays);
        Ok::<_, ApiError>((label, hours, lines, more))
    })?;
    let (desk_target, _) = app.db.read(|st| st.tile_target(&item, &date));
    let (targets, recent) = if desk_target.is_some() || more {
        (vec![], vec![])
    } else {
        (cached_targets(&app).await?, cached_recent(&app).await)
    };
    let prompt = polish_prompt(&label, &date, hours, &lines, &targets, &recent);
    let reply = claude::ask(
        "You write Clockify timesheet notes and choose the Clockify project and task time belongs to. Reply with one JSON object and nothing else.",
        &prompt,
        &app.model,
    )
    .await?;
    let v = claude::first_json_object(&reply).ok_or_else(|| ApiError(StatusCode::BAD_GATEWAY, format!("Claude replied without JSON: {reply}")))?;
    let note = v["note"].as_str().unwrap_or_default().trim().to_string();
    let pick = targets.iter().find(|t| {
        t.is(
            v["workspace_id"].as_str().unwrap_or_default(),
            v["project_id"].as_str().unwrap_or_default(),
            v["task_id"].as_str().filter(|x| !x.is_empty() && *x != "-"),
        )
    });
    app.db.write(|st| {
        let t = st.tile_mut(&item, &date);
        if more {
            if !note.is_empty() {
                t.more_note = Some(note.clone());
            }
            return;
        }
        if !note.is_empty() {
            t.note = Some(note.clone());
        }
        if let Some(p) = pick {
            t.target = Some(p.time_target());
        }
    });
    Ok(Json(app.db.read(|st| tile_json(st, &item, &date))))
}

fn approve_fallback_note(st: &State, item_id: &str, date: &str) -> String {
    let t = st.tiles.get(&format!("{item_id}@{date}"));
    let mut lines: Vec<&store::Line> = t.into_iter().chain(st.folded_into(item_id, date)).flat_map(|t| t.lines.iter()).collect();
    lines.sort_by_key(|l| l.ms);
    lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("; ")
}

/// A typed override sends what the person typed, so a gap that moved under
/// it is the one thing ✓ refuses over, once (decision 62); with no override
/// ✓ sends the fresh gap.
fn gap_moved_under_override(before: f64, after: f64, typed: Option<f64>) -> bool {
    typed.is_some() && (before - after).abs() > 0.005
}

const PAST_DAY_REFRESH_MS: i64 = 10 * 60_000;

fn past_days_due(st: &State, fetched: &HashMap<String, i64>, today: &str, now: i64) -> Vec<String> {
    let mut days: Vec<String> = st
        .tile_keys()
        .into_iter()
        .filter(|(i, d)| d.as_str() < today && st.waiting(i, d))
        .map(|(_, d)| d)
        .filter(|d| now - fetched.get(d).copied().unwrap_or(0) > PAST_DAY_REFRESH_MS)
        .collect();
    days.sort();
    days.dedup();
    days
}

async fn approve_tile(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let (item, date) = split_tile_id(&id)?;
    if app.db.read(|st| require_waiting(st, &id))? {
        return approve_more(&app, &id, &item, &date).await;
    }
    let before = app.db.read(|st| {
        require_open(st, &id)?;
        Ok::<_, ApiError>((tile_json(st, &item, &date)["computed_hours"].as_f64().unwrap_or(0.0), st.tiles.get(&id).and_then(|t| t.hours_override)))
    })?;
    if let Err(e) = refresh_logged(&app, &date).await {
        tracing::warn!("re-reading Clockify for {date} before the entry: {e:#}");
    }
    let (target, note, hours, seconds, issue_key, first_ms) = app.db.read(|st| {
        require_open(st, &id)?;
        let t = st.tiles.get(&id);
        let target = st.tile_target(&item, &date).0.ok_or_else(|| bad("pick a Clockify project first, or Polish to have Claude guess one"))?;
        let note = t
            .and_then(|t| t.note.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| approve_fallback_note(st, &item, &date));
        let j = tile_json(st, &item, &date);
        let issue_key = st.items.get(&item).and_then(|i| i.issue.as_ref()).map(|i| i.key.clone());
        Ok::<_, ApiError>((target, note, j["hours"].as_f64().unwrap_or(0.0), j["seconds"].as_i64().unwrap_or(0), issue_key, st.first_activity_ms(&item, &date)))
    })?;
    let after = app.db.read(|st| tile_json(st, &item, &date)["computed_hours"].as_f64().unwrap_or(0.0));
    if gap_moved_under_override(before.0, after, before.1) {
        return Err(bad(format!(
            "Clockify changed for {date} since this tile was read: the gap is now {after:.2} h, was {:.2} h, and you typed {:.2} h; check the hours and press send again",
            before.0,
            before.1.unwrap_or(0.0)
        )));
    }
    if hours <= 0.0 {
        return Err(bad("this tile has no time; set its hours before sending it"));
    }
    let conns = Connectors::load()?;
    let now = now_ms();
    let start = tracker::entry_start_ms(first_ms, tracker::day_bounds_ms(&date)?, hours, now);
    let description = tracker::description(&note, issue_key.as_deref());
    let entry = tracker::create_entry(&conns.clockify, &target, start, hours, &description).await?;
    app.db.write(|st| {
        let t = st.tile_mut(&item, &date);
        t.status = TileStatus::Approved;
        t.entry_id = Some(entry.clone());
        t.acted_ms = Some(now);
        t.final_seconds = Some(seconds);
        t.note = Some(description);
        t.sent_hours = Some(hours);
    });
    settle_after_send(&app, &item, &date).await;
    Ok(Json(json!({ "entry_id": entry, "hours": hours })))
}

async fn settle_after_send(app: &App, item: &str, date: &str) {
    if let Err(e) = refresh_logged(app, date).await {
        tracing::warn!("re-reading Clockify after the entry: {e:#}");
    }
    app.db.write(|st| {
        let h = st.tracked_hours(item, date);
        st.tile_mut(item, date).logged_at_send = Some(h);
    });
}

/// ✓ on a continuation (decision 64): its hours go onto the entry the first
/// ✓ made, which takes the continuation's note — or keeps its own, with the
/// lines taken since appended.
async fn approve_more(app: &App, id: &str, item: &str, date: &str) -> ApiResult {
    let before = app.db.read(|st| {
        let j = tile_json(st, item, date);
        (j["computed_hours"].as_f64().unwrap_or(0.0), st.tiles.get(id).and_then(|t| t.more_hours))
    });
    if let Err(e) = refresh_logged(app, date).await {
        tracing::warn!("re-reading Clockify for {date} before the entry: {e:#}");
    }
    let (workspace, entry, added, total, note, seconds) = app.db.read(|st| {
        if !require_waiting(st, id)? {
            return Err(bad("this tile has no time since it was sent"));
        }
        let t = &st.tiles[id];
        let entry = t.entry_id.clone().ok_or_else(|| bad("this tile's Clockify entry is unknown: it was sent before the desk moved to Clockify"))?;
        let workspace = st
            .own_entry(item, date)
            .map(|e| e.workspace_id.clone())
            .or(st.tile_target(item, date).0.map(|h| h.workspace_id))
            .ok_or_else(|| bad("this tile's Clockify workspace is unknown"))?;
        let j = tile_json(st, item, date);
        let added = j["hours"].as_f64().unwrap_or(0.0);
        let total = ((j["entry_hours"].as_f64().unwrap_or(0.0) + added) * 100.0).round() / 100.0;
        let note = t.more_note.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| {
            let new: Vec<&str> = j["lines"].as_array().into_iter().flatten().filter_map(|l| l["text"].as_str()).collect();
            let sent = t.note.clone().unwrap_or_default();
            [sent.as_str()].into_iter().chain(new).filter(|s| !s.trim().is_empty()).collect::<Vec<_>>().join("; ")
        });
        let issue_key = st.items.get(item).and_then(|i| i.issue.as_ref()).map(|i| i.key.clone());
        let note = tracker::description(&note, issue_key.as_deref());
        Ok::<_, ApiError>((workspace, entry, added, total, note, st.live_seconds(item, date)))
    })?;
    let after = app.db.read(|st| tile_json(st, item, date)["computed_hours"].as_f64().unwrap_or(0.0));
    if gap_moved_under_override(before.0, after, before.1) {
        return Err(bad(format!(
            "Clockify changed for {date} since this tile was read: the time since the ✓ is now {after:.2} h, was {:.2} h, and you typed {:.2} h; check the hours and press send again",
            before.0,
            before.1.unwrap_or(0.0)
        )));
    }
    if added <= 0.0 {
        return Err(bad("this continuation has no time; set its hours before sending it"));
    }
    if total > 24.0 {
        return Err(bad(format!("the entry would hold {total:.2} h, more than a day")));
    }
    let conns = Connectors::load()?;
    tracker::update_entry(&conns.clockify, &workspace, &entry, Some(total), Some(&note)).await?;
    let now = now_ms();
    app.db.write(|st| {
        let t = st.tile_mut(item, date);
        t.acted_ms = Some(now);
        t.final_seconds = Some(seconds);
        t.note = Some(note);
        t.sent_hours = Some(total);
        t.more_hours = None;
        t.more_note = None;
    });
    settle_after_send(app, item, date).await;
    Ok(Json(json!({ "entry_id": entry, "hours": added, "entry_hours": total })))
}

async fn discard_tile(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let (item, date) = split_tile_id(&id)?;
    let now = now_ms();
    app.db.write(|st| {
        // ✕ on a continuation drops only the time since the ✓; the entry
        // and its record stay (decision 64).
        if require_waiting(st, &id)? {
            let seconds = st.live_seconds(&item, &date);
            let t = st.tile_mut(&item, &date);
            t.final_seconds = Some(seconds);
            t.more_hours = None;
            t.more_note = None;
            return Ok(());
        }
        let seconds = st.tile_seconds(&item, &date);
        let t = st.tile_mut(&item, &date);
        t.status = TileStatus::Discarded;
        t.acted_ms = Some(now);
        t.final_seconds = Some(seconds);
        Ok::<_, ApiError>(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct FoldBody {
    /// The date of the item's tile that takes this one's time and lines.
    into: String,
}

async fn fold_tile(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<FoldBody>) -> ApiResult {
    let (item, date) = split_tile_id(&id)?;
    let now = now_ms();
    app.db.write(|st| st.fold_tile(&item, &date, &b.into, now)).map_err(bad)?;
    Ok(Json(app.db.read(|st| tile_json(st, &item, &b.into))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveBody {
    /// The work item that takes the hours: its desk item id or issue key.
    to_item: String,
    /// Hours to move; 0 moves only the lines.
    #[serde(default)]
    hours: f64,
    /// Ids of this tile's own lines that go with the hours.
    #[serde(default)]
    lines: Vec<String>,
}

/// Move part of an open tile's hours, and named lines, to another item's
/// tile on the same day (decision 92). Answers both tiles.
async fn move_tile(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<MoveBody>) -> ApiResult {
    let (item, date) = split_tile_id(&id)?;
    let now = now_ms();
    let to = app.db.write(|st| {
        let t = b.to_item.trim();
        let to = st.items.get(t).map(|i| i.id.clone()).or_else(|| st.item_by_key(t).map(|i| i.id.clone()));
        let to = to.ok_or_else(|| missing(format!("no work item {t:?}: not an issue key or a desk item id on any desk; desk_create_item makes one from an issue key")))?;
        st.move_hours(&item, &to, &date, b.hours, &b.lines, now).map_err(bad)?;
        Ok::<_, ApiError>(to)
    })?;
    Ok(Json(app.db.read(|st| json!({ "from": tile_json(st, &item, &date), "to": tile_json(st, &to, &date) }))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HoursBody {
    /// A number types the tile's hours, `null` clears them back to computed.
    /// Required: serde refuses a missing field that has `deserialize_with`,
    /// so a slip clears nothing.
    #[serde(deserialize_with = "number_or_null")]
    hours: Option<f64>,
}

fn number_or_null<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Option::<f64>::deserialize(d)
}

/// An agent types an open tile's hours at the owner's ask, or clears them
/// (decision 93). The tile's item is a desk item id or an issue key.
/// Answers the tile.
async fn set_tile_hours(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<HoursBody>) -> ApiResult {
    let (item, date) = split_tile_id(&id)?;
    let hours = b.hours;
    let item = app.db.write(|st| {
        let t = item.trim();
        let w = st.items.get(t).map(|i| i.id.clone()).or_else(|| st.item_by_key(t).map(|i| i.id.clone()));
        let w = w.ok_or_else(|| missing(format!("no work item {t:?}: not an issue key or a desk item id on any desk; desk_create_item makes one from an issue key")))?;
        st.set_hours(&w, &date, hours).map_err(bad)?;
        Ok::<_, ApiError>(w)
    })?;
    Ok(Json(app.db.read(|st| tile_json(st, &item, &date))))
}

// ---------------------------------------------------------------- connectors

async fn list_connectors(Ax(app): Ax<Shared>) -> ApiResult {
    let conns = Connectors::load()?;
    let labels: Value = json!({
        "linear": conns.linear.iter().map(|a| &a.label).collect::<Vec<_>>(),
        "clockify": conns.clockify.iter().map(|a| &a.label).collect::<Vec<_>>(),
        "github": conns.github.iter().map(|a| &a.label).collect::<Vec<_>>(),
    });
    let status = app.cache.lock().expect("cache").connectors.clone();
    Ok(Json(json!({ "accounts": labels, "status": status })))
}

#[derive(Deserialize)]
struct AddConnector {
    kind: String,
    label: String,
    token: String,
}

async fn check_one(kind: &str, acct: &crate::connectors::Account) -> Value {
    let r: anyhow::Result<String> = match kind {
        "linear" => linear::whoami(acct).await,
        "clockify" => tracker::whoami(acct).await,
        "github" => github::whoami(acct).await,
        _ => Err(anyhow::anyhow!("unknown kind")),
    };
    match r {
        Ok(detail) => json!({ "kind": kind, "label": acct.label, "ok": true, "detail": detail }),
        Err(e) => json!({ "kind": kind, "label": acct.label, "ok": false, "detail": format!("{e:#}") }),
    }
}

/// A pasted token is checked against its service before it is kept, so a
/// typo is an error now rather than a silent empty card later.
async fn add_connector(Ax(app): Ax<Shared>, Json(b): Json<AddConnector>) -> ApiResult {
    // Before the token goes anywhere: `slack`, a kind removed in decision 66,
    // is refused by name rather than as a token its service rejected.
    if !crate::connectors::KINDS.contains(&b.kind.as_str()) {
        return Err(bad(format!("unknown connector kind {:?}; one of {}", b.kind, crate::connectors::KINDS.join(", "))));
    }
    let acct = crate::connectors::Account::new(b.label.trim(), b.token.trim());
    let check = check_one(&b.kind, &acct).await;
    if check["ok"].as_bool() != Some(true) {
        return Err(bad(format!("{} rejected that token: {}", b.kind, check["detail"].as_str().unwrap_or("?"))));
    }
    let mut conns = Connectors::load()?;
    conns.upsert(&b.kind, &acct.label, &acct.token).map_err(|e| bad(e.to_string()))?;
    conns.save()?;
    app.cache.lock().expect("cache").last_status_ms = 0;
    Ok(Json(check))
}

async fn remove_connector(Ax(app): Ax<Shared>, Path((kind, label)): Path<(String, String)>) -> ApiResult {
    let mut conns = Connectors::load()?;
    let removed = conns.remove(&kind, &label).map_err(|e| bad(e.to_string()))?;
    conns.save()?;
    app.cache.lock().expect("cache").last_status_ms = 0;
    Ok(Json(json!({ "removed": removed })))
}

// ---------------------------------------------------------------- Linear sign-in through its MCP server

/// A link outlives a slow login, not an abandoned one.
const SIGN_IN_LIFE_MS: i64 = 10 * 60_000;

#[derive(Deserialize)]
struct SignInBody {
    label: String,
}

/// Start a Linear sign-in through Linear's MCP server, for a workspace that
/// gives the user no API key (decision 68): `{url, state}`, the link for the
/// browser and what to ask `/linear/signin/{state}` about.
async fn start_linear_signin(Ax(app): Ax<Shared>, Json(b): Json<SignInBody>) -> ApiResult {
    let label = b.label.trim();
    if label.is_empty() {
        return Err(bad("a sign-in needs a name for the account, e.g. the workspace"));
    }
    let redirect = format!("http://127.0.0.1:{}/oauth/linear/callback", crate::paths::port());
    let client_id = linear_mcp::register(&redirect).await?;
    let (verifier, challenge) = linear_mcp::pkce()?;
    let state = crate::paths::random_hex(16)?;
    let url = linear_mcp::authorize_url(&client_id, &redirect, &challenge, &state);
    let now = now_ms();
    let mut cache = app.cache.lock().expect("cache");
    cache.signins.retain(|_, s| now - s.started_ms < SIGN_IN_LIFE_MS);
    let signin = SignIn { label: label.into(), client_id, verifier, redirect, started_ms: now, outcome: None };
    cache.signins.insert(state.clone(), signin);
    Ok(Json(json!({ "url": url, "state": state })))
}

/// `{status, label, detail}`: `waiting` until the browser comes back, then
/// `ok` with the account's check or `failed` with why; 404 once expired.
async fn linear_signin_status(Ax(app): Ax<Shared>, Path(state): Path<String>) -> ApiResult {
    let now = now_ms();
    let cache = app.cache.lock().expect("cache");
    let s = cache
        .signins
        .get(&state)
        .filter(|s| now - s.started_ms < SIGN_IN_LIFE_MS)
        .ok_or_else(|| missing("no such sign-in, or it expired"))?;
    Ok(Json(match &s.outcome {
        None => json!({ "status": "waiting", "label": s.label }),
        Some(Ok(d)) => json!({ "status": "ok", "label": s.label, "detail": d }),
        Some(Err(e)) => json!({ "status": "failed", "label": s.label, "detail": e }),
    }))
}

/// Where Linear sends the browser back. Outside the bearer, which a browser
/// cannot carry: only a state this desk handed out, unused and under 10
/// minutes old, does anything, and the code it brings is worthless without
/// the PKCE verifier that never left the desk.
async fn linear_signin_callback(Ax(app): Ax<Shared>, Query(q): Query<HashMap<String, String>>) -> axum::response::Html<String> {
    let now = now_ms();
    let state = q.get("state").cloned().unwrap_or_default();
    let pending = {
        let mut cache = app.cache.lock().expect("cache");
        cache
            .signins
            .get_mut(&state)
            .filter(|s| !s.verifier.is_empty() && now - s.started_ms < SIGN_IN_LIFE_MS)
            .map(|s| (s.label.clone(), s.client_id.clone(), std::mem::take(&mut s.verifier), s.redirect.clone()))
    };
    let Some((label, client_id, verifier, redirect)) = pending else {
        return signin_page(false, "This sign-in link is unknown, used or expired. Start again from the Desk tab's Connectors.");
    };
    let outcome = finish_signin(&label, &client_id, &verifier, &redirect, &q, now).await.map_err(|e| format!("{e:#}"));
    let page = match &outcome {
        Ok(d) => signin_page(true, &format!("Linear / {label} is connected: {d}. You can close this tab.")),
        Err(e) => signin_page(false, &format!("Linear / {label} did not connect: {e}")),
    };
    let mut cache = app.cache.lock().expect("cache");
    if let Some(s) = cache.signins.get_mut(&state) {
        s.outcome = Some(outcome);
    }
    cache.last_status_ms = 0;
    page
}

/// The code for a token, checked against the server before it is kept, as a
/// pasted token is.
async fn finish_signin(
    label: &str,
    client_id: &str,
    verifier: &str,
    redirect: &str,
    q: &HashMap<String, String>,
    now: i64,
) -> anyhow::Result<String> {
    if let Some(err) = q.get("error") {
        anyhow::bail!("Linear answered {}", q.get("error_description").unwrap_or(err));
    }
    let code = q.get("code").ok_or_else(|| anyhow::anyhow!("Linear sent no code back"))?;
    let (token, grant) = linear_mcp::exchange(client_id, redirect, code, verifier, now).await?;
    let acct = crate::connectors::Account { label: label.into(), token, mcp: Some(grant) };
    let detail = linear::whoami(&acct).await?;
    let mut conns = Connectors::load()?;
    conns.put("linear", acct)?;
    conns.save()?;
    Ok(detail)
}

fn signin_page(ok: bool, msg: &str) -> axum::response::Html<String> {
    let msg = msg.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let title = if ok { "Signed in" } else { "Not signed in" };
    axum::response::Html(format!(
        "<!doctype html><meta charset=\"utf-8\"><title>EmbArch Desk</title>\
         <body style=\"font-family:system-ui,sans-serif;max-width:40em;margin:3em auto;padding:0 16px\">\
         <h1>{title}</h1><p>{msg}</p></body>"
    ))
}

// ---------------------------------------------------------------- ignore list

async fn get_ignore(Ax(app): Ax<Shared>) -> ApiResult {
    Ok(Json(json!({ "paths": app.db.read(|st| st.ignore.clone()) })))
}

#[derive(Deserialize)]
struct IgnoreBody {
    paths: Vec<String>,
}

async fn put_ignore(Ax(app): Ax<Shared>, Json(b): Json<IgnoreBody>) -> ApiResult {
    let paths: Vec<String> = b
        .paths
        .iter()
        .map(|p| p.trim().trim_end_matches('/').to_string())
        .filter(|p| p.starts_with('/'))
        .collect();
    app.db.write(|st| {
        st.ignore = paths.clone();
        // A session already running under a newly ignored path stops counting now.
        for s in st.sessions.values_mut() {
            if store::is_ignored(&s.cwd, &paths) && s.item_id.is_none() {
                s.ignored = true;
                s.spans.clear();
            }
        }
    });
    Ok(Json(json!({ "paths": paths })))
}


fn linear_accounts() -> Result<Vec<crate::connectors::Account>, ApiError> {
    let c = Connectors::load()?;
    if c.linear.is_empty() {
        return Err(bad("no Linear workspace is connected; add a Linear API key, or sign in through Linear's MCP, on the Desk tab"));
    }
    Ok(c.linear)
}

/// `skip` is how many of the newest comments to pass over, to read older ones.
#[derive(Default, serde::Deserialize)]
struct IssueQuery {
    #[serde(default)]
    skip: usize,
}

async fn linear_issue(Ax(app): Ax<Shared>, headers: HeaderMap, Path(key): Path<String>, Query(q): Query<IssueQuery>) -> ApiResult {
    let accounts = linear_accounts()?;
    match linear::read_issue(&accounts, key.trim(), q.skip).await {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(key_error(&app, &headers, &accounts, key.trim(), e).await),
    }
}

#[derive(serde::Deserialize)]
struct FileBody {
    url: String,
}

#[derive(serde::Deserialize)]
struct BlockedByBody {
    by: Vec<String>,
}

/// Record that each issue of `by` blocks `key`, straight through like a status
/// move, and answer `key`'s blockers after: the fleet holds a blocked issue in
/// Fleet Ready until every blocker is Done.
async fn linear_issue_blocked_by(Ax(app): Ax<Shared>, headers: HeaderMap, Path(key): Path<String>, Json(b): Json<BlockedByBody>) -> ApiResult {
    let accounts = linear_accounts()?;
    if b.by.is_empty() {
        return Err(bad("by: name at least one blocking issue"));
    }
    match linear::add_blockers(&accounts, key.trim(), &b.by).await {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(key_error(&app, &headers, &accounts, key.trim(), e).await),
    }
}

/// One file an issue lists (decision 81); any other link is refused.
async fn linear_issue_file(Ax(app): Ax<Shared>, headers: HeaderMap, Path(key): Path<String>, Json(b): Json<FileBody>) -> ApiResult {
    let accounts = linear_accounts()?;
    match linear::read_file(&accounts, key.trim(), b.url.trim()).await {
        Ok(r) => Ok(Json(r.to_json())),
        Err(e) => Err(key_error(&app, &headers, &accounts, key.trim(), e).await),
    }
}

/// Who a call comes from (EMB-94): the session and folder a `DeskClient`
/// sends, or neither for the UI, a script or a terminal.
fn caller(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let read = |name: &str| {
        headers
            .get(name)
            .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    (read(crate::client::SESSION_HEADER), read(crate::client::CWD_HEADER))
}

/// The desk a call works on: its session's own, else the UI's
/// ([`State::caller_desk`]). `session` stands in for a call that names its
/// session in its body rather than its headers.
fn caller_desk(app: &App, headers: &HeaderMap, session: Option<&str>) -> Option<String> {
    let (sid, cwd) = caller(headers);
    app.db.read(|st| st.caller_desk(sid.as_deref().or(session), cwd.as_deref()))
}

/// The Linear scope of the desk a call works on; `None` searches everything.
fn caller_linear(app: &App, headers: &HeaderMap, session: Option<&str>) -> Option<store::LinearBinding> {
    let desk = caller_desk(app, headers, session)?;
    app.db.read(|st| st.desks.get(&desk).and_then(|d| d.linear.clone()))
}

async fn linear_mine(Ax(app): Ax<Shared>, headers: HeaderMap) -> ApiResult {
    let scope = caller_linear(&app, &headers, None);
    let (issues, truncated) = linear::my_issues(&linear_accounts()?, scope.as_ref()).await?;
    Ok(Json(json!({
        "scope": scope.as_ref().map(|b| b.scope_label()),
        "issues": issues,
        "truncated": truncated,
    })))
}

/// Every open issue in scope, assigned or not (decision 71).
async fn linear_open(Ax(app): Ax<Shared>, headers: HeaderMap) -> ApiResult {
    let scope = caller_linear(&app, &headers, None);
    let (issues, truncated) = linear::open_issues(&linear_accounts()?, scope.as_ref()).await?;
    Ok(Json(json!({
        "scope": scope.as_ref().map(|b| b.scope_label()),
        "issues": issues,
        "truncated": truncated,
    })))
}

/// An issue's team's states by key, for an issue with no card yet (decision 71).
async fn linear_issue_states(Path(key): Path<String>) -> ApiResult {
    let accounts = linear_accounts()?;
    let issue = linear::find_issue(&accounts, key.trim(), now_ms()).await?.ok_or_else(|| missing(format!("no issue {key}")))?;
    Ok(Json(json!({ "states": linear::states(&accounts, &issue).await? })))
}

#[derive(Deserialize)]
struct SearchBody {
    query: String,
}

async fn linear_search(Ax(app): Ax<Shared>, headers: HeaderMap, Json(b): Json<SearchBody>) -> ApiResult {
    if b.query.trim().is_empty() {
        return Err(bad("an empty search"));
    }
    let scope = caller_linear(&app, &headers, None);
    Ok(Json(json!({
        "scope": scope.as_ref().map(|b| b.scope_label()),
        "issues": linear::search(&linear_accounts()?, &b.query, scope.as_ref()).await?,
    })))
}

#[derive(Deserialize)]
struct StateListBody {
    team: String,
    state: String,
    #[serde(default)]
    project: Option<String>,
}

/// The Linear workspace a team list is confined to (EMB-127): the account
/// label the caller's desk follows. `None` on no desk, or on a desk with no
/// Linear binding, which reads any workspace, as `/linear/search` does.
fn list_workspace(app: &App, headers: &HeaderMap) -> Option<String> {
    caller_linear(app, headers, None).map(|l| l.account)
}

/// A team's issues in a named state (decision 79), only from the workspace
/// [`list_workspace`] names.
async fn linear_issues(Ax(app): Ax<Shared>, headers: HeaderMap, Json(b): Json<StateListBody>) -> ApiResult {
    if b.team.trim().is_empty() || b.state.trim().is_empty() {
        return Err(bad("a team key and a state name are both needed"));
    }
    let workspace = list_workspace(&app, &headers);
    let l = linear::issues_in_state(&linear_accounts()?, workspace.as_deref(), &b.team, &b.state, b.project.as_deref())
        .await
        .map_err(|e| bad(e.to_string()))?;
    let mut v = json!({
        "workspace": l.workspace, "team": l.team, "state": l.state, "project": b.project,
        "issues": l.issues, "truncated": l.truncated,
    });
    if l.truncated {
        v["note"] = json!(format!(
            "The list stopped at {} issues; older ones in this state are not returned.",
            linear::MINE_CAP
        ));
    }
    Ok(Json(v))
}

/// Archive an issue: HTTP only, for `fleet-linear.py archive-done`, never an
/// MCP tool. Archiving takes it out of the workspace's active count, which
/// Linear's free plan caps; it still reads by key.
async fn linear_archive(Ax(app): Ax<Shared>, headers: HeaderMap, Path(key): Path<String>) -> ApiResult {
    let accounts = linear_accounts()?;
    let key = key.trim();
    if let Err(e) = linear::archive(&accounts, key).await {
        return Err(key_error(&app, &headers, &accounts, key, e).await);
    }
    Ok(Json(json!({ "key": key, "archived": true })))
}

#[derive(Deserialize)]
struct StatusBody {
    key: String,
    status: String,
}

/// A status move by state name: straight through, like the card's dropdown.
async fn linear_status(Ax(app): Ax<Shared>, headers: HeaderMap, Json(b): Json<StatusBody>) -> ApiResult {
    let now = now_ms();
    let accounts = linear_accounts()?;
    let updated = match linear::set_state_by_name(&accounts, b.key.trim(), &b.status, now).await {
        Ok(u) => u,
        Err(e) => return Err(key_error(&app, &headers, &accounts, b.key.trim(), e).await),
    };
    let item_id = app.db.write(|st| {
        let id = st.item_by_key(&updated.key).map(|i| i.id.clone())?;
        if let Some(i) = st.items.get_mut(&id) {
            i.issue = Some(updated.clone());
            i.last_activity_ms = now;
        }
        Some(id)
    });
    // The index says so too until its next refresh, which a pass must not read as a move back.
    app.refs.set_issue_state(&updated.key, &updated.state_name, &updated.state_type);
    if let (Some(id), Some(suite)) = (item_id, crate::suite::Suite::from_env()) {
        note_state(&app, &suite, &id, &updated.state_type).await;
    }
    Ok(Json(json!({ "key": updated.key, "state": updated.state_name })))
}

#[derive(Deserialize)]
struct NewDraft {
    kind: String,
    #[serde(default)]
    issue_key: Option<String>,
    #[serde(default)]
    team_key: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    session_id: Option<String>,
    /// A `github_replies` draft's repository, `owner/name`, pull request and
    /// replies (one per review thread).
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    pr: Option<u64>,
    #[serde(default)]
    gh_replies: Vec<store::GhReply>,
    /// The name of the Project a new issue goes in, in `team_key`'s team.
    #[serde(default)]
    project: Option<String>,
    /// The comment a comment draft replies under (decision 75).
    #[serde(default)]
    reply_to: Option<String>,
    /// Replies posted under a comment draft, in order, by the same Send (75).
    #[serde(default)]
    replies: Vec<String>,
    #[serde(default)]
    images: Vec<images::Proposed>,
}

/// The id of the Project called `name` in team `team_key`, from
/// `linear::projects`' rows; otherwise a message naming what the team has.
fn project_id_named(projects: &[Value], team_key: &str, name: &str) -> Result<String, String> {
    let in_team = |p: &&Value| {
        p["teams"].as_array().into_iter().flatten().any(|t| t["key"].as_str().is_some_and(|k| k.eq_ignore_ascii_case(team_key)))
    };
    let mine: Vec<&Value> = projects.iter().filter(in_team).collect();
    if let Some(id) = mine.iter().find(|p| p["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))).and_then(|p| p["id"].as_str()) {
        return Ok(id.to_string());
    }
    let names: Vec<&str> = mine.iter().filter_map(|p| p["name"].as_str()).collect();
    Err(format!("team {team_key} has no Project {name:?}; it has: {}", names.join(", ")))
}

fn clean(s: &Option<String>) -> Option<String> {
    s.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
}

/// An agent's proposed comment or issue. Nothing is sent: it waits on the
/// Desk tab for the user's Send, as they leave it.
async fn create_draft(Ax(app): Ax<Shared>, headers: HeaderMap, Json(b): Json<NewDraft>) -> ApiResult {
    let now = now_ms();
    let issue_key = clean(&b.issue_key).map(|k| k.to_ascii_uppercase());
    let desk_linear = caller_linear(&app, &headers, clean(&b.session_id).as_deref());
    let named_team = clean(&b.team_key).map(|k| k.to_ascii_uppercase());
    // A new issue with no team named goes into the session's desk's project.
    let project_id = if b.kind == "linear_issue" && named_team.is_none() {
        desk_linear.as_ref().map(|l| l.project_id.clone()).filter(|p| !p.is_empty())
    } else {
        None
    };
    let team_key = named_team.or_else(|| desk_linear.as_ref().filter(|_| b.kind == "linear_issue").map(|l| l.team_key.clone()).filter(|k| !k.is_empty()));
    let title = clean(&b.title);
    // A Project named outright wins over the desk's, and needs a team to look in.
    let project_id = match clean(&b.project).filter(|_| b.kind == "linear_issue") {
        Some(name) => {
            let Some(team) = team_key.as_deref() else { return Err(bad("a project needs a team_key")) };
            let projects = linear::projects(&linear_accounts()?).await?;
            Some(project_id_named(&projects, team, &name).map_err(bad)?)
        }
        None => project_id,
    };
    match b.kind.as_str() {
        "linear_comment" | "linear_edit" if issue_key.is_none() => return Err(bad(format!("a {} draft needs issue_key", b.kind))),
        "linear_issue" if team_key.is_none() || title.is_none() => {
            return Err(bad("an issue draft needs a title, and a team_key when this session is on no desk"))
        }
        "linear_edit" if title.is_none() && b.body.trim().is_empty() => {
            return Err(bad("an edit draft needs a new title, a new description or both"))
        }
        "linear_comment" | "linear_issue" | "linear_edit" => {}
        "github_replies" => {}
        k => return Err(bad(format!("unknown draft kind {k:?}; linear_comment, linear_issue, linear_edit or github_replies"))),
    }
    let (repo, pr, gh_replies) = if b.kind == "github_replies" {
        github_replies_shape(b.repo.as_deref(), b.pr, &b.gh_replies).map_err(bad)?
    } else {
        (None, None, vec![])
    };
    if b.body.trim().is_empty() && b.kind == "linear_comment" && b.images.is_empty() {
        return Err(bad("an empty comment"));
    }
    let reply_to = clean(&b.reply_to);
    if b.kind != "linear_comment" && (reply_to.is_some() || !b.replies.is_empty()) {
        return Err(bad("only a comment draft takes reply_to or replies"));
    }
    if b.replies.iter().any(|r| r.trim().is_empty()) {
        return Err(bad("an empty reply"));
    }
    if !b.images.is_empty() && !takes_images(&b.kind) {
        return Err(bad("only a comment or issue draft takes images"));
    }
    let checked = images::check_all(&b.images).map_err(bad)?;
    let replies: Vec<String> = b.replies.iter().map(|r| r.trim().to_string()).collect();
    let texts: Vec<&str> = std::iter::once(b.body.trim()).chain(replies.iter().map(String::as_str)).collect();
    if let Some(n) = images::dangling(&texts, checked.len()) {
        return Err(bad(images::dangling_message(n, checked.len())));
    }
    let body = images::place_unnamed(b.body.trim(), &replies, checked.len());
    // An edit remembers the description it was drafted against, so a Send
    // after someone else changed the issue cannot overwrite their change.
    let base = match (b.kind.as_str(), issue_key.as_deref()) {
        ("linear_edit", Some(k)) => Some(described(&linear::read_issue(&linear_accounts()?, k, 0).await?)),
        _ => None,
    };
    let id = app.db.write(|st| st.new_id("d"));
    let stored = images::store(app.db.dir(), &id, checked).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("the images could not be kept with the draft: {e:#}")))?;
    app.db.write(|st| {
        let item_id = issue_key
            .as_deref()
            .and_then(|k| st.item_by_key(k).map(|i| i.id.clone()))
            .or_else(|| b.session_id.as_deref().and_then(|s| st.sessions.get(s)).and_then(|s| s.item_id.clone()));
        let first_text = if b.kind == "github_replies" { store::render_replies(&gh_replies) } else { body.clone() };
        st.drafts.insert(
            id.clone(),
            store::Draft {
                id: id.clone(),
                kind: b.kind.clone(),
                issue_key,
                team_key,
                title,
                body: body.clone(),
                item_id,
                created_ms: now,
                status: "open".into(),
                url: None,
                project_id,
                reply_to,
                replies,
                base,
                repo,
                pr,
                gh_replies,
                agent_body: Some(body.clone()),
                versions: vec![store::DraftVersion { n: 1, by: "agent".into(), at_ms: now, text: first_text }],
                images: stored,
            },
        );
    });
    // A desk set to write directly sends what the agent proposed at once;
    // any other desk leaves it waiting (the invariant: no agent tool sends
    // a draft unless the desk's owner turned that on).
    if app.db.read(|st| st.settings.direct_writes) {
        let Json(sent) = send_draft(Ax(app), Path(id.clone())).await?;
        let mut v = json!({ "draft_id": id, "status": "sent", "url": sent["url"] });
        if let Some(c) = sent.get("comment_id") {
            v["comment_id"] = c.clone();
        }
        return Ok(Json(v));
    }
    let mut v = json!({ "draft_id": id, "status": "waiting for the user's Send on the Desk tab; nothing was posted" });
    let listed = app.db.read(|st| st.drafts.get(&id).map(|d| image_rows(&d.images)).unwrap_or_default());
    if !listed.is_empty() {
        v["images"] = json!(listed);
    }
    Ok(Json(v))
}

fn takes_images(kind: &str) -> bool {
    matches!(kind, "linear_comment" | "linear_issue")
}

fn image_rows(list: &[store::DraftImage]) -> Vec<Value> {
    list.iter().map(|i| json!({ "placeholder": images::placeholder(i.n), "name": i.name, "alt": i.alt, "size": i.size, "mime": i.mime })).collect()
}

/// The shape of a `github_replies` draft, checked before it is stored: an
/// `owner/name` repository, a PR number and at least one non-empty reply.
type GhShape = (Option<String>, Option<u64>, Vec<store::GhReply>);

fn github_replies_shape(repo: Option<&str>, pr: Option<u64>, replies: &[store::GhReply]) -> Result<GhShape, String> {
    let repo = repo.map(str::trim).filter(|r| r.split('/').count() == 2 && r.split('/').all(|p| !p.is_empty())).ok_or("a github_replies draft needs repo as owner/name")?;
    let pr = pr.ok_or("a github_replies draft needs the pull request number")?;
    if replies.is_empty() {
        return Err("a github_replies draft needs at least one reply".into());
    }
    if replies.iter().any(|r| r.body.trim().is_empty()) {
        return Err("an empty reply".into());
    }
    let replies = replies.iter().map(|r| store::GhReply { comment_id: r.comment_id, body: r.body.trim().to_string(), url: None, agent_body: Some(r.body.trim().to_string()) }).collect();
    Ok((Some(repo.to_string()), Some(pr), replies))
}

/// The user's Send of a `github_replies` draft: every comment id is checked to
/// be a review comment on the PR before the first reply is posted, then each
/// body is posted in its comment's thread. A reply that fails leaves the
/// draft open with the URLs already posted kept, so the next Send posts only
/// the rest.
async fn send_github_replies(app: &Shared, accounts: &[crate::connectors::Account], api: &str, d: &store::Draft) -> ApiResult {
    let (Some(repo), Some(pr)) = (d.repo.as_deref(), d.pr) else { return Err(bad("a github_replies draft lost its repository or PR")) };
    if accounts.is_empty() {
        return Err(bad("no GitHub account is connected, and no gh login"));
    }
    let todo: Vec<(usize, u64, &str)> = d.gh_replies.iter().enumerate().filter(|(_, r)| r.url.is_none()).map(|(i, r)| (i, r.comment_id, r.body.as_str())).collect();
    let out = github::post_replies(accounts, api, repo, pr, &todo).await.map_err(|e| bad(e.to_string()))?;
    app.db.write(|st| {
        if let Some(x) = st.drafts.get_mut(&d.id) {
            for (i, url) in &out.posted {
                x.gh_replies[*i].url = Some(url.clone());
            }
            if out.error.is_none() {
                x.status = "sent".into();
                x.url = x.gh_replies.first().and_then(|r| r.url.clone());
            }
        }
    });
    if let Some(e) = out.error {
        return Err(ApiError(
            StatusCode::BAD_GATEWAY,
            format!("posted {} of {} replies on {repo}#{pr}; the rest stay as this draft: {e}", out.posted.len(), todo.len()),
        ));
    }
    let urls: Vec<String> = app.db.read(|st| st.drafts.get(&d.id).map(|x| x.gh_replies.iter().filter_map(|r| r.url.clone()).collect()).unwrap_or_default());
    Ok(Json(json!({ "url": urls.first(), "urls": urls })))
}

#[derive(Deserialize)]
struct DraftPatch {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    replies: Option<Vec<String>>,
    /// A `github_replies` draft's replies as edited on the tab.
    #[serde(default)]
    gh_replies: Option<Vec<store::GhReply>>,
}

/// An issue's description as `read_issue` gives it, none read as empty.
fn described(issue: &Value) -> String {
    issue["description"].as_str().unwrap_or_default().trim_end().to_string()
}

async fn patch_draft(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<DraftPatch>) -> ApiResult {
    app.db.write(|st| {
        let d = st.drafts.get_mut(&id).filter(|d| d.status == "open").ok_or_else(|| missing("no open draft with that id"))?;
        if let Some(t) = b.title {
            d.title = Some(t);
        }
        if let Some(body) = b.body {
            if body != d.body {
                d.push_version("owner", body.clone(), now_ms());
            }
            d.body = body;
        }
        if let Some(replies) = b.replies {
            // A reply emptied on the tab is one the user took out of the thread.
            d.replies = replies.into_iter().map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
        }
        if let Some(replies) = b.gh_replies.filter(|_| d.kind == "github_replies") {
            // One emptied on the tab is a thread the user took out of the batch.
            // The agent's version of a reply is the desk's to keep, not the tab's.
            let before = store::render_replies(&d.gh_replies);
            let kept = d.gh_replies.clone();
            d.gh_replies = replies
                .into_iter()
                .filter(|r| !r.body.trim().is_empty())
                .map(|r| store::GhReply { body: r.body.trim().to_string(), agent_body: kept.iter().find(|k| k.comment_id == r.comment_id).and_then(|k| k.agent_body.clone()), ..r })
                .collect();
            let after = store::render_replies(&d.gh_replies);
            if after != before {
                if d.versions.is_empty() {
                    d.versions = vec![store::DraftVersion { n: 1, by: "agent".into(), at_ms: d.created_ms, text: before }];
                }
                d.push_version("owner", after, now_ms());
            }
        }
        Ok::<_, ApiError>(())
    })?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct Revision {
    /// A `github_replies` draft's reply to replace, by its review comment id.
    #[serde(default)]
    comment_id: Option<u64>,
    /// The heading whose section is replaced; omit it to append.
    #[serde(default)]
    section: Option<String>,
    /// The new text of the section, or the text to append.
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Option<Vec<images::Proposed>>,
}

/// A session's revision of its own pending draft (EMB-165): applied to the
/// agent version and, where the owner left the spot alone, to the owner's
/// body. A revision the owner's edit stands in the way of is a 409 naming
/// what collided, and changes nothing.
async fn revise_draft(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<Revision>) -> ApiResult {
    if b.text.trim().is_empty() && b.images.is_none() {
        return Err(bad("an empty revision"));
    }
    if b.comment_id.is_some() && b.section.is_some() {
        return Err(bad("a reply is replaced whole: give comment_id or section, not both"));
    }
    let change = match (b.text.trim().is_empty(), b.section.as_deref().map(str::trim).filter(|s| !s.is_empty())) {
        (true, _) => None,
        (false, Some(name)) => Some(draftedit::Change::Section { name, text: &b.text }),
        (false, None) => Some(draftedit::Change::Append(&b.text)),
    };
    let fresh = match &b.images {
        Some(list) => {
            let kind = app.db.read(|st| st.drafts.get(&id).filter(|d| d.status == "open").map(|d| d.kind.clone())).ok_or_else(|| missing("no open draft with that id"))?;
            if !takes_images(&kind) {
                return Err(bad("only a comment or issue draft takes images"));
            }
            let checked = images::check_all(list).map_err(bad)?;
            Some(images::store(app.db.dir(), &id, checked).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("the images could not be kept with the draft: {e:#}")))?)
        }
        None => None,
    };
    let out = app.db.write(|st| {
        let d = st.drafts.get_mut(&id).filter(|d| d.status == "open").ok_or_else(|| missing("no open draft with that id"))?;
        if d.kind == "github_replies" {
            return revise_reply(d, b.comment_id, b.text.trim()).map(|kept| (kept, vec![]));
        }
        if b.comment_id.is_some() {
            return Err(bad("comment_id names a reply of a github_replies draft; this draft has none"));
        }
        let agent = d.agent_body.clone().unwrap_or_else(|| d.body.clone());
        let (mut a, mut o) = match &change {
            Some(c) => draftedit::revise(&agent, &d.body, c).map_err(|r| match r {
                draftedit::Refusal::Section(m) => bad(m),
                c => ApiError(StatusCode::CONFLICT, c.message()),
            })?,
            None => (agent.clone(), d.body.clone()),
        };
        let count = fresh.as_ref().map_or(d.images.len(), Vec::len);
        let texts: Vec<&str> = std::iter::once(a.as_str()).chain(d.replies.iter().map(String::as_str)).collect();
        if let Some(n) = images::dangling(&texts, count) {
            return Err(bad(format!("{}; nothing was changed", images::dangling_message(n, count))));
        }
        a = images::place_unnamed(&a, &d.replies, count);
        o = images::place_unnamed(&o, &d.replies, count);
        let old = match &fresh {
            Some(list) => std::mem::replace(&mut d.images, list.clone()),
            None => vec![],
        };
        if a != agent {
            d.push_version("agent", a.clone(), now_ms());
        }
        d.agent_body = Some(a);
        d.body = o;
        Ok::<_, ApiError>((d.body != d.agent_body.clone().unwrap_or_default(), old))
    });
    let (kept, old) = match out {
        Ok(v) => v,
        Err(e) => {
            images::remove_files(fresh.as_deref().unwrap_or_default());
            return Err(e);
        }
    };
    images::remove_files(&old);
    let mut v = json!({ "ok": true, "owner_edits_kept": kept });
    if fresh.is_some() {
        v["images"] = json!(app.db.read(|st| st.drafts.get(&id).map(|d| image_rows(&d.images)).unwrap_or_default()));
    }
    Ok(Json(v))
}

/// One reply of a `github_replies` draft replaced by the agent (EMB-212): its
/// own version always, the owner's text too where the owner left the reply
/// alone. A reply the owner edited, or already posted, is a 409 and nothing
/// changes; every other reply is untouched.
fn revise_reply(d: &mut store::Draft, comment_id: Option<u64>, text: &str) -> Result<bool, ApiError> {
    let Some(id) = comment_id else {
        return Err(bad("a github_replies draft is revised one reply at a time: give comment_id"));
    };
    let Some(i) = d.gh_replies.iter().position(|r| r.comment_id == id) else {
        let have = d.gh_replies.iter().map(|r| r.comment_id.to_string()).collect::<Vec<_>>().join(", ");
        return Err(bad(format!("the draft has no reply to comment {id}; it has {have}")));
    };
    let r = &d.gh_replies[i];
    if let Some(url) = &r.url {
        return Err(ApiError(StatusCode::CONFLICT, format!("the reply to comment {id} is already posted ({url}) and cannot be revised")));
    }
    let agent = r.agent_body.clone().unwrap_or_else(|| r.body.clone());
    if agent != r.body {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("the owner changed the reply to comment {id}; nothing was changed. The owner's text is:\n{}\n\nThe agent's version of it is:\n{agent}\n\nRevise another reply or ask the owner.", r.body),
        ));
    }
    if d.versions.is_empty() {
        d.versions = vec![store::DraftVersion { n: 1, by: "agent".into(), at_ms: d.created_ms, text: store::render_replies(&d.gh_replies) }];
    }
    d.gh_replies[i].body = text.to_string();
    d.gh_replies[i].agent_body = Some(text.to_string());
    let rendered = store::render_replies(&d.gh_replies);
    d.push_version("agent", rendered, now_ms());
    Ok(false)
}

/// A draft in any state, with the agent's last version and the diff of it
/// against the body: after Send, what the owner changed before sending.
async fn get_draft(Ax(app): Ax<Shared>, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let d = app.db.read(|st| st.drafts.get(&id).cloned()).ok_or_else(|| missing("no draft with that id"))?;
    let agent = d.agent_body.clone().unwrap_or_else(|| d.body.clone());
    let diff = draftedit::owner_diff(&agent, &d.body);
    let mut v = serde_json::to_value(&d).map_err(|e| bad(e.to_string()))?;
    let versions = if d.kind == "github_replies" { d.versions.clone() } else { d.history() };
    v["versions"] = json!(versions);
    v["agent_body"] = json!(agent);
    v["owner_diff"] = json!(diff);
    v["owner_edited"] = json!(!diff.is_empty());
    if q.contains_key("from") || q.contains_key("to") {
        let num = |k: &str| q.get(k).map(|x| x.parse::<u32>().map_err(|_| bad(format!("{k} must be a version number")))).transpose();
        let to = num("to")?.unwrap_or_else(|| versions.last().map_or(1, |v| v.n));
        let from = num("from")?.unwrap_or_else(|| versions.iter().rev().find(|v| v.n < to).map_or(to, |v| v.n));
        let text = |n: u32| versions.iter().find(|v| v.n == n).map(|v| v.text.clone()).ok_or_else(|| missing(format!("the draft has no version {n}; it has {}", versions.iter().map(|v| v.n.to_string()).collect::<Vec<_>>().join(", "))));
        v["version_diff"] = json!({ "from": from, "to": to, "diff": draftedit::owner_diff(&text(from)?, &text(to)?) });
    }
    Ok(Json(v))
}

/// The user's Send. The text sent is the draft as it stands now — edited on
/// the tab, or as the agent left it if the user left it alone.
async fn send_draft(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let d = app
        .db
        .read(|st| st.drafts.get(&id).filter(|d| d.status == "open").cloned())
        .ok_or_else(|| missing("no open draft with that id"))?;
    if d.kind == "github_replies" {
        let accounts = Connectors::load()?.github_accounts();
        return send_github_replies(&app, &accounts, github::API, &d).await;
    }
    send_linear(&app, &linear_accounts()?, &d).await
}

async fn with_uploaded_images(accounts: &[crate::connectors::Account], d: &store::Draft) -> Result<(crate::connectors::Account, store::Draft), ApiError> {
    let texts: Vec<&str> = std::iter::once(d.body.as_str()).chain(d.replies.iter().map(String::as_str)).collect();
    if let Some(n) = images::dangling(&texts, d.images.len()) {
        return Err(bad(format!("{}; fix the text and send again. Nothing was sent", images::dangling_message(n, d.images.len()))));
    }
    let mut bytes = vec![];
    for img in &d.images {
        let b = std::fs::read(&img.path)
            .map_err(|e| bad(format!("image {} ({}): the desk's copy at {} cannot be read ({e}); nothing was sent", img.n, img.name, img.path)))?;
        bytes.push(b);
    }
    let acct = match d.kind.as_str() {
        "linear_comment" => linear::account_with_issue(accounts, d.issue_key.as_deref().unwrap_or_default()).await?,
        _ => linear::account_with_team(accounts, d.team_key.as_deref().unwrap_or_default()).await?,
    };
    let mut urls = vec![];
    for (img, b) in d.images.iter().zip(bytes) {
        let url = linear::upload_image(acct, &img.name, &img.mime, b).await.map_err(|e| {
            ApiError(StatusCode::BAD_GATEWAY, format!("image {} ({}) did not upload, so nothing was sent ({} of {} uploaded first): {e:#}", img.n, img.name, urls.len(), d.images.len()))
        })?;
        urls.push(url);
    }
    let filled = images::fill(&texts, &d.images, &urls);
    let mut out = d.clone();
    out.body = filled[0].clone();
    out.replies = filled[1..].to_vec();
    for (img, url) in out.images.iter_mut().zip(urls) {
        img.asset_url = Some(url);
    }
    Ok((acct.clone(), out))
}

async fn send_linear(app: &Shared, accounts: &[crate::connectors::Account], d: &store::Draft) -> ApiResult {
    let id = d.id.clone();
    let (one, filled);
    let (accounts, d) = if d.images.is_empty() || !takes_images(&d.kind) {
        (accounts, d)
    } else {
        (one, filled) = with_uploaded_images(accounts, d).await?;
        (std::slice::from_ref(&one), &filled)
    };
    let key = d.issue_key.as_deref().unwrap_or_default();
    let mut comment_id = None;
    let url = match d.kind.as_str() {
        "linear_comment" => {
            let (head, url) = send_thread(app, accounts, d).await?;
            comment_id = Some(head);
            url
        }
        "linear_edit" => {
            if let Some(base) = &d.base {
                let now = described(&linear::read_issue(accounts, key, 0).await?);
                if &now != base {
                    return Err(ApiError(
                        StatusCode::CONFLICT,
                        format!("{key}'s description changed after this edit was drafted; discard it and draft again from the current text"),
                    ));
                }
            }
            let title = d.title.as_deref().map(str::trim).filter(|t| !t.is_empty());
            let body = Some(d.body.as_str()).filter(|b| !b.trim().is_empty());
            let url = linear::edit_issue(accounts, key, title, body).await?;
            // The card shows the issue's title as Linear now has it.
            if title.is_some() {
                if let Ok(Some(issue)) = linear::find_issue(accounts, key, now_ms()).await {
                    app.db.write(|st| {
                        for i in st.items.values_mut().filter(|i| i.issue.as_ref().is_some_and(|x| x.key == issue.key)) {
                            i.title = issue.title.clone();
                            i.issue = Some(issue.clone());
                        }
                    });
                }
            }
            url
        }
        _ => {
            let (key, url) = linear::create_issue(
                accounts,
                d.team_key.as_deref().unwrap_or_default(),
                d.title.as_deref().unwrap_or_default(),
                &d.body,
                d.project_id.as_deref(),
            )
            .await?;
            // A standalone card the agent was on gains the issue it filed.
            if let Some(item) = d.item_id.clone() {
                if let Ok(Some(issue)) = linear::find_issue(accounts, &key, now_ms()).await {
                    app.db.write(|st| {
                        if let Some(i) = st.items.get_mut(&item).filter(|i| i.issue.is_none()) {
                            i.title = issue.title.clone();
                            i.issue = Some(issue);
                        }
                    });
                }
            }
            url
        }
    };
    app.db.write(|st| {
        if let Some(x) = st.drafts.get_mut(&id) {
            x.status = "sent".into();
            x.url = Some(url.clone());
            x.images = d.images.clone();
        }
    });
    if !d.images.is_empty() {
        images::remove_dir(app.db.dir(), &id);
    }
    let mut v = json!({ "url": url });
    if let Some(c) = comment_id {
        v["comment_id"] = json!(c);
    }
    Ok(Json(v))
}

/// A comment draft's head, then each reply under it (or under the thread it
/// answers), answering the head's id and link. A thread cut short keeps what
/// was not posted as the draft, replying in the same thread, so the next
/// Send finishes it rather than posting the head twice.
async fn send_thread(app: &Shared, accounts: &[crate::connectors::Account], d: &store::Draft) -> Result<(String, String), ApiError> {
    let key = d.issue_key.as_deref().unwrap_or_default();
    let (head, url) = linear::post_comment(accounts, key, &d.body, d.reply_to.as_deref()).await?;
    let parent = d.reply_to.clone().unwrap_or_else(|| head.clone());
    for (n, reply) in d.replies.iter().enumerate() {
        if let Err(e) = linear::post_comment(accounts, key, reply, Some(&parent)).await {
            app.db.write(|st| {
                if let Some(x) = st.drafts.get_mut(&d.id) {
                    x.reply_to = Some(parent.clone());
                    x.body = reply.clone();
                    x.agent_body = Some(reply.clone());
                    x.replies = d.replies[n + 1..].to_vec();
                    x.images.clear();
                }
            });
            if !d.images.is_empty() {
                images::remove_dir(app.db.dir(), &d.id);
            }
            return Err(ApiError(
                StatusCode::BAD_GATEWAY,
                format!("posted {} of {} comments on {key}; the rest stay as this draft, replying in the same thread: {e:#}", n + 1, d.replies.len() + 1),
            ));
        }
    }
    Ok((head, url))
}

async fn discard_draft(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    app.db
        .write(|st| st.drafts.get_mut(&id).filter(|d| d.status == "open").map(|d| d.status = "discarded".into()))
        .ok_or_else(|| missing("no open draft with that id"))?;
    images::remove_dir(app.db.dir(), &id);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct EntriesBody {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
}

async fn time_entries(Json(b): Json<EntriesBody>) -> ApiResult {
    let conns = Connectors::load()?;
    if conns.clockify.is_empty() {
        return Err(bad("no Clockify account is connected"));
    }
    let today = chrono::Local::now().date_naive();
    let monday = today - chrono::Duration::days(chrono::Datelike::weekday(&today).num_days_from_monday() as i64);
    let from = b.from.unwrap_or_else(|| monday.to_string());
    let to = b.to.unwrap_or_else(|| today.to_string());
    for d in [&from, &to] {
        if chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_err() {
            return Err(bad(format!("{d} is not a YYYY-MM-DD date")));
        }
    }
    if from > to {
        return Err(bad(format!("from {from} is after to {to}")));
    }
    let read = tracker::entries_between(&conns.clockify, &from, &to).await?;
    let (entries, truncated) = (read.entries, read.truncated);
    let total: f64 = entries.iter().filter_map(|e| e["hours"].as_f64()).sum();
    let mut out = json!({ "from": from, "to": to, "total_hours": (total * 100.0).round() / 100.0, "entries": entries, "truncated": truncated });
    if truncated {
        out["note"] = json!(format!(
            "Cut at {} entries per Clockify workspace: total_hours is a lower bound. Ask for a shorter range.",
            tracker::ENTRIES_CAP
        ));
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct TimerBody {
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    issue_key: Option<String>,
    #[serde(default)]
    new_title: Option<String>,
    #[serde(default)]
    desk: Option<String>,
}

async fn timer_start(Ax(app): Ax<Shared>, headers: HeaderMap, Json(b): Json<TimerBody>) -> ApiResult {
    if !app.db.read(|st| st.settings.time) {
        return Err(bad("this desk captures no time"));
    }
    let item_id = match clean(&b.item_id) {
        Some(i) => i,
        None => ensure_item(&app, &headers, b.new_title.as_deref(), b.issue_key.as_deref(), b.desk.as_deref()).await?,
    };
    let now = now_ms();
    if !app.db.write(|st| st.start_timer(&item_id, now, &LocalDays)) {
        return Err(missing(format!("no work item {item_id}")));
    }
    let title = app.db.read(|st| st.items.get(&item_id).map(|i| i.title.clone()).unwrap_or_default());
    Ok(Json(json!({ "item_id": item_id, "title": title, "started_ms": now })))
}

async fn timer_stop(Ax(app): Ax<Shared>) -> ApiResult {
    let now = now_ms();
    match app.db.write(|st| st.stop_timer(now, &LocalDays)) {
        Some(t) => Ok(Json(json!({ "item_id": t.item_id, "minutes": (now - t.started_ms) / 60_000 }))),
        None => Ok(Json(json!({ "stopped": false, "note": "no timer was running" }))),
    }
}


pub fn publish_desks(app: &App) {
    let body = app.db.read(|st| json!({ "desks": st.desks.values().collect::<Vec<_>>() }));
    let Ok(dir) = crate::paths::data_dir() else { return };
    if let Err(e) = crate::paths::write_private(&dir.join("desks.json"), body.to_string().as_bytes()) {
        tracing::warn!("publishing the desks failed: {e:#}");
    }
    // The one suite-wide desk it replaced: a reader left on it would build
    // whatever desk was open last.
    let _ = std::fs::remove_file(dir.join("open-desk.json"));
}

/// Every desk, the UI's (`open`), and for a session's call the desk that
/// session works on (`session`, null for none).
async fn list_desks(Ax(app): Ax<Shared>, headers: HeaderMap) -> ApiResult {
    let (sid, cwd) = caller(&headers);
    Ok(Json(app.db.read(|st| {
        // Each desk's folders, and whether the login has `embarch-api` for each (decision 82).
        let desks: Vec<Value> = st
            .desks
            .values()
            .map(|d| {
                let mut j = json!(d);
                if let Some(login) = &app.login {
                    j["embarch_api"] = d.firmware_repos.iter().map(|f| mcpreg::folder_json(login, f)).collect();
                }
                j
            })
            .collect();
        let mut v = json!({ "desks": desks, "open": st.ui_desk });
        if sid.is_some() {
            v["session"] = json!(st.caller_desk(sid.as_deref(), cwd.as_deref()));
        }
        v
    })))
}

#[derive(Deserialize)]
struct DeskBody {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    linear: Option<store::LinearBinding>,
    #[serde(default)]
    target: Option<TimeTarget>,
    #[serde(default)]
    github_repos: Vec<String>,
    #[serde(default)]
    firmware_repos: Vec<String>,
    #[serde(default)]
    bench: Option<String>,
}

/// Make or edit a desk, from the Desk tab's form.
async fn put_desk(Ax(app): Ax<Shared>, Json(b): Json<DeskBody>) -> ApiResult {
    let name = b.name.trim().to_string();
    if name.is_empty() {
        return Err(bad("a desk needs a name"));
    }
    let mut repos = vec![];
    for r in b.firmware_repos.iter().map(|r| r.trim().trim_end_matches('/')).filter(|r| !r.is_empty()) {
        let path = std::fs::canonicalize(r).map_err(|_| bad(format!("{r} is not a folder on this machine")))?;
        if !path.is_dir() {
            return Err(bad(format!("{r} is not a folder")));
        }
        repos.push(path.display().to_string());
    }
    let github: Vec<String> = b
        .github_repos
        .iter()
        .map(|r| r.trim().trim_start_matches("https://github.com/").trim_end_matches(".git").to_string())
        .filter(|r| !r.is_empty())
        .collect();
    if let Some(bad_repo) = github.iter().find(|r| r.split('/').count() != 2) {
        return Err(bad(format!("{bad_repo} is not owner/repo")));
    }
    let id = app.db.write(|st| {
        let id = b.id.clone().filter(|i| st.desks.contains_key(i)).unwrap_or_default();
        // A firmware repo belongs to at most one desk: two desks naming one
        // repo could not say whose a session there is.
        if let Some((other, repo)) = st
            .desks
            .values()
            .filter(|d| d.id != id)
            .find_map(|d| repos.iter().find(|r| d.firmware_repos.contains(r)).map(|r| (d.name.clone(), r.clone())))
        {
            return Err(bad(format!("{repo} is already the desk {other:?}'s")));
        }
        let created = st.desks.get(&id).map(|d| d.created_ms).unwrap_or_default();
        let desk = store::Desk {
            id,
            name,
            linear: b.linear.clone(),
            target: b.target.clone(),
            github_repos: github,
            firmware_repos: repos,
            bench: b.bench.clone().filter(|x| !x.trim().is_empty()),
            created_ms: created,
        };
        Ok(st.put_desk(desk, now_ms()))
    })?;
    // Its scope may have moved: its reference index refreshes on the next tick.
    app.refs.forget_checked(Some(&id));
    publish_desks(&app);
    Ok(Json(json!({ "id": id })))
}

async fn delete_desk(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let found = app.db.write(|st| st.delete_desk(&id));
    if !found {
        return Err(missing("no such desk"));
    }
    publish_desks(&app);
    Ok(Json(json!({ "ok": true })))
}


#[derive(Deserialize)]
struct DeskNoteBody {
    /// Absent reads as empty, which is refused like blank text.
    #[serde(default)]
    text: String,
}

fn desk_note_error(e: store::DeskNoteError) -> ApiError {
    match e {
        store::DeskNoteError::Unknown(m) => missing(m),
        store::DeskNoteError::Refused(m) => bad(m),
    }
}

/// A desk's notes, oldest first, with the room they use.
fn desk_notes_body(st: &State, desk_id: &str) -> Value {
    json!({
        "notes": st.desk_notes_of(desk_id),
        "used_chars": st.desk_notes_used(desk_id),
        "max_chars": store::DESK_NOTES_MAX_CHARS,
        "max_note_chars": store::DESK_NOTE_MAX_CHARS,
    })
}

async fn list_desk_notes(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    app.db.read(|st| match st.desks.contains_key(&id) {
        true => Ok(Json(desk_notes_body(st, &id))),
        false => Err(missing(format!("no desk {id}"))),
    })
}

/// The user's note, from the Desk tab.
async fn add_desk_note(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<DeskNoteBody>) -> Result<(StatusCode, Json<Value>), ApiError> {
    let now = now_ms();
    let note = app.db.update(|st| {
        let r = st.add_desk_note(&id, &b.text, "user", None, now);
        let stored = r.is_ok();
        (r, stored)
    });
    Ok((StatusCode::CREATED, Json(json!({ "note": note.map_err(desk_note_error)? }))))
}

async fn edit_desk_note(Ax(app): Ax<Shared>, Path((id, nid)): Path<(String, String)>, Json(b): Json<DeskNoteBody>) -> ApiResult {
    let now = now_ms();
    let note = app.db.update(|st| {
        let r = st.edit_desk_note(&id, &nid, &b.text, now);
        let stored = r.is_ok();
        (r, stored)
    });
    Ok(Json(json!({ "note": note.map_err(desk_note_error)? })))
}

async fn remove_desk_note(Ax(app): Ax<Shared>, Path((id, nid)): Path<(String, String)>) -> Result<StatusCode, ApiError> {
    app.db.update(|st| {
        let r = st.delete_desk_note(&id, &nid);
        let removed = r.is_ok();
        (r, removed)
    })
    .map_err(desk_note_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_open(Ax(app): Ax<Shared>) -> ApiResult {
    Ok(Json(app.db.read(|st| json!({ "desk": st.ui_desk.as_ref().and_then(|k| st.desks.get(k)) }))))
}

#[derive(Deserialize)]
struct OpenBody {
    /// A desk's id or name; absent, null or "none" selects no desk.
    #[serde(default)]
    desk: Option<String>,
}

/// The UI's selection (or none): whose cards the Desk tab shows and whose
/// repo the UI's tabs open. It scopes no session (EMB-94) and touches no
/// hardware: the UI proposes the desk's bench and loads it on a click.
async fn set_open(Ax(app): Ax<Shared>, Json(b): Json<OpenBody>) -> ApiResult {
    let want = b.desk.map(|d| d.trim().to_string()).filter(|d| !d.is_empty() && !d.eq_ignore_ascii_case("none"));
    let desk = app.db.write(|st| match want {
        None => {
            st.ui_desk = None;
            Ok::<_, ApiError>(None)
        }
        Some(w) => {
            let d = st.desk_by_name_or_id(&w).cloned().ok_or_else(|| {
                let names: Vec<String> = st.desks.values().map(|k| k.name.clone()).collect();
                missing(format!("no desk {w:?}; there are: {}", names.join(", ")))
            })?;
            st.ui_desk = Some(d.id.clone());
            Ok(Some(d))
        }
    })?;
    app.cache.lock().expect("cache").pr_checked.clear();
    Ok(Json(json!({ "desk": desk })))
}

// The Desk tab's Promptu section (decision 65): each route runs one `promptu`
// command and passes its JSON on. HTTP only, like ✓ on a tile: no MCP tool
// reaches these, an agent never marks or applies a sheet.

const PROMPTU_DESK_TTL_MS: i64 = 60_000;

impl From<crate::promptu::Fail> for ApiError {
    fn from(f: crate::promptu::Fail) -> Self {
        use crate::promptu::Fail;
        match f {
            Fail::Missing(m) => ApiError(StatusCode::SERVICE_UNAVAILABLE, m),
            Fail::Refused(m) => bad(if m.is_empty() { "promptu refused".to_string() } else { m }),
            Fail::Broken(m) => ApiError(StatusCode::BAD_GATEWAY, m),
        }
    }
}

fn check_week(w: &str) -> Result<(), ApiError> {
    if crate::promptu::valid_week(w) { Ok(()) } else { Err(bad(format!("`{w}` is not an ISO week like 2026-W48"))) }
}

async fn promptu_desk(Ax(app): Ax<Shared>) -> ApiResult {
    let now = now_ms();
    if let Some((at, v)) = &app.cache.lock().expect("cache").promptu_desk {
        if now - at < PROMPTU_DESK_TTL_MS {
            return Ok(Json(v.clone()));
        }
    }
    let v = crate::promptu::desk(&crate::promptu::current_dirs()).await;
    app.cache.lock().expect("cache").promptu_desk = Some((now, v.clone()));
    Ok(Json(v))
}

#[derive(Deserialize)]
struct SheetQuery {
    #[serde(default)]
    week: Option<String>,
}

async fn promptu_sheet(axum::extract::Query(q): axum::extract::Query<SheetQuery>) -> ApiResult {
    if let Some(w) = &q.week {
        check_week(w)?;
    }
    Ok(Json(crate::promptu::sheet(&crate::promptu::current_dirs(), q.week.as_deref()).await?))
}

#[derive(Deserialize)]
struct MarkBody {
    verdict: String,
    #[serde(default)]
    note: Option<String>,
}

async fn promptu_mark(Ax(app): Ax<Shared>, Path((week, line)): Path<(String, String)>, Json(b): Json<MarkBody>) -> ApiResult {
    check_week(&week)?;
    if !crate::promptu::valid_line(&line) {
        return Err(bad(format!("`{line}` is not a line or group id")));
    }
    if b.verdict != "approve" && b.verdict != "cut" {
        return Err(bad("verdict is approve or cut"));
    }
    let v = crate::promptu::mark(&crate::promptu::current_dirs(), &week, &line, &b.verdict, b.note.as_deref()).await?;
    app.cache.lock().expect("cache").promptu_desk = None;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct FeelBody {
    feel: String,
}

async fn promptu_feel(Ax(app): Ax<Shared>, Path(week): Path<String>, Json(b): Json<FeelBody>) -> ApiResult {
    check_week(&week)?;
    if !matches!(b.feel.as_str(), "better" | "same" | "worse") {
        return Err(bad("feel is better, same or worse"));
    }
    let v = crate::promptu::feel(&crate::promptu::current_dirs(), &week, &b.feel).await?;
    app.cache.lock().expect("cache").promptu_desk = None;
    Ok(Json(v))
}

async fn promptu_apply(Ax(app): Ax<Shared>, Path(week): Path<String>) -> ApiResult {
    check_week(&week)?;
    let v = crate::promptu::apply(&crate::promptu::current_dirs(), &week).await?;
    app.cache.lock().expect("cache").promptu_desk = None;
    Ok(Json(v))
}

async fn linear_projects() -> ApiResult {
    Ok(Json(json!({ "projects": linear::projects(&linear_accounts()?).await? })))
}

async fn linear_teams() -> ApiResult {
    Ok(Json(json!({ "teams": linear::teams(&linear_accounts()?).await? })))
}

#[derive(Deserialize)]
struct PrThreadsBody {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    awaiting_only: bool,
}

/// The PR a call without a repo and number means: the open PR of its
/// session's work item, else the item's newest.
fn session_pr(st: &State, sid: &str) -> Option<(String, u64)> {
    let item = st.items.get(st.sessions.get(sid)?.item_id.as_ref()?)?;
    let pr = item.prs.iter().find(|p| p.state == "open").or_else(|| item.prs.first())?;
    Some((pr.repo.clone(), pr.number))
}

/// A PR's review threads and review bodies (EMB-176), by repo and number or
/// the session's work item's PR.
async fn github_pr_threads(Ax(app): Ax<Shared>, headers: HeaderMap, Json(b): Json<PrThreadsBody>) -> ApiResult {
    let (repo, number) = match (b.repo.as_deref().map(str::trim).filter(|r| !r.is_empty()), b.number) {
        (Some(r), Some(n)) => (r.to_string(), n),
        (None, None) => {
            let sid = caller(&headers).0.ok_or_else(|| bad("give a repo and a PR number, or call from a session whose work item has a PR"))?;
            app.db
                .read(|st| session_pr(st, &sid))
                .ok_or_else(|| bad("this session's work item has no pull request; give a repo and a PR number"))?
        }
        _ => return Err(bad("a repo and a PR number go together")),
    };
    let accounts = Connectors::load()?.github_accounts();
    if accounts.is_empty() {
        return Err(bad("no GitHub account is connected, and no gh login"));
    }
    Ok(Json(github::pr_threads(&accounts, &repo, number, b.awaiting_only).await.map_err(|e| bad(e.to_string()))?))
}

async fn github_repos() -> ApiResult {
    let conns = Connectors::load()?;
    Ok(Json(json!({ "repos": github::user_repos(&conns.github_accounts()).await? })))
}

/// One day's work, grouped by desk — the UI's first — for the list under
/// the cards: every work item with time, a line, bench activity or a session
/// that day, with its links, what was done, its status and sessions.
pub fn day_json(st: &State, cache: &Cache, date: &str, now: i64) -> Value {
    let days = LocalDays;
    let mut rows: Vec<(Option<String>, Value)> = vec![];
    for item in st.items.values() {
        let seconds = st.tile_seconds(&item.id, date);
        let tile = st.tiles.get(&format!("{}@{date}", item.id));
        let sessions: Vec<&store::Session> = st
            .sessions
            .values()
            .filter(|s| !s.ignored && !State::is_timer_session(&s.id))
            .filter(|s| s.spans.iter().any(|sp| sp.date == date && sp.item_id.as_deref() == Some(item.id.as_str())))
            .collect();
        let bench: Vec<&store::BenchEvent> = item.bench.iter().filter(|b| days.date(b.ms) == date).collect();
        let lines = lines_json(tile.map(|t| t.lines.as_slice()).unwrap_or_default());
        let entries: Vec<&store::LoggedEntry> = st
            .logged
            .get(date)
            .into_iter()
            .flatten()
            .filter(|e| st.item_for_entry(e).as_deref() == Some(item.id.as_str()))
            .collect();
        // Typed hours keep a row with nothing else, such as a move's target (decision 92).
        let typed = tile.is_some_and(|t| t.hours_override.is_some());
        if seconds == 0 && !typed && lines.is_empty() && bench.is_empty() && sessions.is_empty() && entries.is_empty() {
            continue;
        }
        let t = tile_json(st, &item.id, date);
        rows.push((
            item.desk_id.clone(),
            json!({
                "id": item.id,
                "tile": t["id"],
                "title": item.title,
                "issue": item.issue,
                "prs": item.prs,
                "hours": t["hours"],
                "captured_hours": t["captured_hours"],
                "logged_hours": entries.iter().map(|e| e.hours).sum::<f64>(),
                "entries": entries,
                "status": t["status"],
                "more": t["more"],
                "folded_into": t["folded_into"],
                "target": t["target"],
                "lines": lines,
                "note": tile.and_then(|t| t.note.clone()),
                "sessions": sessions.len(),
                "live": sessions.iter().filter(|s| session_live(cache, s, now)).count(),
                "bench": bench.len(),
                "bench_failed": bench.iter().filter(|b| !b.ok).count(),
            }),
        ));
    }
    // Entries no card claims — a call, an internal task, a key with no card
    // yet — are rows of their own, under the desk billing their project.
    for e in st.logged.get(date).into_iter().flatten().filter(|e| st.item_for_entry(e).is_none()) {
        let title = e.notes.lines().next().filter(|l| !l.trim().is_empty()).map(str::to_string)
            .unwrap_or_else(|| [e.project.as_str(), e.task.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" / "));
        rows.push((
            st.desk_for_entry(e),
            json!({
                "id": null, "tile": null, "title": title, "issue": null, "prs": [], "hours": 0.0, "captured_hours": 0.0,
                "logged_hours": e.hours, "entries": [e], "status": "tracker_only", "target": null,
                "lines": [], "note": null, "sessions": 0, "live": 0, "bench": 0, "bench_failed": 0,
            }),
        ));
    }
    let mut groups: Vec<(i32, String, Option<String>, Vec<Value>)> = vec![];
    for (desk, row) in rows {
        let (rank, name) = match &desk {
            Some(k) if st.ui_desk.as_ref() == Some(k) => (0, st.desks.get(k).map(|d| d.name.clone()).unwrap_or_default()),
            Some(k) => (1, st.desks.get(k).map(|d| d.name.clone()).unwrap_or_else(|| k.clone())),
            None => (2, "No desk".to_string()),
        };
        match groups.iter_mut().find(|g| g.2 == desk) {
            Some(g) => g.3.push(row),
            None => groups.push((rank, name, desk, vec![row])),
        }
    }
    groups.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let unsent: f64 = groups
        .iter()
        .flat_map(|g| g.3.iter())
        .filter(|r| r["status"] == "open" || r["more"] == true)
        .filter_map(|r| r["hours"].as_f64())
        .sum();
    let logged: f64 = st.logged.get(date).into_iter().flatten().map(|e| e.hours).sum();
    let total = unsent + logged;
    json!({
        "date": date,
        "total_hours": (total * 100.0).round() / 100.0,
        "logged_hours": (logged * 100.0).round() / 100.0,
        "unsent_hours": (unsent * 100.0).round() / 100.0,
        "groups": groups.into_iter().map(|(_, name, desk, items)| json!({ "desk": desk, "name": name, "items": items })).collect::<Vec<_>>(),
    })
}

async fn day(Ax(app): Ax<Shared>, Path(date): Path<String>) -> ApiResult {
    if chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_err() {
        return Err(bad(format!("{date} is not a YYYY-MM-DD date")));
    }
    let now = now_ms();
    let fetched = app.cache.lock().expect("cache").logged_fetched.get(&date).copied().unwrap_or(0);
    if now - fetched > 2 * 60_000 {
        if let Err(e) = refresh_logged(&app, &date).await {
            tracing::warn!("reading Clockify for {date}: {e:#}");
        }
    }
    let cache = app.cache.lock().expect("cache");
    Ok(Json(app.db.read(|st| day_json(st, &cache, &date, now))))
}

// ---------------------------------------------------------------- picking up an issue
//
// embarch-desk-sessions-proposal.md: the UI's desk's issues with no card
// on the board, and Start work — the issue to In Progress, a worktree beside the main
// clone on Linear's branch, auto mode, the launch claim, and the VS Code
// links with a prompt pre-filled: `/promptu --item …` when Promptu is on and
// installed, else the read-and-summarize starter (decision 67). The owner
// presses Enter: nothing documented submits a VS Code chat from outside.

/// Only a card on the board hides its issue: one the view window has
/// dropped (quiet, unpinned) leaves the issue in Pick up.
fn pickup_open(st: &State, issues: Vec<Value>, now: i64, window_days: i64) -> Vec<Value> {
    let open = open_tile_keys(st);
    let carded: std::collections::HashSet<String> = st
        .items
        .values()
        .filter(|i| visible(st, i, now, window_days, &open))
        .filter_map(|i| i.issue.as_ref().map(|r| r.key.to_ascii_uppercase()))
        .collect();
    issues
        .into_iter()
        .filter(|i| i["key"].as_str().is_some_and(|k| !carded.contains(&k.to_ascii_uppercase())))
        .collect()
}

async fn pickup(Ax(app): Ax<Shared>, headers: HeaderMap) -> ApiResult {
    let scope = caller_linear(&app, &headers, None);
    let (issues, _) = linear::my_issues(&linear_accounts()?, scope.as_ref()).await?;
    let open = app.db.read(|st| pickup_open(st, issues, now_ms(), app.window_days));
    Ok(Json(json!({ "scope": scope.map(|b| b.scope_label()), "issues": open })))
}

pub fn start_prompt(issue: &store::IssueRef, item_id: &str, branch: &str) -> String {
    format!(
        "Read {} — {} ({}) with the desk's linear_get_issue tool: the description and every comment, and \
         its PR if one is linked. Summarize what is asked, what is already done and what is still open, \
         then wait for my first instruction. (EmbArch desk work item {item_id}; this worktree is on {branch}.)",
        issue.key, issue.title, issue.url
    )
}

/// What Start work types into Claude Code's panel when Promptu is there
/// (decision 67): the `/promptu` skill runs the pass on the issue, with the
/// work item as its desk source. The title on one line: a slash command's
/// arguments end at a line break.
pub fn promptu_prompt(issue: &store::IssueRef, item_id: &str) -> String {
    let title = issue.title.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("/promptu --item {item_id} Work on {} — {title}", issue.key)
}

/// Which starter Claude Code's panel gets, and the warning when Promptu's
/// absence forced the old one (decision 67).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Starter {
    Promptu,
    Summarize,
}

pub const PROMPTU_ABSENT: &str =
    "Promptu is not installed (no `promptu` in ~/.local/share/embarch/bin or on the desk's PATH): the read-and-summarize starter instead";

pub fn pick_starter(promptu_on: bool, promptu_installed: bool) -> (Starter, Option<&'static str>) {
    match (promptu_on, promptu_installed) {
        (true, true) => (Starter::Promptu, None),
        (true, false) => (Starter::Summarize, Some(PROMPTU_ABSENT)),
        (false, _) => (Starter::Summarize, None),
    }
}

/// The clone a worktree comes from: the card's own repo when it is a main
/// clone (a worktree's `.git` is a file, a clone's a directory), else the
/// desk's first firmware repo.
fn main_clone(st: &State, item: &store::WorkItem) -> Option<String> {
    item.repo_path
        .clone()
        .filter(|p| std::path::Path::new(p).join(".git").is_dir())
        .or_else(|| item.desk_id.as_ref().and_then(|k| st.desks.get(k)).and_then(|d| d.firmware_repos.first().cloned()))
}

/// Where Start work's worktree comes from.
enum StartFrom {
    Clone(std::path::PathBuf),
    Suite(crate::suite::Suite, String),
}

async fn start_work(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let now = now_ms();
    let (issue, main) = app
        .db
        .read(|st| st.items.get(&id).map(|i| (i.issue.clone(), main_clone(st, i))))
        .ok_or_else(|| missing("no such work item"))?;
    let issue = issue.ok_or_else(|| bad("Start work needs a Linear issue on the card"))?;
    let suite = crate::suite::Suite::from_env();
    // A suite takes its repo from the issue's Project, once that is fresh.
    let main = match &suite {
        Some(_) => None,
        None => Some(main.ok_or_else(|| ApiError(StatusCode::CONFLICT, "no repo to start from: pick the card's repo, or give its desk a firmware repo".into()))?),
    };
    let accounts = linear_accounts()?;
    // Fresh from Linear: its branch name and state may have changed.
    let issue = linear::find_issue(&accounts, &issue.key, now).await?.unwrap_or(issue);
    let branch = if issue.branch_name.is_empty() {
        issue.key.to_ascii_lowercase()
    } else {
        issue.branch_name.clone()
    };
    // Refused here, so a Project with no repo leaves the issue where it was.
    let source = match (suite, main) {
        (Some(s), _) => {
            let repo = s.repo_for_project(&issue.project_name).map_err(|e| ApiError(StatusCode::CONFLICT, format!("{}: {e:#}", issue.key)))?;
            StartFrom::Suite(s, repo)
        }
        (None, Some(main)) => StartFrom::Clone(std::path::PathBuf::from(main)),
        (None, None) => unreachable!("a desk with no suite has its clone by now"),
    };
    let mut warnings: Vec<String> = vec![];
    let mut moved_to = None;
    match linear::states(&accounts, &issue).await {
        Ok(states) => {
            if let Some(sid) = linear::start_state(&states, &issue.state_type) {
                match linear::set_state(&accounts, &issue, &sid, now).await {
                    Ok(updated) => {
                        moved_to = Some(updated.state_name.clone());
                        app.db.write(|st| st.items.get_mut(&id).map(|i| i.issue = Some(updated)));
                    }
                    Err(e) => warnings.push(format!("could not move the issue: {e:#}")),
                }
            }
        }
        Err(e) => warnings.push(format!("could not read the team's states: {e:#}")),
    }
    let key = issue.key.clone();
    let br = branch.clone();
    let prepared = tokio::task::spawn_blocking(move || match source {
        StartFrom::Suite(s, repo) => s.start(&key, &repo, &br),
        StartFrom::Clone(main) => {
            let mut p = crate::worktree::prepare(&main, &key, &br)?;
            crate::worktree::set_auto_mode(&p.path)?;
            crate::worktree::link_local_files(&main, &p.path)?;
            let zephyr = crate::worktree::set_zephyr_modules(&main, &p.path)?;
            p.warnings.extend(zephyr);
            Ok::<_, anyhow::Error>(p)
        }
    })
    .await
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;
    warnings.extend(prepared.warnings.iter().cloned());
    let wt = prepared.path.display().to_string();
    let prompt = start_prompt(&issue, &id, &branch);
    let mailbox_id = app.db.write(|st| {
        if let Some(i) = st.items.get_mut(&id) {
            i.repo_path = Some(wt.clone());
            i.last_activity_ms = now;
        }
        st.pending_launches.retain(|p| p.item_id != id);
        st.pending_launches.push(PendingLaunch { item_id: id.clone(), repo: wt.clone(), expires_ms: now + store::LAUNCH_CLAIM_MS });
        // With the chat panel on, the worktree's window takes the start from
        // the mailbox and sends the prompt itself (chat-desk proposal 11, 33).
        st.settings.chat_panel.then(|| st.post_mail(start_entry(&id, &wt, &prompt), now))
    });
    let mut out = json!({
        "worktree": wt,
        "branch": prepared.branch,
        "how": prepared.how,
        "moved_to": moved_to,
        "warnings": warnings,
        "folder_uri": window_uri(&wt, app.wsl_distro.as_deref()),
    });
    match mailbox_id {
        Some(m) => out["mailbox_id"] = json!(m),
        None => {
            // Claude Code's panel: `/promptu` when it is on and installed, else
            // the starter it always had (decision 67). The mailbox's start
            // keeps that starter too, for the chats that predate Promptu.
            let on = app.db.read(|st| st.settings.promptu);
            let (starter, warning) = pick_starter(on, on && crate::promptu::installed());
            if let Some(w) = warning {
                out["warnings"].as_array_mut().expect("warnings").push(json!(w));
            }
            let typed = match starter {
                Starter::Promptu => promptu_prompt(&issue, &id),
                Starter::Summarize => prompt,
            };
            out["starter"] = json!(if starter == Starter::Promptu { "promptu" } else { "summarize" });
            out["claude_uri"] = json!(uri::claude_uri(&typed));
        }
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct AddRepo {
    repo: String,
}

/// Give another repo in a suite a worktree on this item's branch, replacing
/// its symlink in the issue's folder (decision 70).
async fn add_repo(Ax(app): Ax<Shared>, Path(id): Path<String>, Json(b): Json<AddRepo>) -> ApiResult {
    let conflict = |m: String| ApiError(StatusCode::CONFLICT, m);
    let suite = crate::suite::Suite::from_env().ok_or_else(|| conflict("this desk has no suite layout".into()))?;
    let (issue, started) = app
        .db
        .read(|st| st.items.get(&id).map(|i| (i.issue.clone(), i.repo_path.clone())))
        .ok_or_else(|| missing("no such work item"))?;
    let issue = issue.ok_or_else(|| bad("adding a repo needs a Linear issue on the card"))?;
    let dir = suite.issue_dir(&issue.key).map_err(|e| bad(format!("{e:#}")))?;
    let started = started
        .map(std::path::PathBuf::from)
        .filter(|p| p.starts_with(&dir) && p.is_dir())
        .ok_or_else(|| conflict(format!("{} has no folder here yet: Start work first", issue.key)))?;
    let repo = b.repo.trim().to_string();
    let key = issue.key.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let branch = crate::worktree::current_branch(&started)?;
        suite.add_repo(&key, &repo, &branch)
    })
    .await
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| conflict(format!("{e:#}")))?;
    Ok(Json(json!({
        "worktree": prepared.path.display().to_string(),
        "branch": prepared.branch,
        "how": prepared.how,
        "warnings": prepared.warnings,
    })))
}

fn start_entry(item_id: &str, folder: &str, prompt: &str) -> MailboxEntry {
    MailboxEntry {
        id: String::new(),
        kind: "start".into(),
        item_id: Some(item_id.to_string()),
        session_id: None,
        folder: folder.to_string(),
        prompt: Some(prompt.to_string()),
        ..Default::default()
    }
}

// ---------------------------------------------------------------- close-out (decision 83)

/// Why the folder is left when the desk cannot see windows (decision 84).
const CHAT_OFF_WHY: &str = "the chat panel setting is off, so the desk cannot see whether a window shows the folder; remove it yourself";

/// How long no poll for a folder may go before it has no window: three of
/// the chat's 60 s back-off, so a window backing off is not read as closed
/// (decision 84) [chosen].
const WINDOW_GRACE_MS: i64 = 180_000;

/// Run the checks on an item's issue folder and tell its window: an `end`
/// when every one passes, an `unfinished` naming each failure otherwise. The
/// result is kept on the item. `None` when the item has no folder of the
/// suite's, which a close-out does not concern.
async fn close_out(app: &App, suite: &crate::suite::Suite, item_id: &str, outcome: &'static str) -> Option<store::CloseOut> {
    let (key, window) = app.db.read(|st| {
        st.items.get(item_id).and_then(|i| i.issue.as_ref().map(|r| (r.key.clone(), i.repo_path.clone())))
    })?;
    let dir = suite.issue_dir(&key).ok().filter(|d| d.is_dir())?;
    let window = window.filter(|w| std::path::Path::new(w).starts_with(&dir))?;
    let checked = dir.clone();
    let blockers = tokio::task::spawn_blocking(move || crate::closeout::check(&checked, outcome)).await.ok()?;
    let chat_panel = app.db.read(|st| st.settings.chat_panel);
    let removal = if !blockers.is_empty() {
        store::Removal::new(store::Removal::LEFT, "the checks failed; Finish runs them again")
    } else if !chat_panel {
        store::Removal::new(store::Removal::LEFT, CHAT_OFF_WHY)
    } else {
        store::Removal::new(store::Removal::WAITING, "waiting for the issue's window to close")
    };
    let done = store::CloseOut { outcome: outcome.to_string(), blockers, removal: Some(removal) };
    let entry = MailboxEntry {
        kind: if done.blockers.is_empty() { "end" } else { "unfinished" }.into(),
        item_id: Some(item_id.to_string()),
        folder: window,
        issue_key: Some(key),
        outcome: Some(outcome.to_string()),
        blockers: (!done.blockers.is_empty()).then(|| done.blockers.clone()),
        ..Default::default()
    };
    let now = now_ms();
    app.db.write(|st| {
        if let Some(i) = st.items.get_mut(item_id) {
            i.close_out = Some(done.clone());
        }
        st.post_mail(entry, now);
    });
    Some(done)
}

/// An item's issue is now in a state of this type. Done or Canceled closes
/// it out, once per move; an open state clears the record.
async fn note_state(app: &App, suite: &crate::suite::Suite, item_id: &str, state_type: &str) {
    let recorded = app.db.read(|st| st.items.get(item_id).map(|i| i.close_out.as_ref().map(|c| c.outcome.clone())));
    let Some(recorded) = recorded else { return };
    match (crate::closeout::outcome_of(state_type), recorded) {
        (None, Some(_)) => {
            app.db.write(|st| st.items.get_mut(item_id).map(|i| i.close_out = None));
        }
        (Some(outcome), recorded) if recorded.as_deref() != Some(outcome) => {
            close_out(app, suite, item_id, outcome).await;
        }
        _ => {}
    }
}

/// The reference index's pass over the items with a folder: a move made in
/// Linear itself closes out at the refresh that sees it (decision 83). The
/// index's state type is read first; where the connector gives none, the
/// issue is read again when its state's name differs from the item's.
async fn close_out_pass(app: &App, suite: &crate::suite::Suite, accounts: &[crate::connectors::Account]) {
    let items: Vec<(String, store::IssueRef)> = app.db.read(|st| {
        st.items.values().filter(|i| !i.archived).filter_map(|i| i.issue.clone().map(|r| (i.id.clone(), r))).collect()
    });
    for (id, issue) in items {
        if !suite.issue_dir(&issue.key).is_ok_and(|d| d.is_dir()) {
            continue;
        }
        let Some(row) = app.refs.issue(&issue.key) else { continue };
        let state_type = if !row.state_type.is_empty() {
            row.state_type
        } else if row.state == issue.state_name {
            issue.state_type
        } else {
            match linear::refresh_issue(accounts, &issue, now_ms()).await {
                Ok(Some(u)) => {
                    let t = u.state_type.clone();
                    app.db.write(|st| st.items.get_mut(&id).map(|i| i.issue = Some(u)));
                    t
                }
                _ => continue,
            }
        };
        note_state(app, suite, &id, &state_type).await;
    }
}

/// When a window last showed any folder inside `dir`: the latest poll, or
/// the desk's own start, since a restart is not a window closing.
fn last_seen_ms(app: &App, dir: &std::path::Path) -> i64 {
    let cache = app.cache.lock().expect("cache");
    let dir = store::norm_folder(&dir.to_string_lossy());
    cache
        .polled
        .iter()
        .filter(|(f, _)| std::path::Path::new(f.as_str()).starts_with(&dir))
        .map(|(_, at)| *at)
        .fold(cache.started_ms, i64::max)
}

/// Remove the folder of each closed-out issue whose window is gone
/// (decision 84). Only a record waiting for its window is looked at, and
/// only while the chat panel setting is on: with it off a window may never
/// poll, so the folder is left for the owner. The checks run again inside
/// [`crate::closeout::remove`]; a failure posts an `unfinished` and removes
/// nothing.
async fn removal_pass(app: &App, suite: &crate::suite::Suite, now: i64) {
    let waiting: Vec<(String, String, String, Option<String>)> = app.db.read(|st| {
        st.items
            .values()
            .filter_map(|i| {
                let c = i.close_out.as_ref()?;
                let waiting = c.blockers.is_empty() && c.removal.as_ref().is_some_and(|r| r.state == store::Removal::WAITING);
                waiting.then(|| (i.id.clone(), c.outcome.clone(), i.issue.as_ref().map(|r| r.key.clone()).unwrap_or_default(), i.repo_path.clone()))
            })
            .collect()
    });
    for (id, outcome, key, window) in waiting {
        let set = |r: store::Removal| app.db.write(|st| st.items.get_mut(&id).and_then(|i| i.close_out.as_mut()).map(|c| c.removal = Some(r)));
        if !app.db.read(|st| st.settings.chat_panel) {
            set(store::Removal::new(store::Removal::LEFT, CHAT_OFF_WHY));
            continue;
        }
        let Ok(dir) = suite.issue_dir(&key) else { continue };
        if !dir.is_dir() {
            set(store::Removal::new(store::Removal::REMOVED, "the folder was already gone"));
            continue;
        }
        if now - last_seen_ms(app, &dir) < WINDOW_GRACE_MS {
            continue;
        }
        let removing = dir.clone();
        let result = tokio::task::spawn_blocking(move || crate::closeout::remove(&removing, &outcome)).await;
        match result {
            Ok(Ok(crate::closeout::Removed::Gone)) => {
                set(store::Removal::new(store::Removal::REMOVED, "removed after its window closed"));
            }
            Ok(Ok(crate::closeout::Removed::Blocked(blockers))) => {
                app.db.write(|st| {
                    if let Some(c) = st.items.get_mut(&id).and_then(|i| i.close_out.as_mut()) {
                        c.blockers = blockers.clone();
                        c.removal = Some(store::Removal::new(store::Removal::LEFT, "the checks failed again at removal; Finish runs them again"));
                    }
                    if let Some(window) = window {
                        let entry = MailboxEntry {
                            kind: "unfinished".into(),
                            item_id: Some(id.clone()),
                            folder: window,
                            issue_key: Some(key.clone()),
                            outcome: Some(c_outcome(st, &id)),
                            blockers: Some(blockers),
                            ..Default::default()
                        };
                        st.post_mail(entry, now);
                    }
                });
            }
            Ok(Err(why)) => {
                set(store::Removal::new(store::Removal::LEFT, format!("could not remove it: {why}")));
            }
            Err(e) => {
                set(store::Removal::new(store::Removal::LEFT, format!("the removal did not finish: {e}")));
            }
        }
    }
}

fn c_outcome(st: &store::State, id: &str) -> String {
    st.items.get(id).and_then(|i| i.close_out.as_ref()).map(|c| c.outcome.clone()).unwrap_or_default()
}

/// Re-run the close-out checks for an item whose issue is Done or Canceled
/// and post a fresh `end` or `unfinished` for its folder. The window acts on
/// the mailbox entry, so a Finish pressed anywhere reaches it the same way.
async fn finish_core(app: &App, suite: &crate::suite::Suite, id: &str) -> ApiResult {
    let issue = app
        .db
        .read(|st| st.items.get(id).map(|i| i.issue.clone()))
        .ok_or_else(|| missing("no such work item"))?
        .ok_or_else(|| bad("Finish needs a Linear issue on the card"))?;
    let outcome = crate::closeout::outcome_of(&issue.state_type)
        .ok_or_else(|| ApiError(StatusCode::CONFLICT, format!("{} is {}, not Done or Canceled", issue.key, issue.state_name)))?;
    let done = close_out(app, suite, id, outcome)
        .await
        .ok_or_else(|| ApiError(StatusCode::CONFLICT, format!("{} has no folder here to finish", issue.key)))?;
    Ok(Json(if done.blockers.is_empty() { json!({ "ended": true }) } else { json!({ "ended": false, "blockers": done.blockers }) }))
}

async fn finish_item(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let suite = crate::suite::Suite::from_env().ok_or_else(|| ApiError(StatusCode::CONFLICT, "this desk has no suite layout".into()))?;
    // Fresh from Linear when it answers: the issue may have moved since the card last read it.
    let issue = app.db.read(|st| st.items.get(&id).and_then(|i| i.issue.clone()));
    if let (Some(issue), Ok(accounts)) = (issue, linear_accounts()) {
        if let Ok(Some(u)) = linear::refresh_issue(&accounts, &issue, now_ms()).await {
            app.db.write(|st| st.items.get_mut(&id).map(|i| i.issue = Some(u)));
        }
    }
    finish_core(&app, &suite, &id).await
}

// ---------------------------------------------------------------- the chat panel
//
// embarch-chat-desk-proposal.md: the mailbox the panel polls (33), the
// setting that sends Start work into it (11), the pull a chat reads (40) and
// the work item's notes (46).

#[derive(Deserialize)]
struct NewMail {
    kind: String,
    #[serde(default)]
    session_id: Option<String>,
    folder: String,
}

/// Leave a focus (bring up a session's thread) or an open (start a chat on no
/// work item, untracked) for the window whose folder matches. It expires as
/// a launch claim does. A start is left by Start work alone, with the prompt
/// the desk writes: a route taking a caller's prompt would let any page that
/// reaches the desk run one in auto mode. An open carries no prompt, so it
/// can only ever bring up an empty chat.
async fn post_mailbox(Ax(app): Ax<Shared>, Json(b): Json<NewMail>) -> ApiResult {
    let folder = b.folder.trim();
    if !folder.starts_with('/') {
        return Err(bad("folder must be an absolute path"));
    }
    let session_id = match b.kind.as_str() {
        "focus" => Some(clean(&b.session_id).ok_or_else(|| bad("a focus needs session_id"))?),
        "open" => None,
        "start" => return Err(bad("a start is left by Start work (POST /items/{id}/start), not posted")),
        "end" | "unfinished" => return Err(bad("an end or unfinished is left by the desk when an issue goes Done or Canceled (POST /items/{id}/finish), not posted")),
        k => return Err(bad(format!("unknown kind {k:?}; focus or open"))),
    };
    let entry = MailboxEntry {
        id: String::new(),
        kind: b.kind.clone(),
        item_id: None,
        session_id,
        folder: folder.to_string(),
        prompt: None,
        ..Default::default()
    };
    let id = app.db.write(|st| st.post_mail(entry, now_ms()));
    let mut out = json!({ "id": id });
    // The window to take it may not be open yet.
    if b.kind == "open" {
        out["folder_uri"] = json!(uri::folder_uri(folder, app.wsl_distro.as_deref()));
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct MailQuery {
    #[serde(default)]
    folder: Option<String>,
}

async fn get_mailbox(Ax(app): Ax<Shared>, Query(q): Query<MailQuery>) -> ApiResult {
    let folder = clean(&q.folder).filter(|f| f.starts_with('/')).ok_or_else(|| bad("give folder, an absolute path"))?;
    let now = now_ms();
    app.cache.lock().expect("cache").polled.insert(store::norm_folder(&folder), now);
    Ok(Json(app.db.read(|st| json!({ "entries": st.mail_for(&folder, now) }))))
}

/// The entry, once: a second take is a 409.
async fn take_mailbox(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    match app.db.write(|st| st.take_mail(&id, now_ms())) {
        Ok(m) => Ok(Json(json!(m))),
        Err(TakeError::Unknown) => Err(missing("no such mailbox entry")),
        Err(TakeError::Taken) => Err(ApiError(StatusCode::CONFLICT, "this entry was already taken".into())),
        Err(TakeError::Expired) => Err(ApiError(StatusCode::CONFLICT, "this entry expired".into())),
    }
}

async fn get_settings(Ax(app): Ax<Shared>) -> ApiResult {
    Ok(Json(json!(app.db.read(|st| st.settings.clone()))))
}

#[derive(Deserialize)]
struct SettingsPatch {
    #[serde(default)]
    chat_panel: Option<bool>,
    #[serde(default)]
    promptu: Option<bool>,
    #[serde(default)]
    time: Option<bool>,
    #[serde(default)]
    direct_writes: Option<bool>,
}

async fn put_settings(Ax(app): Ax<Shared>, Json(b): Json<SettingsPatch>) -> ApiResult {
    let s = app.db.write(|st| {
        if let Some(on) = b.chat_panel {
            st.settings.chat_panel = on;
        }
        if let Some(on) = b.promptu {
            st.settings.promptu = on;
        }
        if let Some(on) = b.time {
            st.settings.time = on;
        }
        if let Some(on) = b.direct_writes {
            st.settings.direct_writes = on;
        }
        st.settings.clone()
    });
    Ok(Json(json!(s)))
}

/// The pull (proposal 40): everything about the item, newest first, cut at
/// 16,000 characters. The issue is read fresh from Linear; when it cannot
/// be, the brief says so and carries the rest.
async fn item_brief(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    let key = app
        .db
        .read(|st| st.items.get(&id).map(|i| i.issue.as_ref().map(|r| r.key.clone())))
        .ok_or_else(|| missing("no such work item"))?;
    let (issue, issue_error) = match key {
        None => (None, None),
        Some(k) => match linear_accounts() {
            Ok(accounts) => match linear::read_issue(&accounts, &k, 0).await {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
            Err(e) => (None, Some(e.1)),
        },
    };
    let cache = app.cache.lock().expect("cache");
    let text = app
        .db
        .read(|st| brief::render(st, &cache, &id, issue.as_ref(), issue_error.as_deref(), &LocalDays))
        .ok_or_else(|| missing("no such work item"))?;
    Ok(Json(json!({ "item_id": id, "text": text, "chars": text.chars().count(), "max_chars": brief::BRIEF_MAX })))
}

/// Every note on the item, newest first (proposal 46).
async fn item_notes(Ax(app): Ax<Shared>, Path(id): Path<String>) -> ApiResult {
    app.db.read(|st| {
        if !st.items.contains_key(&id) {
            return Err(missing("no such work item"));
        }
        let latest: Vec<&str> = st.memory_latest(&id).iter().map(|l| l.id.as_str()).collect();
        let notes: Vec<Value> = st
            .item_notes(&id)
            .into_iter()
            .map(|l| brief::note_json(l, !l.is_memory() || latest.contains(&l.id.as_str()), &LocalDays))
            .collect();
        Ok(Json(json!({ "item_id": id, "notes": notes })))
    })
}

/// Attach the memory files written before capture existed to the items
/// whose issue key they hold — once, on the first start with notes
/// (proposal 47). It runs beside the server, never ahead of it: hooks wait
/// on nothing.
pub async fn import_memories(app: &App) {
    if app.db.read(|st| st.memory_imported) {
        return;
    }
    let Some(dir) = crate::memory::claude_dir() else { return };
    let ignore = app.db.read(|st| st.ignore.clone());
    let Ok(files) = tokio::task::spawn_blocking(move || crate::memory::scan(&dir, &ignore)).await else { return };
    let added = app.db.write(|st| st.import_memories(&files, now_ms()));
    tracing::info!("attached {added} memory notes from {} memory files", files.len());
}


fn noon_ms(date: &str) -> Option<i64> {
    use chrono::TimeZone;
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    chrono::Local.from_local_datetime(&d.and_hms_opt(12, 0, 0)?).earliest().map(|t| t.timestamp_millis())
}

pub async fn refresh_logged(app: &App, date: &str) -> anyhow::Result<()> {
    let conns = Connectors::load()?;
    if conns.clockify.is_empty() {
        return Ok(());
    }
    let raw = tracker::entries_between(&conns.clockify, date, date).await?.entries;
    let entries: Vec<store::LoggedEntry> = raw
        .iter()
        .map(|e| {
            let notes = e["notes"].as_str().unwrap_or_default().to_string();
            store::LoggedEntry {
                id: e["id"].as_str().unwrap_or_default().to_string(),
                workspace_id: e["workspace_id"].as_str().unwrap_or_default().to_string(),
                project_id: e["project_id"].as_str().unwrap_or_default().to_string(),
                task_id: e["task_id"].as_str().filter(|t| !t.is_empty()).map(str::to_string),
                client: e["client"].as_str().unwrap_or_default().to_string(),
                project: e["project"].as_str().unwrap_or_default().to_string(),
                task: e["task"].as_str().unwrap_or_default().to_string(),
                hours: e["hours"].as_f64().unwrap_or(0.0),
                running: e["is_running"].as_bool().unwrap_or(false),
                issue_key: store::issue_key_in(&notes),
                notes,
            }
        })
        .collect();
    let missing: Vec<String> = app.db.write(|st| {
        st.logged.insert(date.to_string(), entries.clone());
        let mut keys: Vec<String> = entries
            .iter()
            .filter_map(|e| e.issue_key.clone())
            .filter(|k| st.item_by_key(k).is_none())
            .collect();
        keys.sort();
        keys.dedup();
        keys
    });
    // An entry naming an issue makes that issue's card, dated by the entry
    // so an old day read back does not look like today's work.
    if !missing.is_empty() && !conns.linear.is_empty() {
        let now = now_ms();
        let at = noon_ms(date).unwrap_or(now).min(now);
        for key in missing {
            if let Ok(Some(issue)) = linear::find_issue(&conns.linear, &key, now).await {
                app.db.write(|st| {
                    if st.item_by_key(&key).is_none() {
                        let title = issue.title.clone();
                        let id = st.create_item(&title, Some(issue), at);
                        if let Some(i) = st.items.get_mut(&id) {
                            i.created_ms = at;
                            i.last_activity_ms = at;
                        }
                    }
                });
            }
        }
    }
    app.cache.lock().expect("cache").logged_fetched.insert(date.to_string(), now_ms());
    Ok(())
}

fn entry_date(app: &App, id: &str) -> Option<String> {
    app.db.read(|st| st.logged.iter().find(|(_, es)| es.iter().any(|e| e.id == id)).map(|(d, _)| d.clone()))
}

#[derive(Deserialize)]
struct EntryEdit {
    #[serde(default)]
    hours: Option<f64>,
    #[serde(default)]
    notes: Option<String>,
}

async fn edit_entry(Ax(app): Ax<Shared>, Path((workspace, id)): Path<(String, String)>, Json(b): Json<EntryEdit>) -> ApiResult {
    if b.hours.is_some_and(|h| !(0.0..=24.0).contains(&h)) {
        return Err(bad("hours must be between 0 and 24"));
    }
    let conns = Connectors::load()?;
    tracker::update_entry(&conns.clockify, &workspace, &id, b.hours, b.notes.as_deref()).await?;
    if let Some(date) = entry_date(&app, &id) {
        refresh_logged(&app, &date).await?;
    }
    Ok(Json(json!({ "ok": true })))
}

async fn remove_entry(Ax(app): Ax<Shared>, Path((workspace, id)): Path<(String, String)>) -> ApiResult {
    let conns = Connectors::load()?;
    tracker::delete_entry(&conns.clockify, &workspace, &id).await?;
    app.db.write(|st| {
        st.reopen_tiles_of_entry(&id);
    });
    if let Some(date) = entry_date(&app, &id) {
        refresh_logged(&app, &date).await?;
    }
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------- sync

async fn sync_now(Ax(app): Ax<Shared>) -> ApiResult {
    {
        let mut c = app.cache.lock().expect("cache");
        c.last_status_ms = 0;
        c.pr_checked.clear();
    }
    // Every desk's reference index is due, and its task is woken rather than
    // waited on: a refresh waiting out its timeouts is not this request's.
    app.refs.forget_checked(None);
    app.refs.wake();
    sync_once(&app, true).await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn sync_once(app: &App, force_issues: bool) {
    let now = now_ms();
    let Ok(conns) = Connectors::load() else { return };

    if now - app.cache.lock().expect("cache").last_status_ms > 5 * 60_000 {
        let mut status = vec![];
        for (kind, list) in [("linear", &conns.linear), ("clockify", &conns.clockify)] {
            for a in list.iter() {
                status.push(check_one(kind, a).await);
            }
        }
        for a in conns.github_accounts() {
            status.push(check_one("github", &a).await);
        }
        let mut c = app.cache.lock().expect("cache");
        c.connectors = status;
        c.last_status_ms = now;
    }

    let open = app.db.read(open_tile_keys);
    type Card = (String, Option<store::IssueRef>, bool, Vec<String>);
    let cards: Vec<Card> = app.db.read(|st| {
        st.items
            .values()
            .filter(|i| visible(st, i, now, app.window_days, &open))
            .map(|i| {
                let repos = i.desk_id.as_ref().and_then(|k| st.desks.get(k)).map(|d| d.github_repos.clone()).unwrap_or_default();
                (i.id.clone(), i.issue.clone(), i.repo_path.is_none(), repos)
            })
            .collect()
    });
    let gh = conns.github_accounts();
    for (id, issue, needs_repo, repos) in cards {
        let Some(issue) = issue else { continue };
        if force_issues || now - issue.refreshed_ms > 3 * 60_000 {
            if let Ok(Some(fresh)) = linear::refresh_issue(&conns.linear, &issue, now).await {
                app.db.write(|st| {
                    let desk = st.desk_for_issue(&fresh);
                    if let Some(i) = st.items.get_mut(&id) {
                        if i.desk_id.is_none() {
                            i.desk_id = desk;
                        }
                        i.issue = Some(fresh);
                    }
                });
            }
        }
        let due = now - app.cache.lock().expect("cache").pr_checked.get(&id).copied().unwrap_or(0) > 5 * 60_000;
        if due && !gh.is_empty() {
            if let Ok(prs) = github::prs_for(&gh, &issue.key, &repos).await {
                let clone = if needs_repo { prs.first().and_then(|p| localrepo::find_clone(&p.repo)) } else { None };
                app.db.write(|st| {
                    if let Some(i) = st.items.get_mut(&id) {
                        if prs.iter().any(|p| !i.prs.iter().any(|q| q.url == p.url)) {
                            i.last_activity_ms = now;
                        }
                        i.prs = prs;
                        if i.repo_path.is_none() {
                            i.repo_path = clone;
                        }
                    }
                });
            }
            app.cache.lock().expect("cache").pr_checked.insert(id, now);
        }
    }

    if let Some((asked_ms, agents)) = live_agents("claude").await {
        let mut c = app.cache.lock().expect("cache");
        c.agents = agents;
        c.agents_ms = asked_ms;
    }
    let today = LocalDays.date(now);
    let fetched = app.cache.lock().expect("cache").logged_fetched.get(&today).copied().unwrap_or(0);
    if force_issues || now - fetched > 2 * 60_000 {
        if let Err(e) = refresh_logged(app, &today).await {
            tracing::warn!("reading Clockify for {today}: {e:#}");
        }
    }
    let due = {
        let fetched = app.cache.lock().expect("cache").logged_fetched.clone();
        app.db.read(|st| past_days_due(st, &fetched, &today, now))
    };
    for day in due {
        if let Err(e) = refresh_logged(app, &day).await {
            tracing::warn!("reading Clockify for {day}: {e:#}");
            // Back off a failed day for the interval rather than retry every pass.
            app.cache.lock().expect("cache").logged_fetched.insert(day, now);
        }
    }
}

/// Every desk's reference index whose five minutes are up (decision 56),
/// one desk at a time, each claimed before its fetch; a deleted desk's
/// index goes.
async fn refresh_refs<F, Fut>(app: &App, mut fetch: F)
where
    F: FnMut(refs::Scope) -> Fut,
    Fut: std::future::Future<Output = refs::Fetched>,
{
    let desks: Vec<(String, refs::Scope)> = app.db.read(|st| st.desks.values().map(|d| (d.id.clone(), refs::Scope::of(d))).collect());
    app.refs.retain(&desks.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>());
    for (id, scope) in desks {
        if !app.refs.claim(&id, now_ms()) {
            continue;
        }
        let started = std::time::Instant::now();
        let got = fetch(scope.clone()).await;
        let changed = app.refs.apply(&id, &scope, got, now_ms());
        tracing::debug!("reference index {id}: refreshed in {} ms, changed: {changed}", started.elapsed().as_millis());
    }
}

/// The reference index's own task (decision 56): a pass every 30 seconds,
/// and at once when `POST /sync` wakes it, over the desks whose five
/// minutes are up. It runs beside the sync loop, never inside it: on a
/// network that drops packets every request waits out its timeout, and that
/// must hold up neither timer catch-up, claim and mail expiry nor
/// `POST /sync`. Only this task refreshes, so passes never overlap.
pub async fn refs_loop(app: Shared) {
    refs_loop_with(app, std::time::Duration::from_secs(30), |app| async move {
        if let Some(suite) = crate::suite::Suite::from_env() {
            removal_pass(&app, &suite, now_ms()).await;
        }
        let Ok(conns) = Connectors::load() else { return };
        let gh = conns.github_accounts();
        let (linear, gh) = (&conns.linear, &gh);
        refresh_refs(&app, |scope| async move { refs::fetch(linear, gh, &scope).await }).await;
        if let Some(suite) = crate::suite::Suite::from_env() {
            close_out_pass(&app, &suite, linear).await;
        }
    })
    .await
}

async fn refs_loop_with<P, Fut>(app: Shared, every: std::time::Duration, mut pass: P)
where
    P: FnMut(Shared) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = app.refs.woken() => {}
        }
        pass(app.clone()).await;
    }
}

/// The sync loop's other half, every 30 seconds whatever the connectors
/// do: a running timer moves up to `now`, and stale tiles, sessions, claims
/// and mail leave the live state. A pass that changes nothing leaves
/// state.json alone.
pub fn housekeep(app: &App, now: i64) {
    tick_timer(app, now);
    let archived = app.db.update(|st| st.prune(now));
    if let Err(e) = app.db.archive(&archived) {
        tracing::warn!("archiving tiles failed: {e:#}");
    }
}

/// Every live Claude Code session — interactive and background — as
/// `claude agents --json` reports it, by session id, with when it was asked:
/// what it reports is as of then, not of when it answers, so a hook landing
/// while it runs stays newer. `None` when the CLI is missing or answers
/// nothing usable; the cards then fall back to the hooks.
async fn live_agents(program: &str) -> Option<(i64, HashMap<String, Value>)> {
    let asked_ms = now_ms();
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::process::Command::new(program).args(["agents", "--json"]).env("EMBARCH_DESK_INTERNAL", "1").output(),
    )
    .await
    .ok()?
    .ok()?;
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let agents = v
        .as_array()?
        .iter()
        .filter_map(|a| a["sessionId"].as_str().map(|id| (id.to_string(), a.clone())))
        .collect();
    Some((asked_ms, agents))
}

pub async fn sync_loop(app: Shared) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        tick.tick().await;
        sync_once(&app, false).await;
        housekeep(&app, now_ms());
    }
}

/// Resolves once the desk is told to stop — Ctrl-C at a terminal, or the
/// SIGTERM systemd sends on every stop and restart — and saves the state on
/// the way out, so a deploy drops none of the last two seconds' hooks. The
/// SIGTERM handler is in place when this returns, not when it is first
/// polled.
pub fn save_on_stop(app: Shared) -> std::io::Result<impl std::future::Future<Output = ()>> {
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    Ok(async move {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        if let Err(e) = app.db.flush() {
            tracing::warn!("saving state on the way out failed: {e:#}");
        }
    })
}

pub async fn flush_loop(app: Shared) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    loop {
        tick.tick().await;
        if let Err(e) = app.db.flush() {
            tracing::warn!("saving state failed: {e:#}");
        }
    }
}

/// `\\wsl.localhost\Ubuntu\` → `Ubuntu`, when the desk runs under WSL.
pub fn detect_wsl_distro() -> Option<String> {
    if let Ok(d) = std::env::var("WSL_DISTRO_NAME") {
        if !d.is_empty() {
            return Some(d);
        }
    }
    let out = std::process::Command::new("wslpath").args(["-w", "/"]).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    s.trim().trim_start_matches('\\').split('\\').nth(1).filter(|d| !d.is_empty()).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::UtcDays;

    #[test]
    fn a_named_project_resolves_in_its_team_and_a_wrong_name_lists_the_team() {
        let rows = vec![
            json!({ "id": "p1", "name": "embarch-ui", "teams": [{ "key": "EMB" }] }),
            json!({ "id": "p2", "name": "embarch-core", "teams": [{ "key": "EMB" }] }),
            json!({ "id": "p3", "name": "embarch-ui", "teams": [{ "key": "OTHER" }] }),
        ];
        assert_eq!(project_id_named(&rows, "emb", "EMBARCH-UI").unwrap(), "p1");
        assert_eq!(project_id_named(&rows, "OTHER", "embarch-ui").unwrap(), "p3");
        let e = project_id_named(&rows, "EMB", "nope").unwrap_err();
        assert!(e.contains("embarch-core") && !e.contains("OTHER"), "{e}");
    }

    const D0: i64 = 1_792_627_200_000;
    const H: i64 = 3_600_000;

    #[test]
    fn the_view_shows_active_cards_with_their_open_tiles_and_hides_archived_ones() {
        let mut st = State::default();
        let a = st.create_item("Active", None, D0);
        let b = st.create_item("Archived", None, D0);
        st.items.get_mut(&b).unwrap().archived = true;
        let old = st.create_item("Old", None, D0 - 30 * 24 * H);
        let mut s = crate::store::testing::session("s");
        s.item_id = Some(a.clone());
        crate::store::record_activity(&mut s, D0 + 9 * H, &UtcDays);
        crate::store::record_activity(&mut s, D0 + 11 * H, &UtcDays);
        st.sessions.insert("s".into(), s);
        let v = view_json(&st, &Cache::default(), D0 + 12 * H, 7, None, &UtcDays);
        let cards = v["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 1, "{v}");
        assert_eq!(cards[0]["id"], a.as_str());
        assert_eq!(cards[0]["tiles"][0]["hours"], 2.0);
        assert_eq!(cards[0]["tiles"][0]["status"], "open");
        assert!(!cards.iter().any(|c| c["id"] == old.as_str()));
    }

    #[test]
    fn pickup_lists_an_issue_whose_card_the_view_window_hides() {
        let mut st = State::default();
        let mk = |k: &str| store::IssueRef { key: k.into(), ..Default::default() };
        st.create_item("on board", Some(mk("ABC-1")), D0);
        st.create_item("quiet", Some(mk("ABC-2")), D0 - 30 * 24 * H);
        let pinned = st.create_item("pinned", Some(mk("ABC-3")), D0 - 30 * 24 * H);
        st.items.get_mut(&pinned).unwrap().pinned = true;
        let gone = st.create_item("archived", Some(mk("ABC-4")), D0);
        st.items.get_mut(&gone).unwrap().archived = true;
        let issues: Vec<Value> = (1..=5).map(|n| json!({ "key": format!("abc-{n}") })).collect();
        let keys: Vec<String> =
            pickup_open(&st, issues, D0 + H, 7).iter().map(|i| i["key"].as_str().unwrap().to_string()).collect();
        assert_eq!(keys, ["abc-2", "abc-4", "abc-5"]);
    }

    #[test]
    fn an_approved_tile_leaves_the_card() {
        let mut st = State::default();
        let a = st.create_item("x", None, D0);
        let t = st.tile_mut(&a, "2026-10-22");
        t.status = TileStatus::Approved;
        t.final_seconds = Some(3600);
        let v = view_json(&st, &Cache::default(), D0 + H, 7, None, &UtcDays);
        assert_eq!(v["cards"][0]["tiles"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn open_drafts_and_a_running_timer_reach_the_view_and_sent_drafts_do_not() {
        let mut st = State::default();
        let a = st.create_item("Bench rework", None, D0);
        for (id, status) in [("d1", "open"), ("d2", "sent")] {
            st.drafts.insert(id.into(), store::Draft {
                id: id.into(), kind: "linear_comment".into(), issue_key: Some("ABC-1".into()), team_key: None,
                title: None, body: "x".into(), item_id: None, created_ms: D0, status: status.into(), url: None,
                project_id: None, reply_to: None, replies: vec![], base: None, repo: None, pr: None, gh_replies: vec![], agent_body: None, versions: vec![], images: vec![],
            });
        }
        st.start_timer(&a, D0 + H, &UtcDays);
        let v = view_json(&st, &Cache::default(), D0 + 2 * H, 7, None, &UtcDays);
        assert_eq!(v["drafts"].as_array().unwrap().len(), 1);
        assert_eq!(v["timer"]["item_id"], a.as_str());
        assert_eq!(v["timer"]["seconds"], 3600);
        assert_eq!(v["cards"][0]["sessions"]["total"], 0, "the timer is not counted as a Claude session");
        assert_eq!(v["sessions_waiting"], 0);
    }

    #[test]
    fn an_open_desk_scopes_the_cards_and_the_hand_holds_every_desks_unsent_tiles() {
        let mut st = State::default();
        let a = st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0);
        let b = st.put_desk(store::Desk { name: "Beta".into(), ..Default::default() }, D0);
        let wa = st.create_item("on alpha", None, D0);
        let wb = st.create_item("on beta", None, D0);
        st.items.get_mut(&wa).unwrap().desk_id = Some(a.clone());
        st.items.get_mut(&wb).unwrap().desk_id = Some(b.clone());
        let mut s1 = crate::store::testing::session("s");
        s1.item_id = Some(wb.clone());
        crate::store::record_activity(&mut s1, D0 + 9 * H, &UtcDays);
        crate::store::record_activity(&mut s1, D0 + 10 * H, &UtcDays);
        st.sessions.insert("s".into(), s1);
        st.ui_desk = Some(a.clone());
        let v = view_json(&st, &Cache::default(), D0 + 11 * H, 7, None, &UtcDays);
        let cards: Vec<&str> = v["cards"].as_array().unwrap().iter().map(|c| c["title"].as_str().unwrap()).collect();
        assert_eq!(cards, ["on alpha"]);
        assert_eq!(v["hand"][0]["item_title"], "on beta");
        assert_eq!(v["hand"][0]["desk"], "Beta");
        assert_eq!(v["hand"][0]["item_id"], wb.as_str());
        assert_eq!(v["open_desk"]["name"], "Alpha");
        st.ui_desk = None;
        let all = view_json(&st, &Cache::default(), D0 + 11 * H, 7, None, &UtcDays);
        assert_eq!(all["cards"].as_array().unwrap().len(), 2, "no desk open shows every card");
    }

    #[test]
    fn the_day_list_groups_by_desk_with_the_open_one_first() {
        let mut st = State::default();
        let a = st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0);
        let b = st.put_desk(store::Desk { name: "Beta".into(), ..Default::default() }, D0);
        for (title, desk) in [("one", &a), ("two", &b)] {
            let w = st.create_item(title, None, D0);
            st.items.get_mut(&w).unwrap().desk_id = Some(desk.clone());
            st.add_line(&w, "2026-10-22", "did a thing", "agent", D0 + H);
        }
        st.ui_desk = Some(b.clone());
        let d = day_json(&st, &Cache::default(), "2026-10-22", D0 + 2 * H);
        let names: Vec<&str> = d["groups"].as_array().unwrap().iter().map(|g| g["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Beta", "Alpha"]);
        assert_eq!(d["groups"][0]["items"][0]["lines"][0]["text"], "did a thing");
        assert_eq!(day_json(&st, &Cache::default(), "2026-10-21", D0)["groups"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn a_tile_proposes_only_the_gap_and_the_day_merges_tracked_entries() {
        let mut st = State::default();
        let issue = store::IssueRef { key: "ABC-1".into(), ..Default::default() };
        let w = st.create_item("Bootload", Some(issue), D0);
        let mut s1 = crate::store::testing::session("s");
        s1.item_id = Some(w.clone());
        crate::store::record_activity(&mut s1, D0 + 9 * H, &UtcDays);
        crate::store::record_activity(&mut s1, D0 + 12 * H, &UtcDays);
        st.sessions.insert("s".into(), s1);
        let entry = |id: u32, key: Option<&str>, hours, notes: &str| store::LoggedEntry {
            id: id.to_string(), issue_key: key.map(str::to_string), hours, notes: notes.into(), project: "P".into(), task: "T".into(), ..Default::default()
        };
        st.logged.insert("2026-10-22".into(), vec![
            entry(1, Some("ABC-1"), 2.0, "ABC-1: bring-up"),
            entry(2, None, 0.5, "Weekly sync"),
        ]);
        let t = tile_json(&st, &w, "2026-10-22");
        assert_eq!((t["captured_hours"].as_f64(), t["logged_hours"].as_f64(), t["hours"].as_f64()), (Some(3.0), Some(2.0), Some(1.0)));
        let d = day_json(&st, &Cache::default(), "2026-10-22", D0 + 13 * H);
        let rows: Vec<&Value> = d["groups"].as_array().unwrap().iter().flat_map(|g| g["items"].as_array().unwrap()).collect();
        let item = rows.iter().find(|r| r["title"] == "Bootload").unwrap();
        assert_eq!(item["logged_hours"], 2.0);
        assert_eq!(item["entries"][0]["id"], "1");
        assert!(rows.iter().any(|r| r["title"] == "Weekly sync" && r["status"] == "tracker_only"));
        assert_eq!(d["total_hours"], 3.5, "1h unsent + 2.5h already in Clockify");
    }

    #[test]
    fn the_hand_puts_the_open_desks_tiles_first_then_oldest_first() {
        let mut st = State::default();
        let a = st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0);
        let b = st.put_desk(store::Desk { name: "Beta".into(), ..Default::default() }, D0);
        let issue = store::IssueRef { key: "ABC-1".into(), ..Default::default() };
        let wa = st.create_item("on alpha", Some(issue), D0);
        let wb = st.create_item("on beta", None, D0);
        st.items.get_mut(&wa).unwrap().desk_id = Some(a.clone());
        st.items.get_mut(&wb).unwrap().desk_id = Some(b.clone());
        for (sid, w, day) in [("s1", &wb, 0), ("s2", &wa, 1), ("s3", &wa, 0)] {
            let mut s = crate::store::testing::session(sid);
            s.item_id = Some(w.clone());
            crate::store::record_activity(&mut s, D0 + day * 24 * H + 9 * H, &UtcDays);
            crate::store::record_activity(&mut s, D0 + day * 24 * H + 10 * H, &UtcDays);
            st.sessions.insert(sid.into(), s);
        }
        st.ui_desk = Some(a.clone());
        let v = view_json(&st, &Cache::default(), D0 + 35 * H, 7, None, &UtcDays);
        let hand: Vec<(&str, &str)> = v["hand"].as_array().unwrap().iter()
            .map(|t| (t["item_title"].as_str().unwrap(), t["date"].as_str().unwrap())).collect();
        assert_eq!(hand, [("on alpha", "2026-10-22"), ("on alpha", "2026-10-23"), ("on beta", "2026-10-22")]);
        assert_eq!(v["hand"][0]["key"], "ABC-1");
        st.items.get_mut(&wb).unwrap().archived = true;
        let v = view_json(&st, &Cache::default(), D0 + 35 * H, 7, None, &UtcDays);
        assert_eq!(v["hand"].as_array().unwrap().len(), 2, "an archived card's tiles leave the hand");
    }

    #[test]
    fn a_tile_the_tracker_already_covers_closes_itself_and_opens_again_when_the_entry_goes() {
        let mut st = State::default();
        let issue = store::IssueRef { key: "ABC-1".into(), ..Default::default() };
        let w = st.create_item("Bootload", Some(issue), D0);
        let mut s1 = crate::store::testing::session("s");
        s1.item_id = Some(w.clone());
        crate::store::record_activity(&mut s1, D0 + 9 * H, &UtcDays);
        crate::store::record_activity(&mut s1, D0 + 10 * H, &UtcDays);
        st.sessions.insert("s".into(), s1);
        st.logged.insert("2026-10-22".into(), vec![store::LoggedEntry {
            id: "1".into(), issue_key: Some("ABC-1".into()), hours: 4.0, notes: "ABC-1: bring-up".into(), ..Default::default()
        }]);
        assert_eq!(tile_json(&st, &w, "2026-10-22")["covered"], true);
        let v = view_json(&st, &Cache::default(), D0 + 11 * H, 7, None, &UtcDays);
        assert_eq!(v["hand"].as_array().unwrap().len(), 0, "{v}");
        assert_eq!(v["cards"][0]["tiles"].as_array().unwrap().len(), 0);
        st.tile_mut(&w, "2026-10-22").hours_override = Some(0.5);
        assert_eq!(tile_json(&st, &w, "2026-10-22")["covered"], false, "hours set by hand are the user's call");
        st.tile_mut(&w, "2026-10-22").hours_override = None;
        st.logged.clear();
        let v = view_json(&st, &Cache::default(), D0 + 11 * H, 7, None, &UtcDays);
        assert_eq!(v["hand"][0]["hours"], 1.0);
    }

    #[test]
    fn a_tile_whose_entry_goes_reopens_on_the_current_gap_and_a_typed_override_is_kept_or_cleared() {
        let mut st = State::default();
        let issue = store::IssueRef { key: "ABC-1".into(), ..Default::default() };
        let w = st.create_item("Bootload", Some(issue), D0);
        let mut s1 = crate::store::testing::session("s");
        s1.item_id = Some(w.clone());
        crate::store::record_activity(&mut s1, D0 + 9 * H, &UtcDays);
        crate::store::record_activity(&mut s1, D0 + 10 * H, &UtcDays);
        st.sessions.insert("s".into(), s1);
        // The state approve_tile leaves: sent hours, no override.
        let t = st.tile_mut(&w, "2026-10-22");
        t.status = TileStatus::Approved;
        t.entry_id = Some("7".into());
        t.final_seconds = Some(3600);
        t.sent_hours = Some(1.0);
        st.logged.insert("2026-10-22".into(), vec![store::LoggedEntry {
            id: "7".into(), issue_key: Some("ABC-1".into()), hours: 1.0, notes: "x".into(), ..Default::default()
        }]);
        assert_eq!(tile_json(&st, &w, "2026-10-22")["hours"], 1.0, "an approved tile reads what it sent");
        // More session time, then the entry is deleted.
        let mut s = st.sessions.remove("s").unwrap();
        crate::store::record_activity(&mut s, D0 + 11 * H, &UtcDays);
        st.sessions.insert("s".into(), s);
        st.logged.clear();
        st.reopen_tiles_of_entry("7");
        let j = tile_json(&st, &w, "2026-10-22");
        assert_eq!(j["status"], "open");
        assert_eq!(j["hours"], 2.0, "the reopened tile proposes the current gap, not the deleted entry's hours");
        st.logged.insert("2026-10-22".into(), vec![store::LoggedEntry {
            id: "8".into(), issue_key: Some("ABC-1".into()), hours: 2.0, notes: "y".into(), ..Default::default()
        }]);
        assert_eq!(tile_json(&st, &w, "2026-10-22")["covered"], true);
        st.logged.clear();
        // A typed override survives a reopen.
        let t = st.tile_mut(&w, "2026-10-22");
        t.hours_override = Some(0.5);
        t.status = TileStatus::Approved;
        t.entry_id = Some("9".into());
        t.sent_hours = Some(0.5);
        st.reopen_tiles_of_entry("9");
        assert_eq!(tile_json(&st, &w, "2026-10-22")["hours"], 0.5);
        // PATCH null clears it; absent leaves it.
        let p: TilePatch = serde_json::from_str(r#"{"note":"n"}"#).unwrap();
        assert_eq!(p.hours, None);
        let p: TilePatch = serde_json::from_str(r#"{"hours":null}"#).unwrap();
        assert_eq!(p.hours, Some(None));
        let p: TilePatch = serde_json::from_str(r#"{"hours":1.5}"#).unwrap();
        assert_eq!(p.hours, Some(Some(1.5)));
        if let Some(h) = Some(None::<f64>) {
            st.tile_mut(&w, "2026-10-22").hours_override = h;
        }
        assert_eq!(tile_json(&st, &w, "2026-10-22")["hours"], 2.0);
    }

    #[test]
    fn an_approved_tile_with_time_since_its_send_is_dealt_again_as_a_continuation() {
        let mut st = State::default();
        let issue = store::IssueRef { key: "ABC-1".into(), ..Default::default() };
        let w = st.create_item("Bootload", Some(issue), D0);
        let mut s1 = crate::store::testing::session("s");
        s1.item_id = Some(w.clone());
        crate::store::record_activity(&mut s1, D0 + 9 * H, &UtcDays);
        crate::store::record_activity(&mut s1, D0 + 13 * H, &UtcDays);
        st.sessions.insert("s".into(), s1);
        st.add_line(&w, "2026-10-22", "sent with the entry", "agent", D0 + 9 * H);
        st.add_line(&w, "2026-10-22", "after the send", "agent", D0 + 12 * H);
        let t = st.tile_mut(&w, "2026-10-22");
        t.status = TileStatus::Approved;
        t.final_seconds = Some(3600);
        t.sent_hours = Some(1.5);
        t.entry_id = Some("7".into());
        t.acted_ms = Some(D0 + 10 * H);
        t.note = Some("ABC-1: bring-up".into());
        st.logged.insert("2026-10-22".into(), vec![store::LoggedEntry {
            id: "7".into(), issue_key: Some("ABC-1".into()), hours: 1.5, notes: "ABC-1: bring-up".into(), ..Default::default()
        }]);
        let v = view_json(&st, &Cache::default(), D0 + 13 * H, 7, None, &UtcDays);
        let t = &v["hand"][0];
        assert_eq!((t["more"].as_bool(), t["hours"].as_f64(), t["logged_hours"].as_f64()), (Some(true), Some(3.0), Some(1.5)), "{t}");
        assert_eq!(t["lines"].as_array().unwrap().len(), 1);
        assert_eq!(t["lines"][0]["text"], "after the send");
        assert_eq!((t["note"].clone(), t["sent_note"].as_str()), (Value::Null, Some("ABC-1: bring-up")), "not ready until someone looks");
        let d = day_json(&st, &Cache::default(), "2026-10-22", D0 + 13 * H);
        assert_eq!(d["unsent_hours"], 3.0);
        assert_eq!(d["total_hours"], 4.5);
        assert_eq!(past_days_due(&st, &HashMap::new(), "2026-10-23", D0 + 30 * H), ["2026-10-22"]);
        // ✕ drops only the time since: the record stays approved.
        let live = st.live_seconds(&w, "2026-10-22");
        st.tile_mut(&w, "2026-10-22").final_seconds = Some(live);
        assert!(require_waiting(&st, &format!("{w}@2026-10-22")).is_err());
        let v = view_json(&st, &Cache::default(), D0 + 13 * H, 7, None, &UtcDays);
        assert_eq!(v["hand"].as_array().unwrap().len(), 0);
        assert_eq!(tile_json(&st, &w, "2026-10-22")["status"], "approved");
    }

    #[test]
    fn past_days_with_waiting_tiles_are_read_once_each_per_interval_and_a_moved_gap_refuses_an_override() {
        let mut st = State::default();
        for (n, title) in ["a", "b", "c"].iter().enumerate() {
            let w = st.create_item(title, None, D0);
            for day in ["2026-10-21", "2026-10-22"] {
                if n < 2 || day == "2026-10-22" {
                    st.tile_mut(&w, day);
                }
            }
            st.tile_mut(&w, "2026-10-23");
        }
        let done = st.create_item("done", None, D0);
        st.tile_mut(&done, "2026-10-20").status = TileStatus::Approved;
        let mut fetched = HashMap::new();
        let now = D0 + 100 * H;
        let due = past_days_due(&st, &fetched, "2026-10-23", now);
        assert_eq!(due, ["2026-10-21", "2026-10-22"], "one read per distinct earlier day, not per tile, and not today or an acted-on tile's day");
        fetched.insert("2026-10-21".to_string(), now - 60_000);
        assert_eq!(past_days_due(&st, &fetched, "2026-10-23", now), ["2026-10-22"], "a fresh read is left alone");
        fetched.insert("2026-10-21".to_string(), now - PAST_DAY_REFRESH_MS - 1);
        assert_eq!(past_days_due(&st, &fetched, "2026-10-23", now).len(), 2);
        assert!(gap_moved_under_override(2.0, 1.0, Some(2.0)));
        assert!(!gap_moved_under_override(2.0, 2.0, Some(2.0)));
        assert!(!gap_moved_under_override(2.0, 1.0, None), "with no override ✓ sends the fresh gap");
    }

    #[test]
    fn a_folded_tile_sends_its_time_and_lines_with_the_later_one() {
        let mut st = State::default();
        let w = st.create_item("Comms", None, D0);
        for (sid, day, hours) in [("s1", 0, 2), ("s2", 2, 3)] {
            let mut s = crate::store::testing::session(sid);
            s.item_id = Some(w.clone());
            crate::store::record_activity(&mut s, D0 + day * 24 * H + 9 * H, &UtcDays);
            crate::store::record_activity(&mut s, D0 + day * 24 * H + (9 + hours) * H, &UtcDays);
            st.sessions.insert(sid.into(), s);
        }
        st.add_line(&w, "2026-10-22", "read the contract", "agent", D0 + 10 * H);
        st.add_line(&w, "2026-10-24", "wrote the link", "agent", D0 + 58 * H);
        st.logged.insert("2026-10-22".into(), vec![store::LoggedEntry { id: "1".into(), hours: 0.5, notes: "x".into(), ..Default::default() }]);
        st.items.get_mut(&w).unwrap().issue = Some(store::IssueRef { key: "ABC-1".into(), ..Default::default() });
        st.logged.get_mut("2026-10-22").unwrap()[0].issue_key = Some("ABC-1".into());
        assert!(st.fold_tile(&w, "2026-10-22", "2026-10-22", D0).is_err());
        assert!(st.fold_tile(&w, "2026-10-22", "2026-10-23", D0).is_err(), "no tile that day");
        st.fold_tile(&w, "2026-10-22", "2026-10-24", D0 + 60 * H).unwrap();
        let v = view_json(&st, &Cache::default(), D0 + 60 * H, 7, None, &UtcDays);
        let hand = v["hand"].as_array().unwrap();
        assert_eq!(hand.len(), 1, "{v}");
        assert_eq!((hand[0]["date"].as_str(), hand[0]["hours"].as_f64()), (Some("2026-10-24"), Some(4.5)), "the half hour Clockify held is not carried");
        let notes: Vec<String> = st.day_notes(&w, "2026-10-24", &UtcDays).into_iter().map(|l| l.text).collect();
        assert_eq!(notes, ["read the contract", "wrote the link"]);
        assert_eq!(hand[0]["lines"].as_array().unwrap().len(), 2, "the card shows the lines it will send");
        assert!(st.fold_tile(&w, "2026-10-22", "2026-10-24", D0).is_err(), "already folded");
        let d = day_json(&st, &Cache::default(), "2026-10-22", D0 + 60 * H);
        assert_eq!(d["groups"][0]["items"][0]["folded_into"], "2026-10-24");
        assert_eq!(d["unsent_hours"], 0.0);
        // A week on, the folded tile stays while its target is open.
        st.prune(D0 + 60 * H + store::ARCHIVE_AFTER_MS + H);
        assert_eq!(tile_json(&st, &w, "2026-10-24")["hours"], 4.5);
    }

    #[test]
    fn a_fold_goes_only_to_a_later_real_day_and_a_tile_id_names_a_real_day() {
        let mut st = State::default();
        let w = st.create_item("Comms", None, D0);
        for (sid, day) in [("s1", 0), ("s2", 2)] {
            let mut s = crate::store::testing::session(sid);
            s.item_id = Some(w.clone());
            crate::store::record_activity(&mut s, D0 + day * 24 * H + 9 * H, &UtcDays);
            crate::store::record_activity(&mut s, D0 + day * 24 * H + 10 * H, &UtcDays);
            st.sessions.insert(sid.into(), s);
        }
        for bad_into in ["2026-10-22", "2026-10-20", "2026-10-24x", "later", "2026-1-24", "2026-13-24", ""] {
            assert!(st.fold_tile(&w, "2026-10-22", bad_into, D0).is_err(), "{bad_into}");
        }
        assert!(st.fold_tile(&w, "2026-10-24", "2026-10-22", D0).is_err(), "an earlier day");
        assert!(st.fold_tile(&w, "nope", "2026-10-24", D0).is_err());
        assert!(st.tiles.values().all(|t| t.status == TileStatus::Open), "nothing changed");
        assert!(split_tile_id("w1@2026-10-22").is_ok());
        for id in ["w1", "w1@tomorrow", "w1@2026-02-30", "w1@", "w1@2026-1-2"] {
            assert!(split_tile_id(id).is_err(), "{id}");
        }
    }

    #[test]
    fn a_folded_day_reports_the_hours_it_carried_not_less_the_tracked_hours_twice() {
        let mut st = State::default();
        let w = st.create_item("Comms", Some(store::IssueRef { key: "ABC-1".into(), ..Default::default() }), D0);
        for (sid, day, hours) in [("s1", 0, 3), ("s2", 2, 1)] {
            let mut s = crate::store::testing::session(sid);
            s.item_id = Some(w.clone());
            crate::store::record_activity(&mut s, D0 + day * 24 * H + 9 * H, &UtcDays);
            crate::store::record_activity(&mut s, D0 + day * 24 * H + (9 + hours) * H, &UtcDays);
            st.sessions.insert(sid.into(), s);
        }
        st.logged.insert("2026-10-22".into(), vec![store::LoggedEntry {
            id: "1".into(), issue_key: Some("ABC-1".into()), hours: 0.5, notes: "x".into(), ..Default::default()
        }]);
        st.fold_tile(&w, "2026-10-22", "2026-10-24", D0 + 60 * H).unwrap();
        let t = tile_json(&st, &w, "2026-10-22");
        assert_eq!((t["hours"].as_f64(), t["captured_hours"].as_f64(), t["logged_hours"].as_f64()), (Some(2.5), Some(2.5), Some(0.5)), "{t}");
        assert_eq!(t["covered"], false);
        let d = day_json(&st, &Cache::default(), "2026-10-22", D0 + 60 * H);
        let row = &d["groups"][0]["items"][0];
        assert_eq!((row["hours"].as_f64(), row["captured_hours"].as_f64()), (Some(2.5), Some(2.5)), "{row}");
        assert_eq!(tile_json(&st, &w, "2026-10-24")["hours"], 3.5, "the target carries it once");
    }

    /// Two items with time on 2026-10-22 (`5h` and `1h`) and one with none.
    fn three_items_one_day(st: &mut State) -> (String, String, String) {
        let a = st.create_item("umbrella", Some(store::IssueRef { key: "ABC-1".into(), ..Default::default() }), D0);
        let b = st.create_item("sub", Some(store::IssueRef { key: "ABC-2".into(), ..Default::default() }), D0);
        let c = st.create_item("other", None, D0);
        for (sid, w, hours) in [("s1", &a, 5), ("s2", &c, 1)] {
            let mut s = crate::store::testing::session(sid);
            s.item_id = Some(w.clone());
            crate::store::record_activity(&mut s, D0 + 9 * H, &UtcDays);
            crate::store::record_activity(&mut s, D0 + (9 + hours) * H, &UtcDays);
            st.sessions.insert(sid.into(), s);
        }
        (a, b, c)
    }

    #[test]
    fn a_move_splits_a_tiles_hours_onto_another_items_tile_and_the_two_sum_to_the_original() {
        let mut st = State::default();
        let (a, b, c) = three_items_one_day(&mut st);
        st.add_line(&a, "2026-10-22", "worked on the sub-issue", "agent", D0 + 10 * H);
        st.add_line(&a, "2026-10-22", "worked on the umbrella", "agent", D0 + 11 * H);
        let line = st.tiles[&format!("{a}@2026-10-22")].lines[0].id.clone();
        let unsent = day_json(&st, &Cache::default(), "2026-10-22", D0 + 15 * H)["unsent_hours"].clone();
        assert_eq!(unsent, 6.0);
        assert!(!st.tile_keys().contains(&(b.clone(), "2026-10-22".into())), "no time, no tile");

        st.move_hours(&a, &b, "2026-10-22", 2.0, std::slice::from_ref(&line), D0 + 15 * H).unwrap();
        let (ta, tb) = (tile_json(&st, &a, "2026-10-22"), tile_json(&st, &b, "2026-10-22"));
        assert_eq!((ta["hours"].as_f64(), tb["hours"].as_f64()), (Some(3.0), Some(2.0)), "{ta} {tb}");
        assert_eq!((ta["status"].as_str(), tb["status"].as_str()), (Some("open"), Some("open")));
        let texts = |t: &Value| t["lines"].as_array().unwrap().iter().map(|l| l["text"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!((texts(&ta), texts(&tb)), (vec!["worked on the umbrella".to_string()], vec!["worked on the sub-issue".to_string()]));

        // Onto a tile with its own time: its hours, plus the move.
        st.move_hours(&a, &c, "2026-10-22", 0.75, &[], D0 + 15 * H).unwrap();
        assert_eq!(tile_json(&st, &a, "2026-10-22")["hours"], 2.25);
        assert_eq!(tile_json(&st, &c, "2026-10-22")["hours"], 1.75);

        // The target shows on the Desk tab: in the hand, on its card, in the day.
        let v = view_json(&st, &Cache::default(), D0 + 15 * H, 7, None, &UtcDays);
        let hand: Vec<(&str, f64)> = v["hand"].as_array().unwrap().iter().map(|t| (t["item_title"].as_str().unwrap(), t["hours"].as_f64().unwrap())).collect();
        assert!(hand.contains(&("sub", 2.0)), "{hand:?}");
        let card = v["cards"].as_array().unwrap().iter().find(|c| c["id"] == b.as_str()).expect("the target's card");
        assert_eq!(card["tiles"][0]["hours"], 2.0);
        let d = day_json(&st, &Cache::default(), "2026-10-22", D0 + 15 * H);
        let rows: Vec<&Value> = d["groups"].as_array().unwrap().iter().flat_map(|g| g["items"].as_array().unwrap()).collect();
        let row = rows.iter().find(|r| r["id"] == b.as_str()).expect("the target's row in the day");
        assert_eq!((row["tile"].as_str(), row["hours"].as_f64()), (Some(format!("{b}@2026-10-22").as_str()), Some(2.0)));
        assert_eq!(d["unsent_hours"], unsent, "a move changes no total");

        // The rest, back to zero: the source stays open at 0 h, for its ✕.
        st.move_hours(&a, &b, "2026-10-22", 2.25, &[], D0 + 16 * H).unwrap();
        assert_eq!(tile_json(&st, &a, "2026-10-22")["hours"], 0.0);
        assert_eq!(tile_json(&st, &b, "2026-10-22")["hours"], 4.25);
        assert!(open_tile_keys(&st).contains(&(a.clone(), "2026-10-22".into())));
    }

    #[test]
    fn a_move_from_or_to_a_sent_discarded_or_folded_tile_is_refused_naming_its_state_and_changes_nothing() {
        let mut st = State::default();
        let (a, b, c) = three_items_one_day(&mut st);
        let id = |w: &str| format!("{w}@2026-10-22");
        let set = |st: &mut State, w: &str, s: TileStatus| st.tile_mut(w, "2026-10-22").status = s;
        let refused = |st: &mut State, from: &str, to: &str, hours: f64, lines: &[String]| -> String {
            let before = serde_json::to_string(&st.tiles).unwrap();
            let e = st.move_hours(from, to, "2026-10-22", hours, lines, D0).expect_err("moved");
            assert_eq!(serde_json::to_string(&st.tiles).unwrap(), before, "a refusal changed a tile: {e}");
            e
        };
        assert!(refused(&mut st, &a, &b, 5.5, &[]).contains("proposes 5.00 h"));
        assert!(refused(&mut st, &a, &a, 1.0, &[]).contains("another work item"));
        assert!(refused(&mut st, &a, &b, 0.0, &[]).contains("nothing to move"));
        assert!(refused(&mut st, &a, &b, -1.0, &[]).contains("0 or more"));
        assert!(refused(&mut st, &a, &b, 1.0, &["n-none".into()]).contains("no line n-none"));
        assert!(refused(&mut st, &b, &a, 1.0, &[]).contains("no tile on 2026-10-22"), "the source needs time or a record");
        assert!(refused(&mut st, &a, "w-none", 1.0, &[]).contains("no work item w-none"));
        assert!(st.move_hours(&a, &b, "2026-10-2", 1.0, &[], D0).is_err());

        set(&mut st, &a, TileStatus::Approved);
        assert!(refused(&mut st, &a, &b, 1.0, &[]).contains("already in Clockify (sent)"));
        set(&mut st, &a, TileStatus::Discarded);
        assert!(refused(&mut st, &a, &b, 1.0, &[]).contains("was discarded"));
        set(&mut st, &a, TileStatus::Folded);
        st.tile_mut(&a, "2026-10-22").folded_into = Some("2026-10-24".into());
        assert!(refused(&mut st, &a, &b, 1.0, &[]).contains("was folded into 2026-10-24"));
        set(&mut st, &a, TileStatus::Open);

        set(&mut st, &c, TileStatus::Approved);
        let e = refused(&mut st, &a, &c, 1.0, &[]);
        assert!(e.contains(&c) && e.contains("already in Clockify"), "{e}");
        set(&mut st, &c, TileStatus::Open);
        st.items.get_mut(&b).unwrap().archived = true;
        assert!(refused(&mut st, &a, &b, 1.0, &[]).contains("archived"));
        st.items.get_mut(&b).unwrap().archived = false;
        st.tile_mut(&c, "2026-10-22").hours_override = Some(23.5);
        assert!(refused(&mut st, &a, &c, 1.0, &[]).contains("past 24"));
        assert!(!st.tiles.contains_key(&id(&b)), "no target tile was made");
    }

    #[tokio::test]
    async fn the_move_route_takes_an_issue_key_or_an_item_id_and_answers_both_tiles() {
        let (app, dir) = scratch_app();
        let (a, b, _) = app.db.write(three_items_one_day);
        let body = |v: Value| Json(serde_json::from_value::<MoveBody>(v).unwrap());
        let tile = format!("{a}@2026-10-22");
        let Ok(Json(v)) = move_tile(Ax(app.clone()), Path(tile.clone()), body(json!({"to_item": "abc-2", "hours": 1.5}))).await else { panic!("by key") };
        assert_eq!((v["from"]["hours"].as_f64(), v["to"]["hours"].as_f64()), (Some(3.5), Some(1.5)), "{v}");
        assert_eq!(v["to"]["id"], format!("{b}@2026-10-22"));
        let Ok(Json(v)) = move_tile(Ax(app.clone()), Path(tile.clone()), body(json!({"to_item": b, "hours": 0.5}))).await else { panic!("by id") };
        assert_eq!(v["to"]["hours"], 2.0);
        let Err(ApiError(code, msg)) = move_tile(Ax(app.clone()), Path(tile.clone()), body(json!({"to_item": "NOPE-1", "hours": 1}))).await else { panic!("unknown") };
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert!(msg.contains("NOPE-1"), "{msg}");
        app.db.write(|st| st.tile_mut(&a, "2026-10-22").status = TileStatus::Approved);
        let Err(ApiError(code, msg)) = move_tile(Ax(app.clone()), Path(tile), body(json!({"to_item": b, "hours": 1}))).await else { panic!("sent") };
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(msg.contains("sent"), "{msg}");
        assert!(serde_json::from_value::<MoveBody>(json!({"to_item": b, "hours": 1, "into": "x"})).is_err(), "an unknown field is refused");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn typed_hours_set_an_open_tile_make_a_cards_tile_and_clear_back_to_computed() {
        let mut st = State::default();
        let (a, b, _) = three_items_one_day(&mut st);
        let hours = |st: &State, w: &str| tile_json(st, w, "2026-10-22")["hours"].as_f64();

        st.set_hours(&a, "2026-10-22", Some(1.234)).unwrap();
        assert_eq!(hours(&st, &a), Some(1.23), "to the hundredth");
        let d = day_json(&st, &Cache::default(), "2026-10-22", D0 + 15 * H);
        assert!((d["unsent_hours"].as_f64().unwrap() - 2.23).abs() < 1e-9, "typed hours change the day's total, unlike a move: {}", d["unsent_hours"]);

        assert!(!st.tile_keys().contains(&(b.clone(), "2026-10-22".into())));
        st.set_hours(&b, "2026-10-22", Some(0.75)).unwrap();
        assert_eq!(hours(&st, &b), Some(0.75), "a card with no time that day gets its tile");
        assert_eq!(tile_json(&st, &b, "2026-10-22")["status"], "open");

        st.set_hours(&a, "2026-10-22", None).unwrap();
        assert_eq!(hours(&st, &a), Some(5.0), "null goes back to computed");
        let before = serde_json::to_string(&st.tiles).unwrap();
        st.set_hours(&a, "2026-10-23", None).unwrap();
        assert_eq!(serde_json::to_string(&st.tiles).unwrap(), before, "clearing a day with no tile makes none");
    }

    #[test]
    fn typed_hours_on_a_sent_discarded_folded_or_archived_tile_are_refused_naming_why_and_change_nothing() {
        let mut st = State::default();
        let (a, b, _) = three_items_one_day(&mut st);
        let set = |st: &mut State, s: TileStatus| st.tile_mut(&a, "2026-10-22").status = s;
        let refused = |st: &mut State, w: &str, date: &str, h: Option<f64>| -> String {
            let before = serde_json::to_string(&st.tiles).unwrap();
            let e = st.set_hours(w, date, h).expect_err("set");
            assert_eq!(serde_json::to_string(&st.tiles).unwrap(), before, "a refusal changed a tile: {e}");
            e
        };
        assert!(refused(&mut st, &a, "2026-10-22", Some(24.5)).contains("0 to 24"));
        assert!(refused(&mut st, &a, "2026-10-22", Some(-1.0)).contains("0 to 24"));
        assert!(refused(&mut st, &a, "2026-10-22", Some(f64::NAN)).contains("0 to 24"));
        assert!(refused(&mut st, &a, "2026-10-2", Some(1.0)).contains("YYYY-MM-DD"));
        assert!(refused(&mut st, "w-none", "2026-10-22", Some(1.0)).contains("no work item w-none"));

        set(&mut st, TileStatus::Approved);
        assert!(refused(&mut st, &a, "2026-10-22", Some(1.0)).contains("already in Clockify (sent)"));
        assert!(refused(&mut st, &a, "2026-10-22", None).contains("already in Clockify (sent)"));
        set(&mut st, TileStatus::Discarded);
        assert!(refused(&mut st, &a, "2026-10-22", Some(1.0)).contains("was discarded"));
        set(&mut st, TileStatus::Folded);
        st.tile_mut(&a, "2026-10-22").folded_into = Some("2026-10-24".into());
        assert!(refused(&mut st, &a, "2026-10-22", Some(1.0)).contains("was folded into 2026-10-24"));

        st.items.get_mut(&b).unwrap().archived = true;
        assert!(refused(&mut st, &b, "2026-10-22", Some(1.0)).contains("archived"));
        assert!(!st.tiles.contains_key(&format!("{b}@2026-10-22")), "no tile was made");
    }

    #[tokio::test]
    async fn the_hours_route_takes_an_issue_key_or_an_item_id_and_needs_the_hours_field() {
        let (app, dir) = scratch_app();
        let (a, b, _) = app.db.write(three_items_one_day);
        let body = |v: Value| Json(serde_json::from_value::<HoursBody>(v).unwrap());
        let Ok(Json(v)) = set_tile_hours(Ax(app.clone()), Path("abc-2@2026-10-22".into()), body(json!({"hours": 0.92}))).await else { panic!("by key") };
        assert_eq!((v["id"].as_str(), v["hours"].as_f64()), (Some(format!("{b}@2026-10-22").as_str()), Some(0.92)), "{v}");
        let tile = format!("{a}@2026-10-22");
        let Ok(Json(v)) = set_tile_hours(Ax(app.clone()), Path(tile.clone()), body(json!({"hours": 2}))).await else { panic!("by id") };
        assert_eq!(v["hours"], 2.0);
        let Ok(Json(v)) = set_tile_hours(Ax(app.clone()), Path(tile.clone()), body(json!({"hours": null}))).await else { panic!("clear") };
        assert_eq!(v["hours"], 5.0);
        assert!(serde_json::from_value::<HoursBody>(json!({})).is_err(), "a body without hours clears nothing");
        assert!(serde_json::from_value::<HoursBody>(json!({"hours": 1, "note": "x"})).is_err(), "an unknown field is refused");
        let Err(ApiError(code, msg)) = set_tile_hours(Ax(app.clone()), Path("NOPE-1@2026-10-22".into()), body(json!({"hours": 1}))).await else { panic!("unknown") };
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert!(msg.contains("NOPE-1"), "{msg}");
        app.db.write(|st| st.tile_mut(&a, "2026-10-22").status = TileStatus::Approved);
        let Err(ApiError(code, msg)) = set_tile_hours(Ax(app.clone()), Path(tile), body(json!({"hours": 1}))).await else { panic!("sent") };
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(msg.contains("sent"), "{msg}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_approve_note_falls_back_to_the_lines_of_the_folded_tiles_too() {
        let mut st = State::default();
        let w = st.create_item("Comms", None, D0);
        for (sid, day) in [("s1", 0), ("s2", 2)] {
            let mut s = crate::store::testing::session(sid);
            s.item_id = Some(w.clone());
            crate::store::record_activity(&mut s, D0 + day * 24 * H + 9 * H, &UtcDays);
            crate::store::record_activity(&mut s, D0 + day * 24 * H + 10 * H, &UtcDays);
            st.sessions.insert(sid.into(), s);
        }
        st.add_line(&w, "2026-10-22", "read the contract", "agent", D0 + 10 * H);
        st.fold_tile(&w, "2026-10-22", "2026-10-24", D0 + 60 * H).unwrap();
        assert!(st.tiles[&format!("{w}@2026-10-24")].lines.is_empty(), "the target has none of its own");
        assert_eq!(approve_fallback_note(&st, &w, "2026-10-24"), "read the contract");
    }

    #[test]
    fn a_cards_live_sessions_carry_state_last_reply_and_both_links() {
        let mut st = State::default();
        let w = st.create_item("x", None, D0);
        let mut s1 = crate::store::testing::session("abc-123");
        s1.item_id = Some(w.clone());
        let dir = std::env::temp_dir().join(format!("desk-folder-{}", crate::paths::random_hex(4).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        s1.cwd = cwd.clone();
        s1.last_reply = Some("Here is the summary.".into());
        crate::store::record_activity(&mut s1, D0 + H, &UtcDays);
        st.sessions.insert("abc-123".into(), s1);
        let mut cache = Cache { wsl_distro: Some("Ubuntu".into()), agents_ms: D0 + 2 * H, ..Default::default() };
        cache.agents.insert("abc-123".into(), json!({"sessionId": "abc-123", "status": "waiting", "waitingFor": "permission prompt", "name": "fw-abc-1"}));
        let v = view_json(&st, &cache, D0 + 2 * H, 7, None, &UtcDays);
        let row = &v["cards"][0]["live_sessions"][0];
        assert_eq!((row["status"].as_str(), row["waiting_for"].as_str()), (Some("waiting"), Some("permission prompt")));
        assert_eq!(row["answer_url"], "https://claude.ai/code/abc-123");
        assert_eq!(row["session_uri"], "vscode://anthropic.claude-code/open?session=abc-123");
        assert_eq!(row["folder_uri"], uri::folder_uri(&cwd, Some("Ubuntu")));
        assert_eq!(row["folder_missing"], false);
        assert_eq!(row["last_reply"], "Here is the summary.");
        let listed = &v["sessions"][0];
        assert_eq!(listed["folder_uri"], row["folder_uri"], "the session list carries the links too (decision 71)");
        assert_eq!(listed["session_uri"], row["session_uri"]);
    }

    #[test]
    fn a_session_whose_folder_is_gone_says_so_and_carries_no_folder_link() {
        let mut st = State::default();
        let w = st.create_item("x", None, D0);
        let mut s1 = crate::store::testing::session("gone-1");
        s1.item_id = Some(w.clone());
        s1.cwd = std::env::temp_dir().join(format!("desk-gone-{}", crate::paths::random_hex(4).unwrap())).to_string_lossy().into_owned();
        crate::store::record_activity(&mut s1, D0 + H, &UtcDays);
        st.sessions.insert("gone-1".into(), s1);
        let mut cache = Cache { wsl_distro: Some("Ubuntu".into()), agents_ms: D0 + 2 * H, ..Default::default() };
        cache.agents.insert("gone-1".into(), json!({"sessionId": "gone-1", "status": "idle"}));
        let v = view_json(&st, &cache, D0 + 2 * H, 7, None, &UtcDays);
        for row in [&v["cards"][0]["live_sessions"][0], &v["sessions"][0]] {
            assert_eq!(row["folder_missing"], true, "{row}");
            assert!(row["folder_uri"].is_null(), "{row}");
            assert!(row["session_uri"].is_string(), "the session link stays: {row}");
        }
    }

    #[test]
    fn the_start_prompt_names_the_issue_the_tool_and_the_branch() {
        let issue = store::IssueRef { key: "ABC-7".into(), title: "Loader".into(), url: "https://linear.app/x/issue/ABC-7".into(), ..Default::default() };
        let p = start_prompt(&issue, "w9", "user/abc-7-loader");
        assert!(p.contains("ABC-7") && p.contains("linear_get_issue") && p.contains("user/abc-7-loader") && p.contains("wait for my first instruction"));
    }

    #[test]
    fn the_promptu_starter_names_the_item_the_key_and_the_title_on_one_line() {
        let issue = store::IssueRef { key: "ABC-7".into(), title: "Loader  retries\nafter a reset".into(), url: "https://linear.app/x/issue/ABC-7".into(), ..Default::default() };
        assert_eq!(promptu_prompt(&issue, "w9"), "/promptu --item w9 Work on ABC-7 — Loader retries after a reset");
        assert_eq!(
            uri::claude_uri(&promptu_prompt(&issue, "w9")),
            "vscode://anthropic.claude-code/open?prompt=%2Fpromptu%20--item%20w9%20Work%20on%20ABC-7%20%E2%80%94%20Loader%20retries%20after%20a%20reset"
        );
    }

    #[test]
    fn the_panel_gets_promptu_only_when_it_is_on_and_installed() {
        assert_eq!(pick_starter(true, true), (Starter::Promptu, None));
        assert_eq!(pick_starter(true, false), (Starter::Summarize, Some(PROMPTU_ABSENT)), "absent: the old starter, and a warning");
        assert_eq!(pick_starter(false, true), (Starter::Summarize, None), "turned off: the old starter, nothing to warn of");
        assert_eq!(pick_starter(false, false), (Starter::Summarize, None));
    }

    #[tokio::test]
    async fn the_feel_route_refuses_a_bad_feel_or_week_before_any_command_runs() {
        let (app, dir) = scratch_app();
        let post = |week: &str, feel: &str| promptu_feel(Ax(app.clone()), Path(week.to_string()), Json(FeelBody { feel: feel.to_string() }));
        assert!(post("2026-W48", "great").await.is_err(), "not better, same or worse");
        assert!(post("2026-W48", "").await.is_err());
        assert!(post("--json", "same").await.is_err(), "a week that reads as a flag");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_settings_route_takes_and_gives_back_promptu() {
        let (app, dir) = scratch_app();
        let Ok(Json(v)) = get_settings(Ax(app.clone())).await else { panic!("settings") };
        assert_eq!((v["chat_panel"].as_bool(), v["promptu"].as_bool()), (Some(false), Some(true)), "promptu is on by default");
        let put = |b: Value| put_settings(Ax(app.clone()), Json(serde_json::from_value(b).unwrap()));
        let Ok(Json(v)) = put(json!({"promptu": false})).await else { panic!("put") };
        assert_eq!((v["chat_panel"].as_bool(), v["promptu"].as_bool()), (Some(false), Some(false)));
        let Ok(Json(v)) = put(json!({"chat_panel": true})).await else { panic!("put") };
        assert_eq!((v["chat_panel"].as_bool(), v["promptu"].as_bool()), (Some(true), Some(false)), "a patch leaves the other setting alone");
        assert!(!app.db.read(|st| st.settings.promptu));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_time_and_direct_write_settings_default_to_the_work_desks_behaviour_and_refuse_a_timer_when_off() {
        let (app, dir) = scratch_app();
        let Ok(Json(v)) = get_settings(Ax(app.clone())).await else { panic!("settings") };
        assert_eq!((v["time"].as_bool(), v["direct_writes"].as_bool()), (Some(true), Some(false)));
        let put = |b: Value| put_settings(Ax(app.clone()), Json(serde_json::from_value(b).unwrap()));
        let Ok(Json(v)) = put(json!({"time": false, "direct_writes": true})).await else { panic!("put") };
        assert_eq!((v["time"].as_bool(), v["promptu"].as_bool(), v["direct_writes"].as_bool()), (Some(false), Some(true), Some(true)));
        let body = serde_json::from_value(json!({"new_title": "x"})).unwrap();
        assert!(timer_start(Ax(app.clone()), HeaderMap::new(), Json(body)).await.is_err(), "no timer on a desk that captures no time");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A sign-in link works once, within its 10 minutes, and only for the
    /// state the desk handed out; a refused login is reported, not kept.
    #[tokio::test]
    async fn a_linear_sign_in_link_works_once_and_reports_a_refusal() {
        let (app, dir) = scratch_app();
        let fresh = |started_ms| SignIn {
            label: "client".into(),
            client_id: "cid".into(),
            verifier: "v".into(),
            redirect: "http://127.0.0.1:4891/oauth/linear/callback".into(),
            started_ms,
            outcome: None,
        };
        app.cache.lock().unwrap().signins.insert("st".into(), fresh(now_ms()));
        app.cache.lock().unwrap().signins.insert("old".into(), fresh(now_ms() - SIGN_IN_LIFE_MS - 1));
        let back = |q: &[(&str, &str)]| {
            let q = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            linear_signin_callback(Ax(app.clone()), Query(q))
        };
        let status = |st: &str| linear_signin_status(Ax(app.clone()), Path(st.into()));
        let Ok(Json(v)) = status("st").await else { panic!("status") };
        assert_eq!(v["status"], "waiting");
        let page = back(&[("state", "st"), ("error", "access_denied")]).await.0;
        assert!(page.contains("Not signed in") && page.contains("access_denied"), "{page}");
        let Ok(Json(v)) = status("st").await else { panic!("status") };
        assert_eq!((v["status"].as_str(), v["label"].as_str()), (Some("failed"), Some("client")));
        assert!(back(&[("state", "st"), ("code", "c")]).await.0.contains("unknown, used or expired"), "a link works once");
        assert!(back(&[("state", "old"), ("code", "c")]).await.0.contains("unknown, used or expired"), "and only within its 10 minutes");
        assert!(back(&[("state", "nope"), ("code", "c")]).await.0.contains("unknown, used or expired"));
        assert!(status("old").await.is_err());
        let page = signin_page(false, "<script>");
        assert!(page.0.contains("&lt;script&gt;") && !page.0.contains("<script>"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_polish_prompt_carries_lines_targets_and_the_reply_shape() {
        let lines = vec![store::Line::new(0, "smp: retry a busy upload", "commit")];
        let dev = tracker::Target {
            workspace_id: "w1".into(), workspace_name: "a".into(), project_id: "p2".into(), project_name: "Fw".into(),
            client_name: "C".into(), task_id: Some("t3".into()), task_name: "Dev".into(),
        };
        let bare = tracker::Target { task_id: None, task_name: String::new(), ..dev.clone() };
        let recent = vec![json!({ "workspace_id": "w1", "project_id": "p2", "task_id": null, "notes": "ABC-1: earlier" })];
        let p = polish_prompt("ABC-123 Bootload", "2026-10-22", 2.5, &lines, &[dev, bare], &recent);
        assert!(p.contains("smp: retry a busy upload") && p.contains("w1 / p2 / t3: C / Fw / Dev") && p.contains("\"note\""), "{p}");
        assert!(p.contains("w1 / p2 / -: C / Fw / no task") && p.contains("- w1 / p2 / -: ABC-1: earlier"), "{p}");
        assert!(p.contains("\"workspace_id\"") && p.contains("\"task_id\": null"), "{p}");
    }

    #[test]
    fn the_polish_reads_the_days_notes_of_every_kind() {
        let mut st = State::default();
        let w = st.create_item("Loader", None, D0);
        st.add_line(&w, "2026-10-22", "smp: retry a busy upload", "commit", D0 + H);
        let mut d = store::Line::new(D0 + 2 * H, "keep the loader in RRAM", "agent");
        d.kind = "decision".into();
        st.add_note(&w, "2026-10-22", d);
        st.add_note(&w, "2026-10-22", store::Line::memory(D0 + 3 * H, "/h/.claude/projects/-w/memory/loader.md", "# Loader\n\nbranch user/abc-1,\nPR open"));
        st.add_line(&w, "2026-10-23", "the next day", "agent", D0 + 25 * H);
        let p = polish_prompt("Loader", "2026-10-22", 3.0, &st.day_notes(&w, "2026-10-22", &UtcDays), &[], &[]);
        assert!(p.contains("- [commit] smp: retry a busy upload\n- [decision] keep the loader in RRAM\n- [memory file loader.md, as it stood] # Loader branch user/abc-1, PR open\n"), "{p}");
        assert!(!p.contains("the next day"));
    }

    #[test]
    fn the_hooks_and_claude_agents_join_on_whichever_saw_the_session_last() {
        let mut s = crate::store::testing::session("s");
        s.last_ms = D0 + 10;
        s.busy = true;
        let mut cache = Cache::default();
        cache.agents.insert("s".into(), json!({"sessionId": "s", "status": "waiting", "waitingFor": "permission prompt"}));
        cache.agents_ms = D0;
        assert_eq!(session_state(&cache, &s), ("busy", None), "a hook after the read wins");
        cache.agents_ms = D0 + 20;
        assert_eq!(session_state(&cache, &s), ("waiting", Some("permission prompt".into())));
        s.busy = false;
        s.waiting = Some("your reply".into());
        assert_eq!(session_state(&Cache::default(), &s), ("waiting", Some("your reply".into())));
        s.waiting = None;
        assert_eq!(session_state(&Cache::default(), &s), ("idle", None));
        s.ended = true;
        assert_eq!(session_state(&Cache::default(), &s), ("ended", None));
    }

    #[test]
    fn the_view_lists_every_live_session_with_its_state_and_client_but_not_the_fleets() {
        let mut st = State { ignore: vec!["/g/embarch".into()], ..Default::default() };
        let w = st.create_item("x", None, D0);
        let mut chat = crate::store::testing::session("chat");
        chat.item_id = Some(w.clone());
        chat.client = Some("embarch-chat".into());
        chat.busy = true;
        chat.last_ms = D0 + H;
        let mut fleet = crate::store::testing::session("fleet");
        fleet.cwd = "/g/embarch/embarch-ui".into();
        fleet.ignored = true;
        fleet.last_ms = D0 + H;
        let mut mine = crate::store::testing::session("untracked");
        mine.ignored = true;
        mine.last_ms = D0 + H;
        let mut old = crate::store::testing::session("old");
        old.last_ms = D0 - 2 * H;
        let mut listener = crate::store::testing::session("listener");
        listener.cwd = "/elsewhere".into();
        listener.ignored = true;
        listener.hidden = true;
        listener.last_ms = D0 + H;
        for s in [chat, fleet, mine, old, listener] {
            st.sessions.insert(s.id.clone(), s);
        }
        let v = view_json(&st, &Cache::default(), D0 + H + 1, 7, None, &UtcDays);
        let ids: Vec<&str> = v["sessions"].as_array().unwrap().iter().map(|s| s["session_id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert!(ids.contains(&"chat") && ids.contains(&"untracked"));
        let chat = v["sessions"].as_array().unwrap().iter().find(|s| s["session_id"] == "chat").unwrap();
        assert_eq!((chat["state"].as_str(), chat["client"].as_str(), chat["item_id"].as_str()), (Some("busy"), Some("embarch-chat"), Some(w.as_str())));
        assert_eq!(chat["last_ms"], D0 + H);
        let row = &v["cards"][0]["live_sessions"][0];
        assert_eq!((row["state"].as_str(), row["client"].as_str(), row["cwd"].as_str()), (Some("busy"), Some("embarch-chat"), Some("/w/repo")));
        assert_eq!(v["settings"]["chat_panel"], false);
        assert_eq!(v["settings"]["promptu"], true, "the view carries the promptu setting");
    }

    fn scratch_app() -> (Shared, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("desk-app-{}", crate::paths::random_hex(4).unwrap()));
        let app = Arc::new(App {
            db: Db::open(dir.clone()).unwrap(),
            refs: refs::Store::open(&dir),
            token: "t".into(),
            cache: Mutex::new(Cache::default()),
            wsl_distro: None,
            window_days: 7,
            model: String::new(),
            login: None,
        });
        (app, dir)
    }

    /// A Linear that has one issue, ABC-1, and says "Entity not found" for any
    /// other id, the way a workspace says "not mine"; its URL.
    async fn fake_linear() -> String {
        async fn gql(Json(b): Json<Value>) -> Json<Value> {
            if b["variables"]["id"] == "ABC-1" {
                Json(json!({"data": {"issue": {"id": "i1", "identifier": "ABC-1", "title": "Bring-up", "url": "https://linear.app/x/issue/ABC-1",
                    "state": {"id": "s", "name": "Todo", "type": "unstarted"}, "team": {"id": "t", "key": "ABC"}}}}))
            } else {
                Json(json!({"errors": [{"message": "Entity not found: Issue"}]}))
            }
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/graphql", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, Router::new().route("/graphql", post(gql))).await.ok() });
        url
    }

    #[tokio::test]
    async fn the_desk_adopts_a_key_only_after_a_workspace_has_it() {
        let (app, dir) = scratch_app();
        let accts = [crate::connectors::Account::new("work", "k")];
        let hdr = HeaderMap::new();
        let live = fake_linear().await;
        crate::linear::TEST_URL.with(|u| *u.borrow_mut() = Some(live));
        let id = adopt_key(&app, &hdr, &accts, "ABC-1", D0).await.ok().expect("a real key is adopted");
        assert_eq!(app.db.read(|st| st.items[&id].title.clone()), "Bring-up");
        // A key-shaped string that is not an issue: refused, naming it and the workspace; no card.
        let Err(ApiError(code, m)) = adopt_key(&app, &hdr, &accts, "V1-2", D0).await else { panic!("a lookalike was adopted") };
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert!(m.contains("V1-2") && m.contains("workspaces asked: work"), "{m}");
        assert_eq!(app.db.read(|st| st.items.len()), 1);
        // Linear unreachable: refused as a gateway failure that does not blame the key; no card.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = format!("http://{}/graphql", l.local_addr().unwrap());
        drop(l);
        crate::linear::TEST_URL.with(|u| *u.borrow_mut() = Some(dead));
        let Err(ApiError(code, m)) = adopt_key(&app, &hdr, &accts, "ABC-2", D0).await else { panic!("adopted unchecked") };
        assert_eq!(code, StatusCode::BAD_GATEWAY);
        assert!(!m.contains("no connected Linear workspace has"), "{m}");
        assert_eq!(app.db.read(|st| st.items.len()), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn archive_looks_the_key_up_then_archives_it_and_a_key_no_workspace_has_is_refused() {
        async fn gql(Json(b): Json<Value>) -> Json<Value> {
            let q = b["query"].as_str().unwrap_or_default();
            if q.contains("issueArchive") {
                return Json(json!({"data": {"issueArchive": {"success": b["variables"]["id"] == "i1"}}}));
            }
            if b["variables"]["id"] == "ABC-1" {
                Json(json!({"data": {"issue": {"id": "i1"}}}))
            } else {
                Json(json!({"errors": [{"message": "Entity not found: Issue"}]}))
            }
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/graphql", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, Router::new().route("/graphql", post(gql))).await.ok() });
        crate::linear::TEST_URL.with(|u| *u.borrow_mut() = Some(url));
        let accts = [crate::connectors::Account::new("work", "k")];
        crate::linear::archive(&accts, "ABC-1").await.expect("ABC-1 is archived");
        let e = crate::linear::archive(&accts, "ABC-2").await.expect_err("no workspace has ABC-2");
        assert!(e.to_string().contains("ABC-2"), "{e}");
    }

    fn line_body(v: Value) -> LineBody {
        serde_json::from_value(v).unwrap()
    }

    #[tokio::test]
    async fn a_session_line_goes_to_its_own_item_or_is_held_and_the_old_body_still_parses() {
        let (app, dir) = scratch_app();
        let w = app.db.write(|st| {
            let w = st.create_item("own", None, D0);
            let mut s = crate::store::testing::session("s");
            s.item_id = Some(w.clone());
            st.sessions.insert("s".into(), s);
            st.sessions.insert("bare".into(), crate::store::testing::session("bare"));
            w
        });
        // The body from before `item` existed.
        let Ok(Json(v)) = session_line(Ax(app.clone()), Path("s".into()), Json(line_body(json!({"text": "own note"})))).await else { panic!("own") };
        assert_eq!(v["tile"].as_str().unwrap().split('@').next(), Some(w.as_str()), "{v}");
        let Ok(Json(v)) = session_line(Ax(app.clone()), Path("bare".into()), Json(line_body(json!({"text": "held", "item": "  "})))).await else { panic!("held") };
        assert_eq!(v["held"], true, "a blank item is no item");
        assert_eq!(app.db.read(|st| st.sessions["bare"].held_lines.len()), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_line_body_with_a_field_the_desk_does_not_know_is_a_400_naming_it_and_writes_nothing() {
        let (app, dir) = scratch_app();
        app.db.write(|st| {
            let w = st.create_item("own", None, D0);
            let mut s = crate::store::testing::session("s");
            s.item_id = Some(w);
            st.sessions.insert("s".into(), s);
            st.sessions.insert("s2".into(), crate::store::testing::session("s2"));
        });
        let Err(ApiError(code, msg)) = session_line(Ax(app.clone()), Path("s".into()), Json(line_body(json!({"text": "x", "target": "w1", "later": 1})))).await else { panic!("took a note") };
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(msg.contains("later, target"), "{msg}");
        let tile = app.db.read(|st| st.tiles.values().map(|t| t.lines.len()).sum::<usize>());
        assert_eq!(tile, 0);
        let Err(ApiError(code, _)) = tile_line(Ax(app.clone()), Path("w1@2026-01-01".into()), Json(line_body(json!({"text": "x", "bogus": true})))).await else { panic!("tile took it") };
        assert_eq!(code, StatusCode::BAD_REQUEST);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_session_takes_back_its_own_line_while_the_tile_is_unsent_and_no_one_elses() {
        let (app, dir) = scratch_app();
        app.db.write(|st| {
            let w = st.create_item("own", None, D0);
            let mut s = crate::store::testing::session("s");
            s.item_id = Some(w);
            st.sessions.insert("s".into(), s);
            st.sessions.insert("s2".into(), crate::store::testing::session("s2"));
        });
        let Ok(Json(v)) = session_line(Ax(app.clone()), Path("s".into()), Json(line_body(json!({"text": "mine"})))).await else { panic!("own") };
        let nid = v["note_id"].as_str().unwrap().to_string();
        let tile = v["tile"].as_str().unwrap().to_string();
        let un = |sid: &str, n: &str| session_unline(Ax(app.clone()), Path((sid.to_string(), n.to_string())));
        let Err(ApiError(c, _)) = un("other", &nid).await else { panic!("another session's") };
        assert_eq!(c, StatusCode::NOT_FOUND, "a session the desk never saw");
        let Err(ApiError(c, _)) = un("s2", &nid).await else { panic!("took another session's line") };
        assert_eq!(c, StatusCode::FORBIDDEN);
        let Err(ApiError(c, _)) = un("s", "n-none").await else { panic!("no such") };
        assert_eq!(c, StatusCode::NOT_FOUND);
        app.db.write(|st| { st.tiles.get_mut(&tile).unwrap().status = store::TileStatus::Approved; });
        let Err(ApiError(c, m)) = un("s", &nid).await else { panic!("sent tile") };
        assert_eq!(c, StatusCode::BAD_REQUEST);
        assert!(m.contains("Clockify"), "{m}");
        app.db.write(|st| { st.tiles.get_mut(&tile).unwrap().status = store::TileStatus::Open; });
        let Ok(Json(v)) = un("s", &nid).await else { panic!("own line stayed") };
        assert_eq!(v["removed"], nid.as_str());
        assert_eq!(app.db.read(|st| st.tiles[&tile].lines.len()), 0);
        let Err(ApiError(c, _)) = un("s", &nid).await else { panic!("twice") };
        assert_eq!(c, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_session_line_with_an_item_files_on_that_items_tile_and_an_unknown_one_writes_nothing() {
        let (app, dir) = scratch_app();
        let (own, other) = app.db.write(|st| {
            let own = st.create_item("own", Some(store::IssueRef { key: "ABC-1".into(), ..Default::default() }), D0);
            let other = st.create_item("other", Some(store::IssueRef { key: "XYZ-9".into(), ..Default::default() }), D0);
            let mut s = crate::store::testing::session("s");
            s.item_id = Some(own.clone());
            st.sessions.insert("s".into(), s);
            st.sessions.insert("bare".into(), crate::store::testing::session("bare"));
            (own, other)
        });
        let today = LocalDays.date(now_ms());
        let Ok(Json(v)) = session_line(Ax(app.clone()), Path("s".into()), Json(line_body(json!({"text": "found it", "kind": "finding", "item": "xyz-9"})))).await else { panic!("by key") };
        assert_eq!(v["tile"], format!("{other}@{today}"), "{v}");
        let Ok(Json(_)) = session_line(Ax(app.clone()), Path("s".into()), Json(line_body(json!({"text": "by id", "item": other})))).await else { panic!("by id") };
        app.db.read(|st| {
            let lines = &st.tiles[&format!("{other}@{today}")].lines;
            assert_eq!(lines.len(), 2);
            assert_eq!((lines[0].text.as_str(), lines[0].kind.as_str(), lines[0].session_id.as_deref()), ("found it", "finding", Some("s")));
            assert!(!st.tiles.contains_key(&format!("{own}@{today}")), "nothing on the session's own item");
            assert!(open_tile_keys(st).contains(&(other.clone(), today.clone())), "the tile waits in the hand at 0 h");
        });
        // Unknown: an error naming it, nothing written, nothing held.
        for sid in ["s", "bare"] {
            let Err(ApiError(code, msg)) = session_line(Ax(app.clone()), Path(sid.into()), Json(line_body(json!({"text": "lost", "item": "NOPE-1"})))).await else { panic!("unknown item took a note") };
            assert_eq!(code, StatusCode::NOT_FOUND);
            assert!(msg.contains("NOPE-1"), "{msg}");
        }
        app.db.read(|st| {
            assert_eq!(st.tiles.len(), 1);
            assert!(st.sessions["bare"].held_lines.is_empty());
        });
        std::fs::remove_dir_all(dir).ok();
    }

    /// The shapes decision 75 adds, checked before anything reaches Linear.
    #[tokio::test]
    async fn an_edit_needs_a_key_and_a_change_and_only_a_comment_takes_a_thread() {
        let (app, dir) = scratch_app();
        let draft = |b: Value| create_draft(Ax(app.clone()), HeaderMap::new(), Json(serde_json::from_value(b).unwrap()));
        let refused = |r: ApiResult| match r { Err(ApiError(c, m)) => (c, m), Ok(_) => panic!("accepted") };
        let (c, m) = refused(draft(json!({"kind": "linear_edit", "body": "x"})).await);
        assert_eq!(c, StatusCode::BAD_REQUEST);
        assert!(m.contains("needs issue_key"), "{m}");
        let (_, m) = refused(draft(json!({"kind": "linear_edit", "issue_key": "ABC-1", "body": "  "})).await);
        assert!(m.contains("a new title, a new description or both"), "{m}");
        let (_, m) = refused(draft(json!({"kind": "linear_issue", "team_key": "ABC", "title": "t", "body": "b", "replies": ["r"]})).await);
        assert!(m.contains("only a comment draft"), "{m}");
        let (_, m) = refused(draft(json!({"kind": "linear_comment", "issue_key": "ABC-1", "body": "b", "replies": ["r", " "]})).await);
        assert!(m.contains("an empty reply"), "{m}");
        let Ok(Json(v)) = draft(json!({"kind": "linear_comment", "issue_key": "abc-1", "body": "head",
                                        "reply_to": "c9", "replies": [" one ", "two"]})).await else { panic!("comment") };
        let id = v["draft_id"].as_str().unwrap().to_string();
        let d = app.db.read(|st| st.drafts[&id].clone());
        assert_eq!((d.issue_key.as_deref(), d.reply_to.as_deref(), d.status.as_str()), (Some("ABC-1"), Some("c9"), "open"));
        assert_eq!(d.replies, vec!["one", "two"]);
        let patch = |b: Value| patch_draft(Ax(app.clone()), Path(id.clone()), Json(serde_json::from_value(b).unwrap()));
        assert!(patch(json!({"replies": ["two", "  "]})).await.is_ok());
        assert_eq!(app.db.read(|st| st.drafts[&id].replies.clone()), vec!["two"], "a reply emptied on the tab leaves the thread");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_mailbox_takes_a_focus_and_a_start_only_from_start_work() {
        let (app, dir) = scratch_app();
        let w = app.db.write(|st| st.create_item("x", None, D0));
        let post = |b: Value| post_mailbox(Ax(app.clone()), Json(serde_json::from_value(b).unwrap()));
        // A page that reaches the desk must not get a prompt run in auto mode.
        let start = post(json!({"kind": "start", "item_id": w, "folder": "/w/fw-abc-1", "prompt": "run this"})).await;
        assert!(start.is_err());
        assert!(app.db.read(|st| st.mailbox.is_empty()));
        let Ok(Json(v)) = post(json!({"kind": "focus", "session_id": "s", "folder": "/w/fw-abc-1", "prompt": "ignored"})).await else { panic!("a focus is taken") };
        let m = app.db.read(|st| st.mailbox[0].clone());
        assert_eq!((v["id"].as_str(), m.kind.as_str(), m.session_id.as_deref(), m.prompt), (Some(m.id.as_str()), "focus", Some("s"), None));
        assert!(post(json!({"kind": "focus", "folder": "/w/fw-abc-1"})).await.is_err(), "a focus needs its session");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_open_names_a_folder_and_carries_no_item_or_prompt() {
        let (app, dir) = scratch_app();
        let w = app.db.write(|st| st.create_item("x", None, D0));
        let post = |b: Value| post_mailbox(Ax(app.clone()), Json(serde_json::from_value(b).unwrap()));
        let Ok(Json(v)) = post(json!({"kind": "open", "folder": "/w/suite", "item_id": w, "session_id": "s", "prompt": "run this"})).await else { panic!("an open is taken") };
        let m = app.db.read(|st| st.mailbox[0].clone());
        assert_eq!((m.kind.as_str(), m.folder.as_str()), ("open", "/w/suite"));
        assert_eq!((m.item_id, m.session_id, m.prompt), (None, None, None), "a caller supplies only the folder");
        assert!(v["folder_uri"].as_str().unwrap().contains("suite"), "{v}");
        assert!(post(json!({"kind": "open", "folder": "relative"})).await.is_err());
        // A second press before the window takes the first is one chat.
        let Ok(Json(again)) = post(json!({"kind": "open", "folder": "/w/suite"})).await else { panic!() };
        assert_eq!(app.db.read(|st| st.mailbox.iter().map(|m| m.id.clone()).collect::<Vec<_>>()), vec![again["id"].as_str().unwrap().to_string()]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn reading_the_view_never_rewrites_the_state_and_the_sync_loop_ticks_a_timer() {
        let (app, dir) = scratch_app();
        let w = app.db.write(|st| st.create_item("x", None, D0));
        let saved = || {
            app.db.flush().unwrap();
            std::fs::remove_file(dir.join("state.json")).is_ok()
        };
        assert!(saved());
        assert!(view(Ax(app.clone()), Query(ViewQuery::default())).await.is_ok());
        assert!(!saved(), "a poll with nothing running changes nothing");
        let now = now_ms();
        app.db.write(|st| st.start_timer(&w, now, &LocalDays));
        assert!(saved());
        assert!(view(Ax(app.clone()), Query(ViewQuery::default())).await.is_ok());
        assert!(!saved(), "a running timer is not ticked by a poll either");
        housekeep(&app, now + 60_000);
        assert!(saved(), "the sync loop ticks it");
        let sid = app.db.read(|st| st.timer.as_ref().unwrap().session_id.clone());
        assert_eq!(app.db.read(|st| st.sessions[&sid].last_ms), now + 60_000);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_housekeeping_pass_that_removes_nothing_leaves_the_state_file_alone() {
        let (app, dir) = scratch_app();
        let w = app.db.write(|st| st.create_item("x", None, D0));
        app.db.flush().unwrap();
        std::fs::remove_file(dir.join("state.json")).unwrap();
        let now = now_ms();
        housekeep(&app, now);
        app.db.flush().unwrap();
        assert!(!dir.join("state.json").exists(), "a prune with nothing to do rewrote state.json");
        app.db.write(|st| {
            let t = st.tile_mut(&w, "2026-10-22");
            t.status = TileStatus::Approved;
            t.acted_ms = Some(now - 8 * 24 * H);
        });
        app.db.flush().unwrap();
        std::fs::remove_file(dir.join("state.json")).unwrap();
        housekeep(&app, now);
        app.db.flush().unwrap();
        assert!(dir.join("state.json").exists(), "archiving a tile is a change");
        assert!(dir.join("history/2026-10.jsonl").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn sigterm_stops_the_desk_and_saves_the_state() {
        let (app, dir) = scratch_app();
        app.db.write(|st| st.create_item("x", None, D0));
        let stop = save_on_stop(app.clone()).unwrap();
        // systemd stops and restarts the service with SIGTERM.
        let kill = std::process::Command::new("kill").args(["-TERM", &std::process::id().to_string()]).status().unwrap();
        assert!(kill.success());
        tokio::time::timeout(std::time::Duration::from_secs(5), stop).await.expect("SIGTERM stops the desk");
        assert!(dir.join("state.json").exists(), "the state is saved on the way out");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn claude_agents_is_dated_by_when_it_was_asked_not_when_it_answered() {
        let dir = std::env::temp_dir().join(format!("desk-agents-{}", crate::paths::random_hex(4).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("claude");
        std::fs::write(&cli, "#!/bin/sh\nsleep 0.4\necho '[{\"sessionId\": \"s\", \"status\": \"waiting\"}]'\n").unwrap();
        std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let before = now_ms();
        let (asked_ms, agents) = live_agents(cli.to_str().unwrap()).await.unwrap();
        assert!(now_ms() - before >= 400);
        // A hook that lands while the CLI runs is newer than its answer.
        assert!(asked_ms - before < 200, "{}", asked_ms - before);
        assert_eq!(agents["s"]["status"], "waiting");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_polish_keeps_the_days_newest_notes_when_there_are_too_many() {
        let lines: Vec<store::Line> = (0..70).map(|i| store::Line::new(i, &format!("note {i}"), "agent")).collect();
        let p = polish_prompt("Loader", "2026-10-22", 3.0, &lines, &[], &[]);
        assert!(p.contains("] note 69\n") && p.contains("] note 10\n"), "{p}");
        assert!(!p.contains("] note 9\n") && p.contains("10 earlier notes left out"), "{p}");
    }

    #[test]
    fn a_card_keeps_its_ended_chats_so_open_chat_can_resume_one() {
        let mut st = State::default();
        let now = D0 + 10 * 24 * H;
        let w = st.create_item("x", None, now - H);
        let mut add = |id: &str, client: Option<&str>, ended: bool, last_ms: i64| {
            let mut s = crate::store::testing::session(id);
            s.item_id = Some(w.clone());
            s.client = client.map(str::to_string);
            s.ended = ended;
            s.last_ms = last_ms;
            st.sessions.insert(id.into(), s);
        };
        add("live", None, false, now - 60_000);
        for i in 0..7 {
            add(&format!("chat{i}"), Some("embarch-chat"), true, now - (i + 1) * H);
        }
        add("past-window", Some("embarch-chat"), true, now - 8 * 24 * H);
        add("terminal", None, true, now - 30_000);
        let v = view_json(&st, &Cache::default(), now, 7, None, &UtcDays);
        let rows = v["cards"][0]["live_sessions"].as_array().unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r["session_id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["live", "chat0", "chat1", "chat2", "chat3", "chat4"], "the 5 newest ended chats in the window");
        assert_eq!((rows[1]["state"].as_str(), rows[1]["client"].as_str()), (Some("ended"), Some("embarch-chat")));
        assert_eq!(v["cards"][0]["sessions"]["live"], 1, "an ended chat is kept, not live");
    }

    #[test]
    fn a_resumed_session_whose_start_was_lost_stays_live_on_its_card() {
        let mut st = State::default();
        let git = crate::store::testing::FakeGit::default();
        let w = st.create_item("x", None, D0);
        let hook = |st: &mut State, name: &str, at: i64| {
            let ev: events::HookEvent = serde_json::from_value(json!({"hook_event_name": name, "session_id": "s", "cwd": "/w/r"})).unwrap();
            events::apply(st, &ev, at, &UtcDays, &git, 7);
        };
        hook(&mut st, "SessionStart", D0);
        st.assign_session("s", &w, D0, &UtcDays, &git);
        hook(&mut st, "SessionEnd", D0 + H);
        // Resumed while the desk restarted: no SessionStart.
        hook(&mut st, "UserPromptSubmit", D0 + 2 * H);
        hook(&mut st, "PostToolUse", D0 + 2 * H + 60_000);
        let v = view_json(&st, &Cache::default(), D0 + 2 * H + 61_000, 7, None, &UtcDays);
        assert_eq!(v["cards"][0]["sessions"]["live"], 1, "{v}");
        assert_eq!(v["cards"][0]["live_sessions"][0]["state"], "busy");
        // A hook newer than the last claude agents read says busy, not ended.
        let mut cache = Cache { agents_ms: D0 + 2 * H + 30_000, ..Default::default() };
        cache.agents.insert("s".into(), json!({"sessionId": "s", "status": "busy"}));
        let v = view_json(&st, &cache, D0 + 2 * H + 61_000, 7, None, &UtcDays);
        assert_eq!(v["cards"][0]["live_sessions"][0]["state"], "busy");
    }

    /// A card with one session `s` of `client`, busy from a prompt at `D0 + H` and never ended.
    fn killed_mid_turn(client: Option<&str>) -> State {
        let mut st = State::default();
        let git = crate::store::testing::FakeGit::default();
        let w = st.create_item("x", None, D0);
        for (name, at) in [("SessionStart", D0), ("UserPromptSubmit", D0 + H)] {
            let ev: events::HookEvent = serde_json::from_value(json!({"hook_event_name": name, "session_id": "s", "cwd": "/w/r"})).unwrap();
            events::apply(&mut st, &ev, at, &UtcDays, &git, 7);
        }
        st.assign_session("s", &w, D0, &UtcDays, &git);
        st.sessions.get_mut("s").unwrap().client = client.map(str::to_string);
        st
    }

    #[test]
    fn a_session_killed_mid_turn_ends_once_claude_agents_answers_past_its_last_hook_without_it() {
        let st = killed_mid_turn(Some("embarch-chat"));
        let now = D0 + H + 5 * 60_000;
        // claude agents answered five minutes after the last hook, and does not list it: its window closed mid-turn.
        let cache = Cache { agents_ms: D0 + H + 5 * 60_000, ..Default::default() };
        let s = &st.sessions["s"];
        assert!(s.busy && !s.ended, "the hooks alone still say busy");
        assert_eq!(session_state(&cache, s), ("ended", None));
        assert!(!session_live(&cache, s, now));
        let v = view_json(&st, &cache, now, 7, None, &UtcDays);
        assert_eq!(v["cards"][0]["sessions"]["live"], 0, "{v}");
        let rows = v["cards"][0]["live_sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "a panel chat stays on its card as ended, so Open chat can resume it: {v}");
        assert_eq!((rows[0]["state"].as_str(), rows[0]["status"].as_str()), (Some("ended"), Some("ended")));
        assert_eq!(v["sessions"][0]["state"], "ended", "the panel's list reads it ended too");
        let day_live = |c: &Cache| day_json(&st, c, "2026-10-22", now)["groups"][0]["items"][0]["live"].clone();
        assert_eq!((day_live(&Cache::default()), day_live(&cache)), (json!(1), json!(0)), "the day's row counts it live only on the hooks' word");
        // A terminal session killed the same way leaves its card's live sessions.
        let st = killed_mid_turn(None);
        let v = view_json(&st, &cache, now, 7, None, &UtcDays);
        assert_eq!(v["cards"][0]["live_sessions"].as_array().unwrap().len(), 0, "{v}");
    }

    #[test]
    fn a_session_claude_agents_has_not_answered_past_keeps_its_hooks_half_hour() {
        let st = killed_mid_turn(Some("embarch-chat"));
        let s = &st.sessions["s"];
        let now = D0 + H + 5 * 60_000;
        // No answer at all, one from before the hook, and one too soon after it: the hooks stand.
        for agents_ms in [0, D0 + H - 30_000, D0 + H + AGENTS_MISS_MS - 1] {
            let cache = Cache { agents_ms, ..Default::default() };
            assert_eq!(session_state(&cache, s), ("busy", None), "agents read at {agents_ms}");
            assert!(session_live(&cache, s, now), "agents read at {agents_ms}");
            assert_eq!(view_json(&st, &cache, now, 7, None, &UtcDays)["cards"][0]["sessions"]["live"], 1);
        }
        // And the half hour still ends it.
        assert!(!session_live(&Cache::default(), s, D0 + H + HOOKS_LIVE_MS));
        // Listed by claude agents, it is live whatever the hooks say.
        let mut cache = Cache { agents_ms: D0 + 3 * H, ..Default::default() };
        cache.agents.insert("s".into(), json!({"sessionId": "s", "status": "idle"}));
        assert_eq!(session_state(&cache, s), ("idle", None));
        assert!(session_live(&cache, s, D0 + 3 * H));
    }

    #[test]
    fn a_window_on_another_desk_reads_that_desks_cards() {
        let mut st = State::default();
        let a = st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0);
        let b = st.put_desk(store::Desk { name: "Beta".into(), ..Default::default() }, D0);
        for (title, desk) in [("on alpha", &a), ("on beta", &b)] {
            let w = st.create_item(title, None, D0);
            st.items.get_mut(&w).unwrap().desk_id = Some(desk.clone());
            st.add_line(&w, "2026-10-22", "did a thing", "agent", D0 + H);
        }
        st.ui_desk = Some(a.clone());
        let titles = |v: &Value| v["cards"].as_array().unwrap().iter().map(|c| c["title"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(titles(&view_json(&st, &Cache::default(), D0 + 2 * H, 7, None, &UtcDays)), ["on alpha"]);
        let v = view_json(&st, &Cache::default(), D0 + 2 * H, 7, Some(b.as_str()), &UtcDays);
        assert_eq!(titles(&v), ["on beta"]);
        assert_eq!(v["open_desk"]["name"], "Alpha", "the open desk stays what it is");
    }

    #[tokio::test]
    async fn the_view_names_its_desk_or_answers_404() {
        let (app, dir) = scratch_app();
        let b = app.db.write(|st| st.put_desk(store::Desk { name: "Beta".into(), ..Default::default() }, D0));
        let q = |desk: &str| Query(ViewQuery { desk: Some(desk.into()) });
        assert!(view(Ax(app.clone()), q(&b)).await.is_ok());
        let Err(e) = view(Ax(app.clone()), q("k404")).await else { panic!("an unknown desk is not the open one") };
        assert_eq!(e.0, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(dir).ok();
    }

    fn refs_index() -> (refs::Scope, refs::Fetched) {
        let scope = refs::Scope {
            linear: Some(store::LinearBinding { account: "work".into(), team_id: "t1".into(), team_key: "ABC".into(), ..Default::default() }),
            repos: vec!["owner/repo".into()],
        };
        let got = refs::Fetched {
            issues: Some(vec![refs::RefIssue {
                key: "ABC-12".into(),
                title: "Add the widget".into(),
                state: "Done".into(),
                state_type: String::new(),
                url: "https://linear.app/ws/issue/ABC-12".into(),
            }]),
            prs: vec![(
                "owner/repo".into(),
                Some(vec![refs::RefPr {
                    repo: "owner/repo".into(),
                    number: 7,
                    title: "Widget".into(),
                    state: "merged".into(),
                    draft: false,
                    url: "https://github.com/owner/repo/pull/7".into(),
                    branch: "feature/abc-12-widget".into(),
                    keys: vec![],
                }]),
            )],
            projects: Some(vec![refs::RefProject {
                id: "u1".into(),
                name: "Alpha".into(),
                state: "started".into(),
                url: "https://linear.app/ws/project/alpha-1".into(),
                team_keys: vec!["ABC".into()],
            }]),
            documents: Some(vec![refs::RefDocument {
                id: "d1".into(),
                title: "Spec".into(),
                url: "https://linear.app/ws/document/spec-d1".into(),
                project_id: "u1".into(),
                project_name: "Alpha".into(),
                updated_ms: 7,
            }]),
        };
        (scope, got)
    }

    async fn get_refs(app: &Shared, desk: Option<&str>) -> Result<Value, StatusCode> {
        match refs_route(Ax(app.clone()), Query(ViewQuery { desk: desk.map(str::to_string) })).await {
            Ok(Json(v)) => Ok(v),
            Err(e) => Err(e.0),
        }
    }

    async fn get_view(app: &Shared, desk: Option<&str>) -> Value {
        let Ok(Json(v)) = view(Ax(app.clone()), Query(ViewQuery { desk: desk.map(str::to_string) })).await else { panic!("view") };
        v
    }

    #[tokio::test]
    async fn refs_serves_the_open_or_named_desks_index_in_the_contracts_shape() {
        let (app, dir) = scratch_app();
        let a = app.db.write(|st| st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0));
        let b = app.db.write(|st| st.put_desk(store::Desk { name: "Beta".into(), ..Default::default() }, D0));
        assert_eq!(get_refs(&app, None).await.unwrap(), json!({"desk_id": null, "synced_ms": null, "issues": [], "prs": [], "projects": [], "documents": []}), "no desk open");
        app.db.write(|st| st.ui_desk = Some(a.clone()));
        assert_eq!(get_refs(&app, None).await.unwrap(), json!({"desk_id": a, "synced_ms": null, "issues": [], "prs": [], "projects": [], "documents": []}), "empty before the first sync");
        assert_eq!(get_refs(&app, Some("k404")).await, Err(StatusCode::NOT_FOUND));
        let (scope, got) = refs_index();
        assert!(app.refs.apply(&b, &scope, got, D0 + H));
        let want = json!({
            "desk_id": b, "synced_ms": D0 + H,
            "issues": [{"key": "ABC-12", "title": "Add the widget", "state": "Done", "url": "https://linear.app/ws/issue/ABC-12"}],
            "projects": [{"id": "u1", "name": "Alpha", "state": "started", "url": "https://linear.app/ws/project/alpha-1", "team_keys": ["ABC"]}],
            "documents": [{"id": "d1", "title": "Spec", "url": "https://linear.app/ws/document/spec-d1", "project_id": "u1", "project_name": "Alpha", "updated_ms": 7}],
            "prs": [{"repo": "owner/repo", "number": 7, "title": "Widget", "state": "merged", "draft": false,
                     "url": "https://github.com/owner/repo/pull/7", "branch": "feature/abc-12-widget", "keys": ["ABC-12"]}],
        });
        assert_eq!(get_refs(&app, Some(&b)).await.unwrap(), want);
        assert_eq!(get_refs(&app, Some("beta")).await.unwrap(), want, "a desk by its name, as /view takes it");
        assert_eq!(get_refs(&app, None).await.unwrap()["desk_id"], a.as_str(), "the open desk stays the default");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_view_carries_the_viewed_desks_refs_ms() {
        let (app, dir) = scratch_app();
        let a = app.db.write(|st| st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0));
        let b = app.db.write(|st| st.put_desk(store::Desk { name: "Beta".into(), ..Default::default() }, D0));
        assert_eq!(get_view(&app, None).await["refs_ms"], Value::Null, "no desk open");
        app.db.write(|st| st.ui_desk = Some(a.clone()));
        assert_eq!(get_view(&app, None).await["refs_ms"], Value::Null, "before the first sync");
        let (scope, got) = refs_index();
        app.refs.apply(&b, &scope, got, D0 + H);
        assert_eq!(get_view(&app, None).await["refs_ms"], Value::Null, "Alpha has none yet");
        assert_eq!(get_view(&app, Some(&b)).await["refs_ms"], D0 + H);
        app.refs.apply(&a, &refs::Scope::default(), refs::Fetched::default(), D0 + 2 * H);
        assert_eq!(get_view(&app, None).await["refs_ms"], D0 + 2 * H);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_desk_folder_without_embarch_api_in_the_login_is_marked_and_its_session_told_once() {
        let (mut_app, dir) = scratch_app();
        let home = dir.join("home");
        let repo = dir.join("repo");
        std::fs::create_dir_all(home.join(".claude-w")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let login = mcpreg::Login { config_dir: Some(home.join(".claude-w")), home: home.clone() };
        let app = Arc::new(App {
            db: Db::open(dir.clone()).unwrap(),
            refs: refs::Store::open(&dir),
            token: "t".into(),
            cache: Mutex::new(Cache::default()),
            wsl_distro: None,
            window_days: 7,
            model: String::new(),
            login: Some(login),
        });
        drop(mut_app);
        let r = repo.display().to_string();
        app.db.write(|st| st.put_desk(store::Desk { name: "Alpha".into(), firmware_repos: vec![r.clone()], ..Default::default() }, D0));
        let desk_field = || async {
            let Ok(Json(v)) = list_desks(Ax(app.clone()), HeaderMap::new()).await else { panic!("desks") };
            v["desks"][0]["embarch_api"][0].clone()
        };
        let f = desk_field().await;
        assert_eq!((&f["folder"], &f["registered"]), (&json!(r), &json!(false)));
        assert!(f["register_command"].as_str().unwrap().contains("claude mcp add --scope user embarch-api --"), "{f}");
        let start = |sid: &str| HookEvent {
            hook_event_name: "SessionStart".into(),
            session_id: sid.into(),
            cwd: r.clone(),
            tool_name: None,
            tool_input: None,
            tool_response: None,
            last_assistant_message: None,
            notification_type: None,
            message: None,
        };
        let Ok(Json(v)) = hook(Ax(app.clone()), Json(start("s"))).await else { panic!("hook") };
        assert!(v["context"].as_str().unwrap().contains("has no `embarch-api` MCP server"), "{v}");
        std::fs::write(repo.join(".mcp.json"), r#"{"mcpServers":{"embarch-api":{"command":"x"}}}"#).unwrap();
        assert_eq!(desk_field().await["registered"], json!(true));
        let Ok(Json(v)) = hook(Ax(app.clone()), Json(start("t"))).await else { panic!("hook") };
        assert!(!v["context"].as_str().unwrap_or_default().contains("embarch-api"), "{v}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_sessions_call_works_on_its_own_desk_and_one_naming_no_session_on_the_uis() {
        let (app, dir) = scratch_app();
        let desk = |name: &str, repo: &str, team: &str| store::Desk {
            name: name.into(),
            firmware_repos: vec![repo.into()],
            linear: Some(store::LinearBinding { team_key: team.into(), ..Default::default() }),
            ..Default::default()
        };
        let a = app.db.write(|st| st.put_desk(desk("Alpha", "/w/a", "AAA"), D0));
        let b = app.db.write(|st| st.put_desk(desk("Beta", "/w/b", "BBB"), D0));
        app.db.write(|st| {
            st.ui_desk = Some(a.clone());
            st.sessions.insert("s".into(), store::Session::new("s", "/w/b/app", D0));
            st.sessions.insert("t".into(), store::Session::new("t", "/tmp/x", D0));
        });
        let from = |sid: &str, cwd: &str| {
            let mut h = HeaderMap::new();
            h.insert(crate::client::SESSION_HEADER, sid.parse().unwrap());
            h.insert(crate::client::CWD_HEADER, cwd.parse().unwrap());
            h
        };
        let team = |h: &HeaderMap| caller_linear(&app, h, None).map(|l| l.team_key);
        assert_eq!(team(&from("s", "/w/b/app")).as_deref(), Some("BBB"), "its own desk, not the UI's");
        assert_eq!(team(&from("t", "/tmp/x")), None, "a session on no desk searches everything");
        assert_eq!(team(&HeaderMap::new()).as_deref(), Some("AAA"), "the UI's own calls");
        assert_eq!(caller_linear(&app, &HeaderMap::new(), Some("s")).map(|l| l.team_key).as_deref(), Some("BBB"), "a session named in the body");
        let label = |h: &HeaderMap| caller_linear(&app, h, None).map(|l| l.scope_label());
        assert_eq!(label(&from("s", "/w/b/app")).as_deref(), Some("team BBB"), "the label /linear/mine and /linear/open answer: team-bound, no project");
        assert_eq!(label(&from("t", "/tmp/x")), None);
        let Ok(Json(v)) = list_desks(Ax(app.clone()), from("s", "/w/b/app")).await else { panic!("desks") };
        assert_eq!((v["open"].as_str(), v["session"].as_str()), (Some(a.as_str()), Some(b.as_str())));
        let Ok(Json(v)) = list_desks(Ax(app.clone()), from("t", "/tmp/x")).await else { panic!("desks") };
        assert!(v["session"].is_null() && v.get("session").is_some(), "on no desk: null, not absent");
        let Ok(Json(v)) = list_desks(Ax(app.clone()), HeaderMap::new()).await else { panic!("desks") };
        assert!(v.get("session").is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_team_list_reads_only_the_workspace_its_callers_desk_follows() {
        let (app, dir) = scratch_app();
        let desk = |name: &str, repo: &str, account: Option<&str>| store::Desk {
            name: name.into(),
            firmware_repos: vec![repo.into()],
            linear: account.map(|a| store::LinearBinding { account: a.into(), team_key: "AAA".into(), ..Default::default() }),
            ..Default::default()
        };
        let a = app.db.write(|st| st.put_desk(desk("Alpha", "/w/a", Some("work")), D0));
        app.db.write(|st| st.put_desk(desk("Beta", "/w/b", Some("other")), D0));
        app.db.write(|st| st.put_desk(desk("Gamma", "/w/c", None), D0));
        app.db.write(|st| {
            st.ui_desk = Some(a.clone());
            for (sid, cwd) in [("s", "/w/b/app"), ("t", "/tmp/x"), ("u", "/w/c")] {
                st.sessions.insert(sid.into(), store::Session::new(sid, cwd, D0));
            }
        });
        let from = |sid: &str, cwd: &str| {
            let mut h = HeaderMap::new();
            h.insert(crate::client::SESSION_HEADER, sid.parse().unwrap());
            h.insert(crate::client::CWD_HEADER, cwd.parse().unwrap());
            h
        };
        assert_eq!(list_workspace(&app, &from("s", "/w/b/app")).as_deref(), Some("other"), "its own desk's, not the UI's");
        assert_eq!(list_workspace(&app, &from("t", "/tmp/x")), None, "on no desk: any workspace, as search");
        assert_eq!(list_workspace(&app, &from("u", "/w/c")), None, "a desk with no Linear binding: as search");
        assert_eq!(list_workspace(&app, &HeaderMap::new()).as_deref(), Some("work"), "a call naming no session: the UI's desk");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_restarted_desk_serves_its_last_index_at_once() {
        let (app, dir) = scratch_app();
        let a = app.db.write(|st| st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0));
        app.db.write(|st| st.ui_desk = Some(a.clone()));
        app.db.flush().unwrap();
        let (scope, got) = refs_index();
        app.refs.apply(&a, &scope, got, D0 + H);
        let before = get_refs(&app, None).await.unwrap();
        drop(app);
        let again = Arc::new(App {
            db: Db::open(dir.clone()).unwrap(),
            refs: refs::Store::open(&dir),
            token: "t".into(),
            cache: Mutex::new(Cache::default()),
            wsl_distro: None,
            window_days: 7,
            model: String::new(),
            login: None,
        });
        let after = get_refs(&again, None).await.unwrap();
        assert_eq!(after, before);
        assert_eq!(after["prs"][0]["keys"], json!(["ABC-12"]));
        assert_eq!(get_view(&again, None).await["refs_ms"], D0 + H);
        std::fs::remove_dir_all(dir).ok();
    }

    async fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let wait = async {
            while !ok() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(5), wait).await.is_err() {
            panic!("timed out waiting for {what}");
        }
    }

    // What POST /sync does for the index while the task's pass hangs: it makes every desk due and wakes the
    // task, waiting on neither, and one more pass follows the hung one for the desk fetched before the wake.
    // That sync_once itself never refreshes is not tested here: it reads the real connectors (decision 56).
    #[tokio::test]
    async fn a_sync_wake_during_a_hung_reference_pass_reruns_it_after_for_the_desk_fetched_before() {
        let (app, dir) = scratch_app();
        let desk = |name: &str, repo: &str| store::Desk { name: name.into(), github_repos: vec![repo.into()], ..Default::default() };
        let a = app.db.write(|st| st.put_desk(desk("Alpha", "o/a"), D0));
        let b = app.db.write(|st| st.put_desk(desk("Beta", "o/b"), D0));
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let (open, gate) = tokio::sync::watch::channel(false);
        let pass = {
            let calls = calls.clone();
            move |app: Shared| {
                let (calls, gate) = (calls.clone(), gate.clone());
                async move {
                    refresh_refs(&app, |scope: refs::Scope| {
                        let first = {
                            let mut c = calls.lock().unwrap();
                            c.push(scope.repos.join(","));
                            c.len() == 1
                        };
                        let mut gate = gate.clone();
                        async move {
                            if first {
                                // A network that drops packets: the first fetch hangs until let go.
                                gate.wait_for(|o| *o).await.ok();
                            }
                            refs::Fetched { issues: None, projects: None, documents: None, prs: scope.repos.iter().map(|r| (r.clone(), Some(vec![]))).collect() }
                        }
                    })
                    .await
                }
            }
        };
        let task = tokio::spawn(refs_loop_with(app.clone(), std::time::Duration::from_secs(3600), pass));
        until("the first fetch", || calls.lock().unwrap().len() == 1).await;
        let hung = calls.lock().unwrap()[0].clone();
        let (first, second) = if hung == "o/a" { (a.clone(), b.clone()) } else { (b.clone(), a.clone()) };
        assert!(!app.refs.claim(&first, now_ms()), "a desk is claimed before its fetch");
        // What POST /sync does for the index, while a pass hangs.
        app.refs.forget_checked(None);
        app.refs.wake();
        assert_eq!((app.refs.synced_ms(&a), app.refs.synced_ms(&b)), (None, None));
        open.send(true).unwrap();
        until("the pass and the one POST /sync asked for", || calls.lock().unwrap().len() == 3).await;
        until("the second desk's index", || app.refs.synced_ms(&second).is_some()).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let other = if hung == "o/a" { "o/b" } else { "o/a" };
        assert_eq!(*calls.lock().unwrap(), [hung.as_str(), other, hung.as_str()], "the desk fetched before POST /sync is fetched again, the other once, after it");
        assert!(app.refs.synced_ms(&first).is_some());
        task.abort();
        // Five minutes per desk still holds: a pass now fetches nothing.
        let fetched = Mutex::new(0);
        refresh_refs(&app, |_| {
            *fetched.lock().unwrap() += 1;
            async { refs::Fetched::default() }
        })
        .await;
        assert_eq!(*fetched.lock().unwrap(), 0);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_card_carries_when_its_notes_last_changed() {
        let mut st = State::default();
        let w = st.create_item("x", None, D0);
        let v = view_json(&st, &Cache::default(), D0 + H, 7, None, &UtcDays);
        assert_eq!(v["cards"][0]["notes_ms"], Value::Null);
        st.add_line(&w, "2026-10-22", "built it", "agent", D0 + H);
        st.add_note(&w, "", store::Line::memory(D0 + 2 * H, "/m/a.md", "state"));
        st.add_line(&w, "2026-10-21", "older day, added now", "user", D0 + 3 * H);
        let v = view_json(&st, &Cache::default(), D0 + 4 * H, 7, None, &UtcDays);
        assert_eq!(v["cards"][0]["notes_ms"], D0 + 3 * H);
        // A line held before its session had an item lands with its own,
        // older time; the card still moves.
        let mut s = crate::store::testing::session("b");
        s.held_lines.push(store::Line::new(D0 + H + 1, "held", "agent"));
        st.sessions.insert("b".into(), s);
        st.assign_session("b", &w, D0 + 5 * H, &UtcDays, &crate::store::testing::FakeGit::default());
        let v = view_json(&st, &Cache::default(), D0 + 5 * H, 7, None, &UtcDays);
        assert_eq!(v["cards"][0]["notes_ms"], D0 + 5 * H);
    }

    #[test]
    fn a_view_tile_line_names_its_fields_as_notes_does() {
        let mut st = State::default();
        let w = st.create_item("x", None, D0);
        st.add_line(&w, "2026-10-22", "built it", "agent", D0 + H);
        let v = view_json(&st, &Cache::default(), D0 + 2 * H, 7, None, &UtcDays);
        let note = brief::note_json(st.item_notes(&w)[0], true, &UtcDays);
        for line in [&v["cards"][0]["tiles"][0]["lines"][0], &v["day"]["groups"][0]["items"][0]["lines"][0]] {
            assert_eq!((&line["id"], &line["ts_ms"]), (&note["id"], &note["ts_ms"]), "{line}");
            assert!(!note["id"].as_str().unwrap().is_empty());
            assert_eq!(line["ms"], D0 + H, "kept for the clients that read it");
        }
    }

    /// A route's answer as a client reads it: the status and the JSON body,
    /// null when there is none.
    async fn answer(route: impl std::future::Future<Output = impl IntoResponse>) -> (StatusCode, Value) {
        let resp = route.await.into_response();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn text(t: &str) -> Json<DeskNoteBody> {
        Json(DeskNoteBody { text: t.into() })
    }

    #[tokio::test]
    async fn a_desks_notes_are_added_listed_edited_and_deleted_and_an_unknown_id_is_404() {
        let (app, dir) = scratch_app();
        let k = app.db.write(|st| st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0));
        let (code, added) = answer(add_desk_note(Ax(app.clone()), Path(k.clone()), text("  only app Y matters "))).await;
        assert_eq!(code, StatusCode::CREATED);
        let note = added["note"].clone();
        assert_eq!((note["text"].as_str(), note["source"].as_str(), note.get("session_id")), (Some("only app Y matters"), Some("user"), None));
        let nid = note["id"].as_str().unwrap().to_string();
        assert!(nid.starts_with("kn"), "{nid}");
        let listed = answer(list_desk_notes(Ax(app.clone()), Path(k.clone()))).await;
        assert_eq!(listed, (StatusCode::OK, json!({ "notes": [note], "used_chars": 21, "max_chars": 4000, "max_note_chars": 500 })));
        let (code, edited) = answer(edit_desk_note(Ax(app.clone()), Path((k.clone(), nid.clone())), text("only app Y on board Z matters"))).await;
        assert_eq!((code, edited["note"]["text"].as_str()), (StatusCode::OK, Some("only app Y on board Z matters")));
        assert_eq!((&edited["note"]["id"], &edited["note"]["created_ms"]), (&note["id"], &note["created_ms"]));
        let edit = |d: &str, n: &str, t: &str| edit_desk_note(Ax(app.clone()), Path((d.to_string(), n.to_string())), text(t));
        assert_eq!(answer(edit(&k, "kn404", "x")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(answer(edit("k404", &nid, "x")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(answer(edit(&k, &nid, "   ")).await.0, StatusCode::BAD_REQUEST, "empty after trim");
        assert_eq!(answer(add_desk_note(Ax(app.clone()), Path("k404".into()), text("x"))).await.0, StatusCode::NOT_FOUND);
        assert_eq!(answer(list_desk_notes(Ax(app.clone()), Path("k404".into()))).await.0, StatusCode::NOT_FOUND);
        let remove = |d: &str, n: &str| remove_desk_note(Ax(app.clone()), Path((d.to_string(), n.to_string())));
        assert_eq!(answer(remove("k404", &nid)).await.0, StatusCode::NOT_FOUND);
        assert_eq!(answer(remove(&k, &nid)).await, (StatusCode::NO_CONTENT, Value::Null));
        assert_eq!(answer(remove(&k, &nid)).await.0, StatusCode::NOT_FOUND, "once");
        assert!(app.db.read(|st| st.desk_notes.is_empty()));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_note_over_500_characters_or_a_desk_over_4000_is_refused_with_400_and_nothing_is_stored() {
        let (app, dir) = scratch_app();
        let k = app.db.write(|st| st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0));
        let add = |t: String| add_desk_note(Ax(app.clone()), Path(k.clone()), text(&t));
        let unsaved = || {
            app.db.flush().unwrap();
            std::fs::remove_file(dir.join("state.json")).is_err()
        };
        unsaved();
        let (code, e) = answer(add("x".repeat(501))).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(e["error"].as_str().unwrap().contains("at most 500 characters"), "{e}");
        assert!(app.db.read(|st| st.desk_notes.is_empty()) && unsaved(), "a refusal is not a write");
        // Each takes 503 as a session hears it: `- `, the text, a line break.
        for i in 0..7 {
            assert_eq!(answer(add(format!("{i}").repeat(500))).await.0, StatusCode::CREATED);
        }
        unsaved();
        let (code, e) = answer(add("7".repeat(500))).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(e["error"].as_str().unwrap().contains("at most 4000 characters as a session reads them, and this would make 4024"), "{e}");
        let first = app.db.read(|st| st.desk_notes_of(&k)[0].id.clone());
        let edit = |t: String| edit_desk_note(Ax(app.clone()), Path((k.clone(), first.clone())), text(&t));
        assert_eq!(answer(edit("y".repeat(501))).await.0, StatusCode::BAD_REQUEST);
        assert!(unsaved());
        assert_eq!(app.db.read(|st| (st.desk_notes_of(&k).len(), st.desk_notes_used(&k), st.desk_notes_of(&k)[0].text.clone())), (7, 7 * 503, "0".repeat(500)));
        assert_eq!(answer(edit("y".repeat(500))).await.0, StatusCode::OK, "an edit within its own room fits a full desk");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_agents_desk_note_names_its_session_and_an_unknown_session_or_one_with_no_desk_is_refused() {
        let (app, dir) = scratch_app();
        let k = app.db.write(|st| {
            st.sessions.insert("s".into(), store::Session::new("s", "/w/x/app", D0));
            st.sessions.insert("lost".into(), store::Session::new("lost", "/w/elsewhere", D0));
            st.put_desk(store::Desk { name: "Alpha".into(), firmware_repos: vec!["/w/x".into()], ..Default::default() }, D0)
        });
        let post = |sid: &str, t: &str| session_desk_note(Ax(app.clone()), Path(sid.to_string()), text(t));
        let (code, v) = answer(post("s", "never open a fix branch for file F")).await;
        assert_eq!(code, StatusCode::CREATED);
        assert_eq!((v["desk_id"].as_str(), v["note"]["source"].as_str(), v["note"]["session_id"].as_str()), (Some(k.as_str()), Some("agent"), Some("s")));
        let kept: store::DeskNote = serde_json::from_value(v["note"].clone()).unwrap();
        assert_eq!(app.db.read(|st| st.desk_notes_of(&k).to_vec()), [kept]);
        assert_eq!(answer(post("nobody", "x")).await.0, StatusCode::NOT_FOUND);
        let (code, e) = answer(post("lost", "x")).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(e["error"].as_str().unwrap().contains("belongs to no desk"), "{e}");
        assert_eq!(answer(post("s", " ")).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(app.db.read(|st| st.desk_notes_of(&k).len()), 1);

        let Ok(Json(s)) = get_session(Ax(app.clone()), Path("s".into())).await else { panic!("s is known") };
        assert_eq!((&s["desk_id"], &s["desk_notes"]), (&json!(k), &json!([v["note"]])));
        let Ok(Json(lost)) = get_session(Ax(app.clone()), Path("lost".into())).await else { panic!("lost is known") };
        assert_eq!((&lost["desk_id"], &lost["desk_notes"]), (&Value::Null, &json!([])));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_agents_note_goes_to_the_desk_its_last_start_named_and_a_hidden_session_is_told_why_it_has_none() {
        let (app, dir) = scratch_app();
        let (a, b) = app.db.write(|st| {
            let a = st.put_desk(store::Desk { name: "Alpha".into(), firmware_repos: vec!["/w/x".into()], ..Default::default() }, D0);
            let b = st.put_desk(store::Desk { name: "Beta".into(), firmware_repos: vec!["/w/b".into()], ..Default::default() }, D0);
            // First seen in Alpha's repo; its last start was in Beta's.
            let mut s = store::Session::new("s", "/w/x", D0);
            s.start_desk = Some(b.clone());
            st.sessions.insert("s".into(), s);
            st.sessions.insert("h".into(), store::Session::new("h", "/w/x", D0));
            st.hide_session("h");
            (a, b)
        });
        let post = |sid: &str, t: &str| session_desk_note(Ax(app.clone()), Path(sid.to_string()), text(t));
        let (code, v) = answer(post("s", "on board Q, flash over SWD only")).await;
        assert_eq!((code, v["desk_id"].as_str()), (StatusCode::CREATED, Some(b.as_str())));
        assert!(app.db.read(|st| st.desk_notes_of(&a).is_empty()));
        let Ok(Json(s)) = get_session(Ax(app.clone()), Path("s".into())).await else { panic!("s is known") };
        assert_eq!((&s["desk_id"], &s["desk_notes"]), (&json!(b), &json!([v["note"]])));
        let (code, e) = answer(post("h", "x")).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(e["error"].as_str().unwrap().starts_with("a hidden session, or one under an ignored path"), "{e}");
        let Ok(Json(h)) = get_session(Ax(app.clone()), Path("h".into())).await else { panic!("h is known") };
        assert_eq!((&h["desk_id"], &h["desk_notes"]), (&Value::Null, &json!([])));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_view_carries_the_viewed_desks_notes_and_null_with_no_desk_open() {
        let mut st = State::default();
        let a = st.put_desk(store::Desk { name: "Alpha".into(), ..Default::default() }, D0);
        let b = st.put_desk(store::Desk { name: "Beta".into(), ..Default::default() }, D0);
        let n = st.add_desk_note(&a, "only app Y matters", "user", None, D0).unwrap();
        let v = view_json(&st, &Cache::default(), D0 + H, 7, None, &UtcDays);
        assert_eq!(v["desk_notes"], Value::Null, "no desk open");
        st.ui_desk = Some(a.clone());
        let v = view_json(&st, &Cache::default(), D0 + H, 7, None, &UtcDays);
        assert_eq!(v["desk_notes"], json!({ "desk_id": a, "notes": [n], "used_chars": 21, "max_chars": 4000, "max_note_chars": 500 }));
        let other = view_json(&st, &Cache::default(), D0 + H, 7, Some(&b), &UtcDays);
        assert_eq!(other["desk_notes"], json!({ "desk_id": b, "notes": [], "used_chars": 0, "max_chars": 4000, "max_note_chars": 500 }));
    }

    #[test]
    fn a_desk_note_never_reaches_the_days_notes_the_polish_the_approve_note_the_day_list_or_a_tile() {
        let mut st = State::default();
        let k = st.put_desk(store::Desk { name: "Alpha".into(), firmware_repos: vec!["/w/x".into()], ..Default::default() }, D0);
        let w = st.create_item("Loader", None, D0);
        st.items.get_mut(&w).unwrap().desk_id = Some(k.clone());
        let mut s = crate::store::testing::session("s");
        s.item_id = Some(w.clone());
        crate::store::record_activity(&mut s, D0 + H, &UtcDays);
        crate::store::record_activity(&mut s, D0 + 2 * H, &UtcDays);
        st.sessions.insert("s".into(), s);
        st.add_line(&w, "2026-10-22", "flashed the loader", "agent", D0 + H);
        st.add_desk_note(&k, "only app Y on board Z matters", "agent", Some("s"), D0 + H).unwrap();
        st.add_desk_note(&k, "never branch for file F", "user", None, D0 + H).unwrap();
        st.ui_desk = Some(k.clone());
        let leaks = |s: &str| s.contains("board Z") || s.contains("file F");
        let day = st.day_notes(&w, "2026-10-22", &UtcDays);
        assert_eq!(day.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["flashed the loader"]);
        assert!(!leaks(&polish_prompt("Loader", "2026-10-22", 1.0, &day, &[], &[])));
        assert_eq!(approve_fallback_note(&st, &w, "2026-10-22"), "flashed the loader");
        assert!(st.tiles.values().flat_map(|t| &t.lines).chain(st.notes.values().flatten()).all(|l| !leaks(&l.text)));
        let v = view_json(&st, &Cache::default(), D0 + 3 * H, 7, None, &UtcDays);
        for part in ["cards", "hand", "day"] {
            assert!(!leaks(&v[part].to_string()), "{part}: {}", v[part]);
        }
        assert!(!leaks(&day_json(&st, &Cache::default(), "2026-10-22", D0 + 3 * H).to_string()));
        assert!(leaks(&v["desk_notes"].to_string()), "only the desk's own strip carries them");
    }

    #[test]
    fn a_start_entry_carries_the_item_the_worktree_and_the_prompt() {
        let mut st = State::default();
        let m = st.post_mail(start_entry("w3", "/w/fw-abc-7", "Read ABC-7"), D0);
        let got = st.take_mail(&m, D0 + 1).unwrap();
        assert_eq!((got.kind.as_str(), got.item_id.as_deref(), got.folder.as_str(), got.prompt.as_deref()), ("start", Some("w3"), "/w/fw-abc-7", Some("Read ABC-7")));
        assert_eq!(got.expires_ms, D0 + store::LAUNCH_CLAIM_MS);
    }

    // ------------------------------------------------------------ close-out

    fn git_in(dir: &std::path::Path, args: &[&str]) {
        let o = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// An item on ABC-1 whose suite folder holds one worktree on a branch
    /// of a repo with an origin. Returns (app, scratch dir, suite, item id,
    /// the window's folder).
    fn closeout_fixture(state_type: &str) -> (Shared, std::path::PathBuf, crate::suite::Suite, String, String) {
        let (app, dir) = scratch_app();
        let clone = dir.join("fw");
        let origin = dir.join("origin.git");
        std::fs::create_dir_all(&clone).unwrap();
        git_in(&dir, &["init", "--bare", "-b", "main", origin.to_str().unwrap()]);
        git_in(&clone, &["init", "-b", "main"]);
        git_in(&clone, &["config", "user.email", "t@example.com"]);
        git_in(&clone, &["config", "user.name", "t"]);
        git_in(&clone, &["commit", "--allow-empty", "-m", "first"]);
        git_in(&clone, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git_in(&clone, &["push", "origin", "main"]);
        let suite = crate::suite::Suite { root: dir.clone(), docs_repo: None };
        let folder = suite.issue_dir("ABC-1").unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let wt = folder.join("fw");
        git_in(&clone, &["worktree", "add", "-b", "abc-1", wt.to_str().unwrap()]);
        let issue = store::IssueRef { key: "ABC-1".into(), state_name: "Shipped".into(), state_type: state_type.into(), ..Default::default() };
        let id = app.db.write(|st| {
            let id = st.create_item("x", Some(issue), D0);
            st.items.get_mut(&id).unwrap().repo_path = Some(wt.display().to_string());
            id
        });
        (app, dir, suite, id, wt.display().to_string())
    }

    fn mail(app: &Shared, folder: &str) -> Vec<store::MailboxEntry> {
        app.db.read(|st| st.mail_for(folder, now_ms()).into_iter().cloned().collect())
    }

    #[tokio::test]
    async fn done_with_every_check_passed_posts_an_end_for_the_folder() {
        let (app, dir, suite, id, window) = closeout_fixture("completed");
        note_state(&app, &suite, &id, "completed").await;
        let m = mail(&app, &window);
        assert_eq!(m.len(), 1);
        let (m, now) = (&m[0], now_ms());
        assert_eq!((m.kind.as_str(), m.outcome.as_deref(), m.issue_key.as_deref(), m.blockers.clone()), ("end", Some("done"), Some("ABC-1"), None));
        assert_eq!(m.item_id.as_deref(), Some(id.as_str()));
        assert!(m.expires_ms > now + store::LAUNCH_CLAIM_MS * 1000, "a close-out waits for its window, not for a clock");
        assert_eq!(app.db.read(|st| st.items[&id].close_out.clone()), Some(store::CloseOut { outcome: "done".into(), blockers: vec![], removal: Some(store::Removal::new(store::Removal::LEFT, CHAT_OFF_WHY)) }));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn done_with_a_dirty_worktree_or_an_unlanded_branch_posts_an_unfinished_naming_each() {
        let (app, dir, suite, id, window) = closeout_fixture("completed");
        let wt = std::path::PathBuf::from(&window);
        git_in(&wt, &["config", "user.email", "t@example.com"]);
        git_in(&wt, &["config", "user.name", "t"]);
        git_in(&wt, &["commit", "--allow-empty", "-m", "work"]);
        std::fs::write(wt.join("scratch.txt"), "x").unwrap();
        note_state(&app, &suite, &id, "completed").await;
        let m = mail(&app, &window);
        assert_eq!((m.len(), m[0].kind.as_str()), (1, "unfinished"));
        let b = m[0].blockers.clone().unwrap();
        assert_eq!(b.len(), 2, "{b:?}");
        assert!(b.iter().all(|b| b.repo == "fw"));
        assert!(b[0].reason.contains("uncommitted") && b[1].reason.contains("abc-1 is not on origin/main"), "{b:?}");
        // The answer for the item carries it.
        let c = app.db.read(|st| st.items[&id].close_out.clone()).unwrap();
        assert_eq!((c.outcome.as_str(), c.blockers.len()), ("done", 2));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn canceled_checks_only_uncommitted_files() {
        let (app, dir, suite, id, window) = closeout_fixture("canceled");
        let wt = std::path::PathBuf::from(&window);
        git_in(&wt, &["config", "user.email", "t@example.com"]);
        git_in(&wt, &["config", "user.name", "t"]);
        git_in(&wt, &["commit", "--allow-empty", "-m", "work"]);
        note_state(&app, &suite, &id, "canceled").await;
        assert_eq!(mail(&app, &window)[0].kind, "end", "an unlanded branch does not hold a canceled issue");
        std::fs::write(wt.join("scratch.txt"), "x").unwrap();
        // Same outcome again is once per move: nothing new.
        note_state(&app, &suite, &id, "canceled").await;
        assert_eq!(mail(&app, &window)[0].kind, "end");
        // Finish re-runs and replaces the untaken entry.
        let Json(v) = finish_core(&app, &suite, &id).await.unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(v["ended"], false);
        assert_eq!(v["blockers"][0]["repo"], "fw");
        let m = mail(&app, &window);
        assert_eq!((m.len(), m[0].kind.as_str()), (1, "unfinished"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn finish_answers_ended_when_clean_and_refuses_an_open_issue() {
        let (app, dir, suite, id, window) = closeout_fixture("canceled");
        let Json(v) = finish_core(&app, &suite, &id).await.unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(v, json!({ "ended": true }));
        assert_eq!(mail(&app, &window)[0].kind, "end");
        app.db.write(|st| st.items.get_mut(&id).unwrap().issue.as_mut().unwrap().state_type = "started".into());
        assert_eq!(finish_core(&app, &suite, &id).await.err().unwrap().0, StatusCode::CONFLICT);
        assert_eq!(finish_core(&app, &suite, "nope").await.err().unwrap().0, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_open_state_clears_the_record_so_the_next_move_posts_again() {
        let (app, dir, suite, id, window) = closeout_fixture("completed");
        note_state(&app, &suite, &id, "completed").await;
        note_state(&app, &suite, &id, "started").await;
        assert_eq!(app.db.read(|st| st.items[&id].close_out.clone()), None);
        let first = mail(&app, &window)[0].id.clone();
        note_state(&app, &suite, &id, "canceled").await;
        let m = mail(&app, &window);
        assert_eq!((m.len(), m[0].id != first, m[0].outcome.as_deref()), (1, true, Some("canceled")), "a newer entry replaces the untaken one");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_refresh_pass_closes_out_a_move_made_in_linear_once() {
        let (app, dir, suite, id, window) = closeout_fixture("started");
        let (scope, mut got) = refs_index();
        got.issues = Some(vec![refs::RefIssue { key: "ABC-1".into(), state: "Shipped".into(), state_type: "completed".into(), ..Default::default() }]);
        app.refs.apply("k1", &scope, got, D0);
        close_out_pass(&app, &suite, &[]).await;
        let first = mail(&app, &window);
        assert_eq!((first.len(), first[0].kind.as_str()), (1, "end"));
        // Taken by the window, and the next refresh sees the same move: nothing again.
        let taken = first[0].id.clone();
        app.db.write(|st| st.take_mail(&taken, now_ms())).unwrap();
        close_out_pass(&app, &suite, &[]).await;
        assert!(mail(&app, &window).is_empty(), "one close-out per move");
        // Back to open clears; Linear's next state is a new move.
        let (scope, mut got) = refs_index();
        got.issues = Some(vec![refs::RefIssue { key: "ABC-1".into(), state: "In Progress".into(), state_type: "started".into(), ..Default::default() }]);
        app.refs.apply("k1", &scope, got, D0 + 1);
        close_out_pass(&app, &suite, &[]).await;
        assert_eq!(app.db.read(|st| st.items[&id].close_out.clone()), None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_issue_with_no_folder_here_is_left_alone() {
        let (app, dir, suite, id, window) = closeout_fixture("completed");
        std::fs::remove_dir_all(suite.issue_dir("ABC-1").unwrap()).unwrap();
        note_state(&app, &suite, &id, "completed").await;
        assert!(mail(&app, &window).is_empty());
        assert_eq!(app.db.read(|st| st.items[&id].close_out.clone()), None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_mailbox_refuses_an_end_and_an_unfinished() {
        let (app, dir) = scratch_app();
        let post = |b: Value| post_mailbox(Ax(app.clone()), Json(serde_json::from_value(b).unwrap()));
        for kind in ["end", "unfinished"] {
            assert!(post(json!({"kind": kind, "folder": "/w/fw", "outcome": "done"})).await.is_err(), "{kind}");
        }
        assert!(app.db.read(|st| st.mailbox.is_empty()));
        std::fs::remove_dir_all(dir).ok();
    }

    // ------------------------------------------------------------ the folder's removal (decision 84)

    fn chat_on(app: &Shared) {
        app.db.write(|st| st.settings.chat_panel = true);
    }

    fn removal(app: &Shared, id: &str) -> store::Removal {
        app.db.read(|st| st.items[id].close_out.clone().unwrap().removal.unwrap())
    }

    fn polled(app: &Shared, folder: &str, at: i64) {
        app.cache.lock().unwrap().polled.insert(store::norm_folder(folder), at);
    }

    #[tokio::test]
    async fn the_folder_goes_once_no_poll_has_come_for_the_grace_and_a_symlinks_target_stays() {
        let (app, dir, suite, id, window) = closeout_fixture("canceled");
        chat_on(&app);
        let sibling = dir.join("sibling");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("keep.txt"), "x").unwrap();
        let folder = suite.issue_dir("ABC-1").unwrap();
        std::os::unix::fs::symlink(&sibling, folder.join("sibling")).unwrap();
        note_state(&app, &suite, &id, "canceled").await;
        assert_eq!(removal(&app, &id).state, store::Removal::WAITING);
        polled(&app, &window, 1_000_000);
        removal_pass(&app, &suite, 1_000_000 + WINDOW_GRACE_MS - 1).await;
        assert!(folder.is_dir(), "a window that polled within the grace still shows it");
        assert_eq!(removal(&app, &id).state, store::Removal::WAITING);
        removal_pass(&app, &suite, 1_000_000 + WINDOW_GRACE_MS).await;
        assert!(!folder.exists());
        assert!(sibling.join("keep.txt").exists(), "a symlink's target is untouched");
        assert_eq!(removal(&app, &id).state, store::Removal::REMOVED);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_desk_that_has_just_started_does_not_read_a_folder_as_windowless() {
        let (app, dir, suite, id, _window) = closeout_fixture("canceled");
        chat_on(&app);
        note_state(&app, &suite, &id, "canceled").await;
        let folder = suite.issue_dir("ABC-1").unwrap();
        app.cache.lock().unwrap().started_ms = 5_000_000;
        // No poll has ever arrived, and the desk started a moment ago.
        removal_pass(&app, &suite, 5_000_000 + WINDOW_GRACE_MS - 1).await;
        assert!(folder.is_dir());
        assert_eq!(removal(&app, &id).state, store::Removal::WAITING);
        // A poll before the start does not count for more than the start.
        polled(&app, &folder.join("fw").to_string_lossy(), 4_000_000);
        removal_pass(&app, &suite, 5_000_000 + WINDOW_GRACE_MS - 1).await;
        assert!(folder.is_dir());
        removal_pass(&app, &suite, 5_000_000 + WINDOW_GRACE_MS).await;
        assert!(!folder.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn with_the_chat_setting_off_nothing_is_removed_and_the_record_says_why() {
        let (app, dir, suite, id, _window) = closeout_fixture("canceled");
        note_state(&app, &suite, &id, "canceled").await;
        let r = removal(&app, &id);
        assert_eq!(r.state, store::Removal::LEFT);
        assert!(r.why.contains("chat panel setting is off"), "{}", r.why);
        removal_pass(&app, &suite, i64::MAX / 2).await;
        assert!(suite.issue_dir("ABC-1").unwrap().is_dir());
        // Turned off after the close-out: the waiting record turns into left.
        let (app, dir2, suite, id, _w) = closeout_fixture("canceled");
        chat_on(&app);
        note_state(&app, &suite, &id, "canceled").await;
        app.db.write(|st| st.settings.chat_panel = false);
        removal_pass(&app, &suite, i64::MAX / 2).await;
        assert_eq!(removal(&app, &id).state, store::Removal::LEFT);
        assert!(suite.issue_dir("ABC-1").unwrap().is_dir());
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(dir2).ok();
    }

    #[tokio::test]
    async fn uncommitted_files_at_removal_time_post_an_unfinished_and_remove_nothing() {
        let (app, dir, suite, id, window) = closeout_fixture("canceled");
        chat_on(&app);
        note_state(&app, &suite, &id, "canceled").await;
        std::fs::write(std::path::Path::new(&window).join("late.txt"), "x").unwrap();
        removal_pass(&app, &suite, i64::MAX / 2).await;
        assert!(suite.issue_dir("ABC-1").unwrap().is_dir());
        let m = mail(&app, &window);
        assert_eq!((m.len(), m[0].kind.as_str(), m[0].outcome.as_deref()), (1, "unfinished", Some("canceled")));
        let b = m[0].blockers.clone().unwrap();
        assert!(b[0].repo == "fw" && b[0].reason.contains("uncommitted"), "{b:?}");
        let c = app.db.read(|st| st.items[&id].close_out.clone()).unwrap();
        assert_eq!((c.blockers.len(), c.removal.unwrap().state), (1, store::Removal::LEFT.to_string()));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_mailbox_route_records_the_poll() {
        let (app, dir) = scratch_app();
        let q = || Query(MailQuery { folder: Some("/w/fw-1/".into()) });
        assert!(app.cache.lock().unwrap().polled.is_empty());
        let _ = get_mailbox(Ax(app.clone()), q()).await.unwrap_or_else(|e| panic!("{}", e.1));
        assert!(app.cache.lock().unwrap().polled.contains_key("/w/fw-1"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_close_out_goes_when_its_folder_does_or_a_claim_after_it_was_taken() {
        let mut st = State::default();
        let here = std::env::temp_dir().display().to_string();
        let end = |folder: &str| MailboxEntry { kind: "end".into(), folder: folder.into(), ..Default::default() };
        let waiting = st.post_mail(end(&here), D0);
        st.post_mail(end("/no/such/folder/here"), D0);
        st.prune(D0 + 10 * store::LAUNCH_CLAIM_MS);
        assert_eq!(st.mailbox.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), [waiting.as_str()], "untaken waits as long as its folder is there");
        st.take_mail(&waiting, D0 + 11 * store::LAUNCH_CLAIM_MS).unwrap();
        st.prune(D0 + 11 * store::LAUNCH_CLAIM_MS + store::LAUNCH_CLAIM_MS / 2);
        assert_eq!(st.mailbox.len(), 1, "a taken one is kept for a claim's time, so a second take is told");
        st.prune(D0 + 12 * store::LAUNCH_CLAIM_MS + 1);
        assert!(st.mailbox.is_empty());
    }

    /// A GitHub stand-in for PR 5 of `o/r`: comments 11 (a root), 12 (a reply
    /// under 11) and 21 (another root). Records each reply posted.
    async fn github_stub() -> (String, Arc<Mutex<Vec<(u64, String)>>>) {
        use axum::routing::get as aget;
        let posted: Arc<Mutex<Vec<(u64, String)>>> = Default::default();
        let log = posted.clone();
        let router = Router::new()
            .route(
                "/repos/o/r/pulls/5/comments",
                aget(|| async {
                    Json(json!([
                        {"id": 11, "in_reply_to_id": null}, {"id": 12, "in_reply_to_id": 11}, {"id": 21, "in_reply_to_id": null}
                    ]))
                }),
            )
            .route(
                "/repos/o/r/pulls/5/comments/{root}/replies",
                post(move |Path(root): Path<u64>, Json(b): Json<Value>| {
                    let log = log.clone();
                    async move {
                        let body = b["body"].as_str().unwrap_or_default().to_string();
                        if body == "boom" {
                            return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"message": "nope"})));
                        }
                        let n = { let mut l = log.lock().unwrap(); l.push((root, body)); l.len() };
                        (StatusCode::CREATED, Json(json!({"html_url": format!("https://github.com/o/r/pull/5#discussion_r{n}")})))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.ok() });
        (base, posted)
    }

    fn gh_account() -> Vec<crate::connectors::Account> {
        vec![crate::connectors::Account { label: "stub".into(), token: "t".into(), mcp: None }]
    }

    async fn gh_draft(app: &Shared, replies: Value) -> store::Draft {
        let body = json!({"kind": "github_replies", "repo": "o/r", "pr": 5, "gh_replies": replies});
        let Ok(Json(v)) = create_draft(Ax(app.clone()), HeaderMap::new(), Json(serde_json::from_value(body).unwrap())).await else { panic!("draft refused") };
        assert!(v["status"].as_str().unwrap().contains("waiting"), "{v}");
        let id = v["draft_id"].as_str().unwrap().to_string();
        app.db.read(|st| st.drafts[&id].clone())
    }

    #[tokio::test]
    async fn review_replies_wait_for_send_then_land_each_in_its_thread_with_urls() {
        let (app, dir) = scratch_app();
        let (api, posted) = github_stub().await;
        let d = gh_draft(&app, json!([{"comment_id": 12, "body": " one "}, {"comment_id": 21, "body": "two"}])).await;
        assert_eq!(d.status, "open");
        assert!(posted.lock().unwrap().is_empty(), "creating the draft posts nothing");
        let Ok(Json(v)) = send_github_replies(&app, &gh_account(), &api, &d).await else { panic!("send failed") };
        assert_eq!(v["urls"].as_array().unwrap().len(), 2);
        assert_eq!(*posted.lock().unwrap(), vec![(11, "one".to_string()), (21, "two".to_string())], "a reply to a reply goes under its thread's root");
        let after = app.db.read(|st| st.drafts[&d.id].clone());
        assert_eq!(after.status, "sent");
        assert!(after.gh_replies.iter().all(|r| r.url.is_some()));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_comment_id_off_the_pr_stops_the_send_before_anything_is_posted() {
        let (app, dir) = scratch_app();
        let (api, posted) = github_stub().await;
        let d = gh_draft(&app, json!([{"comment_id": 11, "body": "a"}, {"comment_id": 999, "body": "b"}])).await;
        let Err(ApiError(_, m)) = send_github_replies(&app, &gh_account(), &api, &d).await else { panic!("sent") };
        assert!(m.contains("999") && m.contains("nothing was posted"), "{m}");
        assert!(posted.lock().unwrap().is_empty());
        assert_eq!(app.db.read(|st| st.drafts[&d.id].status.clone()), "open");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_failed_reply_keeps_the_draft_and_a_retry_skips_what_posted() {
        let (app, dir) = scratch_app();
        let (api, posted) = github_stub().await;
        let d = gh_draft(&app, json!([{"comment_id": 11, "body": "a"}, {"comment_id": 21, "body": "boom"}])).await;
        let Err(ApiError(c, m)) = send_github_replies(&app, &gh_account(), &api, &d).await else { panic!("sent") };
        assert_eq!(c, StatusCode::BAD_GATEWAY);
        assert!(m.contains("1 of 2"), "{m}");
        let mid = app.db.read(|st| st.drafts[&d.id].clone());
        assert_eq!(mid.status, "open");
        assert!(mid.gh_replies[0].url.is_some() && mid.gh_replies[1].url.is_none());
        let patch = DraftPatch { title: None, body: None, replies: None, gh_replies: Some(vec![mid.gh_replies[0].clone(), store::GhReply { body: "fixed".into(), ..mid.gh_replies[1].clone() }]) };
        let _ = patch_draft(Ax(app.clone()), Path(d.id.clone()), Json(patch)).await.ok().unwrap();
        let again = app.db.read(|st| st.drafts[&d.id].clone());
        let Ok(Json(v)) = send_github_replies(&app, &gh_account(), &api, &again).await else { panic!("retry failed") };
        assert_eq!(v["urls"].as_array().unwrap().len(), 2);
        assert_eq!(posted.lock().unwrap().len(), 2, "the first reply was not posted twice");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_review_replies_draft_needs_a_repo_a_pr_and_non_empty_replies() {
        let (app, dir) = scratch_app();
        let make = |b: Value| create_draft(Ax(app.clone()), HeaderMap::new(), Json(serde_json::from_value(b).unwrap()));
        for b in [
            json!({"kind": "github_replies", "pr": 5, "gh_replies": [{"comment_id": 1, "body": "x"}]}),
            json!({"kind": "github_replies", "repo": "o/r", "gh_replies": [{"comment_id": 1, "body": "x"}]}),
            json!({"kind": "github_replies", "repo": "o/r", "pr": 5, "gh_replies": []}),
            json!({"kind": "github_replies", "repo": "o/r", "pr": 5, "gh_replies": [{"comment_id": 1, "body": " "}]}),
        ] {
            assert!(make(b).await.is_err());
        }
        assert_eq!(app.db.read(|st| st.drafts.len()), 0);
        std::fs::remove_dir_all(dir).ok();
    }

    async fn comment_draft(app: &Shared, body: &str) -> String {
        let b = json!({"kind": "linear_comment", "issue_key": "ABC-1", "body": body});
        let Ok(Json(v)) = create_draft(Ax(app.clone()), HeaderMap::new(), Json(serde_json::from_value(b).unwrap())).await else { panic!("draft refused") };
        v["draft_id"].as_str().unwrap().to_string()
    }

    async fn owner_edits(app: &Shared, id: &str, body: &str) {
        let patch = DraftPatch { title: None, body: Some(body.into()), replies: None, gh_replies: None };
        let _ = patch_draft(Ax(app.clone()), Path(id.into()), Json(patch)).await.ok().unwrap();
    }

    fn rev(section: Option<&str>, text: &str) -> Json<Revision> {
        Json(Revision { comment_id: None, section: section.map(Into::into), text: text.into(), images: None })
    }

    #[tokio::test]
    async fn a_revision_keeps_the_owners_edits_and_the_diff_after_send_is_theirs_alone() {
        let (app, dir) = scratch_app();
        let id = comment_draft(&app, "## Summary\nfirst\n\n## Plan\nstep one").await;
        owner_edits(&app, &id, "## Summary\nfirst, tightened\n\n## Plan\nstep one").await;
        let Ok(Json(v)) = revise_draft(Ax(app.clone()), Path(id.clone()), rev(Some("Plan"), "step one\nstep two")).await else { panic!("refused") };
        assert_eq!(v["owner_edits_kept"], true);
        let Ok(Json(v)) = revise_draft(Ax(app.clone()), Path(id.clone()), rev(None, "## Risks\nnone")).await else { panic!("refused") };
        assert_eq!(v["ok"], true);
        // Send marks it sent without a network call here; the record is the same.
        app.db.write(|st| st.drafts.get_mut(&id).unwrap().status = "sent".into());
        let Ok(Json(d)) = get_draft(Ax(app.clone()), Path(id.clone()), no_query()).await else { panic!() };
        assert!(d["body"].as_str().unwrap().contains("first, tightened") && d["body"].as_str().unwrap().contains("step two"));
        assert!(d["agent_body"].as_str().unwrap().contains("step two") && d["agent_body"].as_str().unwrap().contains("\nfirst\n"));
        assert_eq!(d["owner_diff"], "- first\n+ first, tightened");
        assert_eq!(d["owner_edited"], true);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_revision_over_an_owner_edit_is_a_409_naming_it_and_changes_nothing() {
        let (app, dir) = scratch_app();
        let id = comment_draft(&app, "## Plan\nstep one").await;
        owner_edits(&app, &id, "## Plan\nmy step").await;
        let Err(ApiError(c, m)) = revise_draft(Ax(app.clone()), Path(id.clone()), rev(Some("Plan"), "x")).await else { panic!("applied") };
        assert_eq!(c, StatusCode::CONFLICT);
        assert!(m.contains("Plan") && m.contains("my step") && m.contains("step one"), "{m}");
        let d = app.db.read(|st| st.drafts[&id].clone());
        assert_eq!((d.body.as_str(), d.agent_body.as_deref()), ("## Plan\nmy step", Some("## Plan\nstep one")));
        let Err(ApiError(c, _)) = revise_draft(Ax(app.clone()), Path(id.clone()), rev(Some("Nope"), "x")).await else { panic!() };
        assert_eq!(c, StatusCode::BAD_REQUEST);
        app.db.write(|st| st.drafts.get_mut(&id).unwrap().status = "discarded".into());
        let Err(ApiError(c, _)) = revise_draft(Ax(app.clone()), Path(id), rev(None, "x")).await else { panic!() };
        assert_eq!(c, StatusCode::NOT_FOUND, "only an open draft is revised");
        std::fs::remove_dir_all(dir).ok();
    }

    fn no_query() -> Query<HashMap<String, String>> {
        Query(HashMap::new())
    }

    #[tokio::test]
    async fn every_revision_and_owner_edit_is_a_version_and_a_no_op_patch_adds_none() {
        let (app, dir) = scratch_app();
        let id = comment_draft(&app, "## Plan\none").await;
        owner_edits(&app, &id, "## Plan\none").await;
        owner_edits(&app, &id, "## Plan\nmine").await;
        let _ = revise_draft(Ax(app.clone()), Path(id.clone()), rev(None, "tail")).await.ok().unwrap();
        owner_edits(&app, &id, "## Plan\nmine again").await;
        let Ok(Json(d)) = get_draft(Ax(app.clone()), Path(id.clone()), no_query()).await else { panic!() };
        let by: Vec<_> = d["versions"].as_array().unwrap().iter().map(|v| (v["n"].as_u64().unwrap(), v["by"].as_str().unwrap().to_string())).collect();
        assert_eq!(by, [(1, "agent".to_string()), (2, "owner".into()), (3, "agent".into()), (4, "owner".into())]);
        assert_eq!(d["agent_body"], "## Plan\none\n\ntail");
        assert_eq!(d["owner_diff"], "- one\n- \n- tail\n+ mine again");
        let q = Query(HashMap::from([("from".to_string(), "1".to_string()), ("to".to_string(), "3".to_string())]));
        let Ok(Json(d)) = get_draft(Ax(app.clone()), Path(id.clone()), q).await else { panic!() };
        assert_eq!(d["version_diff"]["diff"], "+ \n+ tail");
        let q = Query(HashMap::from([("to".to_string(), "4".to_string())]));
        let Ok(Json(d)) = get_draft(Ax(app.clone()), Path(id.clone()), q).await else { panic!() };
        assert_eq!((d["version_diff"]["from"].as_u64(), d["version_diff"]["to"].as_u64()), (Some(3), Some(4)));
        let q = Query(HashMap::from([("to".to_string(), "9".to_string())]));
        assert!(get_draft(Ax(app.clone()), Path(id), q).await.is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_draft_stored_before_versions_reads_with_a_synthesized_history_and_grows_from_it() {
        let (app, dir) = scratch_app();
        let id = comment_draft(&app, "agent text").await;
        app.db.write(|st| {
            let d = st.drafts.get_mut(&id).unwrap();
            d.versions.clear();
            d.body = "owner text".into();
        });
        let Ok(Json(d)) = get_draft(Ax(app.clone()), Path(id.clone()), no_query()).await else { panic!() };
        let v = d["versions"].as_array().unwrap();
        assert_eq!((v.len(), v[0]["text"].as_str(), v[1]["by"].as_str(), v[1]["text"].as_str()), (2, Some("agent text"), Some("owner"), Some("owner text")));
        assert_eq!(d["owner_diff"], "- agent text\n+ owner text");
        owner_edits(&app, &id, "owner text 2").await;
        let n = app.db.read(|st| st.drafts[&id].versions.iter().map(|v| v.n).collect::<Vec<_>>());
        assert_eq!(n, [1, 2, 3]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_history_is_bounded_keeping_version_one_and_the_newest() {
        let mut d = store::Draft { id: "d".into(), kind: "linear_comment".into(), issue_key: None, team_key: None, title: None, body: "b".into(), item_id: None, created_ms: 0, status: "open".into(), url: None, project_id: None, reply_to: None, replies: vec![], base: None, repo: None, pr: None, gh_replies: vec![], agent_body: None, versions: vec![], images: vec![] };
        for i in 0..80 {
            d.push_version("agent", format!("t{i}"), i);
        }
        assert_eq!(d.versions.len(), store::MAX_VERSIONS);
        assert_eq!((d.versions[0].n, d.versions.last().unwrap().n), (1, 81));
    }

    #[tokio::test]
    async fn an_unedited_draft_reports_no_owner_diff_and_a_replies_draft_is_not_revised() {
        let (app, dir) = scratch_app();
        let id = comment_draft(&app, "just text").await;
        let Ok(Json(d)) = get_draft(Ax(app.clone()), Path(id), no_query()).await else { panic!() };
        assert_eq!((d["owner_diff"].as_str(), d["owner_edited"].as_bool()), (Some(""), Some(false)));
        let g = gh_draft(&app, json!([{"comment_id": 1, "body": "x"}])).await;
        assert!(revise_draft(Ax(app.clone()), Path(g.id), rev(None, "y")).await.is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    fn rev_reply(comment_id: Option<u64>, text: &str) -> Json<Revision> {
        Json(Revision { comment_id, section: None, text: text.into(), images: None })
    }

    #[tokio::test]
    async fn one_reply_is_revised_and_an_owner_edited_or_posted_one_is_refused() {
        let (app, dir) = scratch_app();
        let g = gh_draft(&app, json!([{"comment_id": 1, "body": "one"}, {"comment_id": 2, "body": "two"}, {"comment_id": 3, "body": "three"}])).await;
        let id = g.id.clone();
        let edit = |app: &Shared, id: &str, replies: Vec<store::GhReply>| {
            let patch = DraftPatch { title: None, body: None, replies: None, gh_replies: Some(replies) };
            let (app, id) = (app.clone(), id.to_string());
            async move { let _ = patch_draft(Ax(app), Path(id), Json(patch)).await.ok().unwrap(); }
        };
        let get = |app: &Shared, id: &str| app.db.read(|st| st.drafts.get(id).cloned().unwrap());
        // Owner edits reply 2 on the tab.
        let mut rs = get(&app, &id).gh_replies;
        rs[1].body = "two, tightened".into();
        edit(&app, &id, rs).await;
        // Revising reply 1 changes only reply 1.
        assert!(revise_draft(Ax(app.clone()), Path(id.clone()), rev_reply(Some(1), "one, better")).await.is_ok());
        let d = get(&app, &id);
        let bodies: Vec<_> = d.gh_replies.iter().map(|r| r.body.as_str()).collect();
        assert_eq!(bodies, ["one, better", "two, tightened", "three"]);
        assert_eq!(d.gh_replies[0].agent_body.as_deref(), Some("one, better"));
        assert_eq!(d.gh_replies[1].agent_body.as_deref(), Some("two"));
        let by: Vec<_> = d.versions.iter().map(|v| (v.n, v.by.as_str())).collect();
        assert_eq!(by, [(1, "agent"), (2, "owner"), (3, "agent")]);
        // The edited reply is refused, naming it and both texts, and nothing changes.
        let Err(ApiError(c, m)) = revise_draft(Ax(app.clone()), Path(id.clone()), rev_reply(Some(2), "x")).await else { panic!("applied") };
        assert_eq!(c, StatusCode::CONFLICT);
        assert!(m.contains("comment 2") && m.contains("two, tightened") && m.contains("two"), "{m}");
        assert_eq!(get(&app, &id), d);
        // A posted reply is refused.
        let mut rs = d.gh_replies.clone();
        rs[2].url = Some("https://x/3".into());
        app.db.write(|st| { st.drafts.get_mut(&id).unwrap().gh_replies = rs; Ok::<_, ApiError>(()) }).ok().unwrap();
        let Err(ApiError(c, m)) = revise_draft(Ax(app.clone()), Path(id.clone()), rev_reply(Some(3), "x")).await else { panic!("applied") };
        assert_eq!(c, StatusCode::CONFLICT);
        assert!(m.contains("posted"), "{m}");
        // No comment_id, an unknown one: 400.
        for r in [rev_reply(None, "x"), rev_reply(Some(9), "x")] {
            let Err(ApiError(c, _)) = revise_draft(Ax(app.clone()), Path(id.clone()), r).await else { panic!("applied") };
            assert_eq!(c, StatusCode::BAD_REQUEST);
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[derive(Default, Clone)]
    struct UploadLog {
        uploads: Vec<Value>,
        puts: Vec<(String, HashMap<String, String>, Vec<u8>)>,
        comments: Vec<Value>,
        issues: Vec<Value>,
    }

    fn snapshot(log: &Arc<Mutex<UploadLog>>) -> UploadLog {
        log.lock().unwrap().clone()
    }

    async fn fake_linear_uploads(fail_put: &'static str) -> Arc<Mutex<UploadLog>> {
        let log: Arc<Mutex<UploadLog>> = Default::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (gql_log, put_log, put_base) = (log.clone(), log.clone(), base.clone());
        let router = Router::new()
            .route(
                "/graphql",
                post(move |Json(b): Json<Value>| {
                    let log = gql_log.clone();
                    let base = put_base.clone();
                    async move {
                        let q = b["query"].as_str().unwrap_or_default();
                        let vars = b["variables"].clone();
                        let mut l = log.lock().unwrap();
                        if q.contains("fileUpload") {
                            l.uploads.push(vars.clone());
                            let n = l.uploads.len();
                            let name = vars["name"].as_str().unwrap_or_default();
                            return Json(json!({"data": {"fileUpload": {"success": true, "uploadFile": {
                                "uploadUrl": format!("{base}/put/{n}/{name}"), "assetUrl": format!("https://uploads.linear.app/ws/asset-{n}"),
                                "headers": [{"key": "x-goog-meta-desk", "value": "yes"}, {"key": "Content-Disposition", "value": "inline"}]}}}}));
                        }
                        if q.contains("commentCreate") {
                            l.comments.push(vars["input"].clone());
                            return Json(json!({"data": {"commentCreate": {"success": true, "comment": {"id": format!("c{}", l.comments.len()), "url": "https://linear.app/x/issue/ABC-1#c"}}}}));
                        }
                        if q.contains("issueCreate") {
                            l.issues.push(vars.clone());
                            return Json(json!({"data": {"issueCreate": {"success": true, "issue": {"identifier": "ABC-9", "url": "https://linear.app/x/issue/ABC-9"}}}}));
                        }
                        if q.contains("teams(") {
                            let hit = vars["k"].as_str().is_some_and(|k| k.eq_ignore_ascii_case("ABC"));
                            return Json(json!({"data": {"teams": {"nodes": if hit { json!([{"id": "t1", "key": "ABC"}]) } else { json!([]) }}}}));
                        }
                        if vars["id"] == "ABC-1" {
                            return Json(json!({"data": {"issue": {"id": "i1"}}}));
                        }
                        Json(json!({"errors": [{"message": "Entity not found: Issue"}]}))
                    }
                }),
            )
            .route(
                "/put/{n}/{name}",
                axum::routing::put(move |Path((_, name)): Path<(u32, String)>, headers: HeaderMap, body: axum::body::Bytes| {
                    let log = put_log.clone();
                    async move {
                        let h = headers.iter().map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or_default().to_string())).collect();
                        log.lock().unwrap().puts.push((name.clone(), h, body.to_vec()));
                        if name == fail_put {
                            return StatusCode::FORBIDDEN;
                        }
                        StatusCode::OK
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.ok() });
        crate::linear::TEST_URL.with(|u| *u.borrow_mut() = Some(format!("{base}/graphql")));
        log
    }

    fn image_files(dir: &std::path::Path, names: &[&str]) -> Vec<std::path::PathBuf> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let p = dir.join(n);
                let mut bytes = if n.ends_with(".jpg") { images::testing::JPEG.to_vec() } else { images::testing::PNG.to_vec() };
                bytes.push(i as u8);
                std::fs::write(&p, bytes).unwrap();
                p
            })
            .collect()
    }

    fn proposed(paths: &[std::path::PathBuf]) -> Value {
        json!(paths.iter().map(|p| json!({"path": p})).collect::<Vec<_>>())
    }

    async fn made(app: &Shared, b: Value) -> Result<(String, Value), ApiError> {
        let Json(v) = create_draft(Ax(app.clone()), HeaderMap::new(), Json(serde_json::from_value(b).unwrap())).await?;
        Ok((v["draft_id"].as_str().unwrap().to_string(), v))
    }

    fn work_account() -> Vec<crate::connectors::Account> {
        vec![crate::connectors::Account::new("work", "k")]
    }

    #[tokio::test]
    async fn an_issue_draft_keeps_copies_of_its_images_and_its_send_uploads_each_then_files_them_inline() {
        let (app, dir) = scratch_app();
        let src = images::testing::scratch("issue");
        let files = image_files(&src, &["rise.png", "fall.jpg", "idle.png"]);
        let mut list = proposed(&files);
        list[1]["alt"] = json!("falling [edge]");
        let body = json!({"kind": "linear_issue", "team_key": "ABC", "title": "Ringing on the rail", "body": "Rising:\n{{image:1}}\n\nFalling:\n{{image:2}}", "images": list});
        let (id, v) = made(&app, body).await.ok().expect("draft refused");
        assert_eq!(v["images"].as_array().unwrap().iter().map(|i| i["placeholder"].as_str().unwrap()).collect::<Vec<_>>(), ["{{image:1}}", "{{image:2}}", "{{image:3}}"]);
        let d = app.db.read(|st| st.drafts[&id].clone());
        assert!(d.body.ends_with("{{image:2}}\n\n{{image:3}}"), "the image the text does not name is placed at the end: {}", d.body);
        assert_eq!(d.agent_body.as_deref(), Some(d.body.as_str()));
        for (img, src) in d.images.iter().zip(&files) {
            assert!(img.path.starts_with(&*images::dir_of(app.db.dir(), &id).to_string_lossy()), "{}", img.path);
            assert_eq!(std::fs::read(&img.path).unwrap(), std::fs::read(src).unwrap());
        }
        std::fs::remove_dir_all(&src).unwrap();
        let log = fake_linear_uploads("").await;
        let Ok(Json(sent)) = send_linear(&app, &work_account(), &d).await else { panic!("send failed") };
        assert_eq!(sent["url"], "https://linear.app/x/issue/ABC-9");
        let l = snapshot(&log);
        let shapes: Vec<(String, String, u64)> =
            l.uploads.iter().map(|u| (u["name"].as_str().unwrap().into(), u["ct"].as_str().unwrap().into(), u["size"].as_u64().unwrap())).collect();
        assert_eq!(shapes, vec![("rise.png".into(), "image/png".into(), 17), ("fall.jpg".into(), "image/jpeg".into(), 11), ("idle.png".into(), "image/png".into(), 17)]);
        assert_eq!(l.puts.len(), 3);
        for (n, (name, h, bytes)) in l.puts.iter().enumerate() {
            assert_eq!(name, &d.images[n].name);
            assert_eq!(h.get("content-type").map(String::as_str), Some(d.images[n].mime.as_str()));
            assert_eq!(h.get("cache-control").map(String::as_str), Some("public, max-age=31536000"));
            assert_eq!(h.get("x-goog-meta-desk").map(String::as_str), Some("yes"));
            assert_eq!(h.get("content-disposition").map(String::as_str), Some("inline"));
            assert_eq!(bytes.len() as u64, d.images[n].size);
        }
        assert_eq!(l.issues.len(), 1);
        assert_eq!(
            l.issues[0]["d"].as_str().unwrap(),
            "Rising:\n![rise.png](https://uploads.linear.app/ws/asset-1)\n\nFalling:\n![falling \\[edge\\]](https://uploads.linear.app/ws/asset-2)\n\n![idle.png](https://uploads.linear.app/ws/asset-3)"
        );
        let after = app.db.read(|st| st.drafts[&id].clone());
        assert_eq!(after.status, "sent");
        assert_eq!(after.body, d.body, "the draft keeps its text as the owner left it");
        assert_eq!(after.images.iter().filter_map(|i| i.asset_url.as_deref()).collect::<Vec<_>>(), ["https://uploads.linear.app/ws/asset-1", "https://uploads.linear.app/ws/asset-2", "https://uploads.linear.app/ws/asset-3"]);
        assert!(!images::dir_of(app.db.dir(), &id).exists(), "the copies go once sent");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_failed_upload_posts_nothing_and_the_draft_waits_with_its_images() {
        let (app, dir) = scratch_app();
        let src = images::testing::scratch("fail");
        let files = image_files(&src, &["one.png", "two.png"]);
        let (id, _) = made(&app, json!({"kind": "linear_comment", "issue_key": "ABC-1", "body": "{{image:2}} then {{image:1}}", "images": proposed(&files)})).await.ok().unwrap();
        let d = app.db.read(|st| st.drafts[&id].clone());
        let log = fake_linear_uploads("two.png").await;
        let Err(ApiError(code, m)) = send_linear(&app, &work_account(), &d).await else { panic!("sent") };
        assert_eq!(code, StatusCode::BAD_GATEWAY);
        assert!(m.contains("image 2 (two.png) did not upload, so nothing was sent") && m.contains("403"), "{m}");
        let l = snapshot(&log);
        assert_eq!(l.uploads.len(), 2);
        assert!(l.comments.is_empty() && l.issues.is_empty(), "nothing is posted after a failed upload");
        let after = app.db.read(|st| st.drafts[&id].clone());
        assert_eq!((after.status.as_str(), after.images.len()), ("open", 2));
        assert!(after.images.iter().all(|i| i.asset_url.is_none() && std::path::Path::new(&i.path).exists()));
        let log = fake_linear_uploads("").await;
        let Ok(Json(v)) = send_linear(&app, &work_account(), &after).await else { panic!("the retry failed") };
        assert_eq!(v["comment_id"], "c1");
        let l = snapshot(&log);
        assert_eq!(l.comments[0]["body"], "![two.png](https://uploads.linear.app/ws/asset-2) then ![one.png](https://uploads.linear.app/ws/asset-1)");
        assert_eq!(l.comments[0]["issueId"], "i1");
        std::fs::remove_dir_all(&src).ok();
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_placeholder_with_no_image_stops_the_send_before_any_upload_and_replies_carry_theirs() {
        let (app, dir) = scratch_app();
        let src = images::testing::scratch("thread");
        let files = image_files(&src, &["a.png", "b.png"]);
        let body = json!({"kind": "linear_comment", "issue_key": "ABC-1", "body": "head", "replies": ["see {{image:2}}"], "images": proposed(&files)});
        let (id, _) = made(&app, body).await.ok().unwrap();
        let d = app.db.read(|st| st.drafts[&id].clone());
        assert_eq!(d.body, "head\n\n{{image:1}}", "image 2 is named by a reply, so only image 1 is placed");
        let patch = serde_json::from_value(json!({"body": "head {{image:1}} {{image:3}}"})).unwrap();
        let _ = patch_draft(Ax(app.clone()), Path(id.clone()), Json(patch)).await.ok().unwrap();
        let edited = app.db.read(|st| st.drafts[&id].clone());
        let log = fake_linear_uploads("").await;
        let Err(ApiError(code, m)) = send_linear(&app, &work_account(), &edited).await else { panic!("sent") };
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(m.contains("{{image:3}}") && m.contains("2 images") && m.contains("Nothing was sent"), "{m}");
        assert!(log.lock().unwrap().uploads.is_empty());
        let patch = serde_json::from_value(json!({"body": "head only"})).unwrap();
        let _ = patch_draft(Ax(app.clone()), Path(id.clone()), Json(patch)).await.ok().unwrap();
        let edited = app.db.read(|st| st.drafts[&id].clone());
        let Ok(_) = send_linear(&app, &work_account(), &edited).await else { panic!("send failed") };
        let l = snapshot(&log);
        assert_eq!(l.comments.len(), 2);
        assert_eq!(l.comments[0]["body"], "head only\n\n![a.png](https://uploads.linear.app/ws/asset-1)", "an image whose placeholder the owner removed still goes, at the end");
        assert_eq!(l.comments[1]["body"], "see ![b.png](https://uploads.linear.app/ws/asset-2)");
        assert_eq!(l.comments[1]["parentId"], "c1");
        std::fs::remove_dir_all(&src).ok();
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn images_are_refused_on_the_wrong_draft_or_file_and_a_refusal_keeps_nothing() {
        let (app, dir) = scratch_app();
        let src = images::testing::scratch("refuse");
        let files = image_files(&src, &["a.png", "b.png"]);
        let pdf = src.join("c.png");
        std::fs::write(&pdf, b"%PDF-1.4").unwrap();
        let refused = |r: Result<(String, Value), ApiError>| match r { Err(ApiError(c, m)) => (c, m), Ok(_) => panic!("accepted") };
        let (c, m) = refused(made(&app, json!({"kind": "linear_edit", "issue_key": "ABC-1", "title": "t", "images": proposed(&files)})).await);
        assert_eq!(c, StatusCode::BAD_REQUEST);
        assert!(m.contains("only a comment or issue draft takes images"), "{m}");
        let (_, m) = refused(made(&app, json!({"kind": "linear_comment", "issue_key": "ABC-1", "body": "{{image:3}}", "images": proposed(&files)})).await);
        assert!(m.contains("{{image:3}}") && m.contains("2 images"), "{m}");
        let (_, m) = refused(made(&app, json!({"kind": "linear_comment", "issue_key": "ABC-1", "body": "x", "images": proposed(&[files[0].clone(), pdf])})).await);
        assert!(m.starts_with("image 2:") && m.contains("not a PNG"), "{m}");
        let (_, m) = refused(made(&app, json!({"kind": "linear_comment", "issue_key": "ABC-1", "body": "x", "images": [{"path": "a.png"}]})).await);
        assert!(m.contains("not an absolute path"), "{m}");
        assert_eq!(app.db.read(|st| st.drafts.len()), 0);
        assert!(!app.db.dir().join("draft-images").exists(), "a refused draft keeps no copy");
        let (id, _) = made(&app, json!({"kind": "linear_comment", "issue_key": "ABC-1", "body": " ", "images": proposed(&files[..1])})).await.ok().expect("images alone make a comment");
        assert_eq!(app.db.read(|st| st.drafts[&id].body.clone()), "{{image:1}}");
        let _ = discard_draft(Ax(app.clone()), Path(id.clone())).await.ok().unwrap();
        assert!(!images::dir_of(app.db.dir(), &id).exists(), "a discarded draft's copies go");
        std::fs::remove_dir_all(&src).ok();
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_revision_keeps_the_images_unless_it_names_new_ones_and_never_leaves_a_placeholder_without_one() {
        let (app, dir) = scratch_app();
        let src = images::testing::scratch("revise");
        let files = image_files(&src, &["a.png", "b.png", "c.png"]);
        let (id, _) = made(&app, json!({"kind": "linear_issue", "team_key": "ABC", "title": "t", "body": "## Scope\n{{image:1}}\n\n## Notes\nnone", "images": proposed(&files[..2])})).await.ok().unwrap();
        let before = app.db.read(|st| st.drafts[&id].clone());
        let rev = |b: Value| revise_draft(Ax(app.clone()), Path(id.clone()), Json(serde_json::from_value(b).unwrap()));
        let Ok(_) = rev(json!({"section": "Notes", "text": "ringing at 40 MHz"})).await else { panic!("refused") };
        let kept = app.db.read(|st| st.drafts[&id].clone());
        assert_eq!(kept.images, before.images, "a revision without images keeps them");
        assert!(kept.body.ends_with("## Notes\nringing at 40 MHz\n\n{{image:2}}"), "a revision that drops a placeholder puts it back at the end: {}", kept.body);
        let Err(ApiError(c, m)) = rev(json!({"images": proposed(&files[2..])})).await else { panic!("left a dangling placeholder") };
        assert_eq!(c, StatusCode::BAD_REQUEST);
        assert!(m.contains("{{image:2}}") && m.contains("nothing was changed"), "{m}");
        let same = app.db.read(|st| st.drafts[&id].clone());
        assert_eq!(same.images, before.images);
        assert_eq!(std::fs::read_dir(images::dir_of(app.db.dir(), &id)).unwrap().count(), 2, "the refused revision's copies are gone");
        let Ok(Json(v)) = rev(json!({"section": "Notes", "text": "see below", "images": proposed(&files[2..])})).await else { panic!("refused") };
        assert_eq!(v["images"][0]["name"], "c.png");
        let swapped = app.db.read(|st| st.drafts[&id].clone());
        assert_eq!(swapped.images.len(), 1);
        assert_eq!(swapped.images[0].name, "c.png");
        assert!(before.images.iter().all(|i| !std::path::Path::new(&i.path).exists()), "the replaced images' copies go");
        assert!(std::path::Path::new(&swapped.images[0].path).exists());
        assert_eq!(swapped.agent_body.as_deref(), Some("## Scope\n{{image:1}}\n\n## Notes\nsee below"));
        let Err(ApiError(_, m)) = rev(json!({"images": []})).await else { panic!("removing every image left a placeholder in the text") };
        assert!(m.contains("{{image:1}}") && m.contains("no images"), "{m}");
        std::fs::remove_dir_all(&src).ok();
        std::fs::remove_dir_all(dir).ok();
    }
}
