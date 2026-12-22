use crate::connectors::{http, Account};
use crate::store::TimeTarget;
use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;

const API: &str = "https://api.clockify.me/api/v1";
const PAGE_SIZE: usize = 200;
const TASK_FETCHES_AT_ONCE: usize = 10;
const MS_PER_HOUR: f64 = 3_600_000.0;
const WORKDAY_START_HOUR_MS: i64 = 9 * 3_600_000;

pub const ENTRIES_CAP: usize = 2000;

#[derive(Debug, Clone, Serialize)]
pub struct Workspace {
    pub connector: String,
    pub workspace_id: String,
    pub name: String,
    pub user_id: String,
    pub user: String,
    pub force_tasks: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Target {
    pub workspace_id: String,
    pub workspace_name: String,
    pub project_id: String,
    pub project_name: String,
    pub client_name: String,
    pub task_id: Option<String>,
    pub task_name: String,
}

impl Target {
    pub fn label(&self) -> String {
        let task = if self.task_name.is_empty() { "no task" } else { self.task_name.as_str() };
        let client = if self.client_name.is_empty() { self.workspace_name.as_str() } else { self.client_name.as_str() };
        format!("{client} / {} / {task}", self.project_name)
    }

    pub fn time_target(&self) -> TimeTarget {
        TimeTarget {
            workspace_id: self.workspace_id.clone(),
            project_id: self.project_id.clone(),
            task_id: self.task_id.clone(),
            label: self.label(),
        }
    }

    pub fn is(&self, workspace_id: &str, project_id: &str, task_id: Option<&str>) -> bool {
        self.workspace_id == workspace_id && self.project_id == project_id && self.task_id.as_deref() == task_id
    }
}

pub struct Entries {
    pub entries: Vec<Value>,
    pub truncated: bool,
}

fn error_text(body: &Value, raw: &str) -> String {
    body.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| raw.chars().take(300).collect())
}

async fn send(what: &str, req: reqwest::RequestBuilder) -> Result<(Value, bool)> {
    let resp = req.send().await?;
    let status = resp.status();
    let last_page = resp.headers().get("Last-Page").and_then(|v| v.to_str().ok()).map(|v| v.eq_ignore_ascii_case("true"));
    let raw = resp.text().await.unwrap_or_default();
    let body: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    if !status.is_success() {
        bail!("clockify refused {what}: HTTP {status}: {}", error_text(&body, &raw));
    }
    Ok((body, last_page.unwrap_or(false)))
}

async fn get(key: &str, url: &str) -> Result<(Value, bool)> {
    send("the read", http().get(url).header("X-Api-Key", key)).await
}

fn is_last_page(rows: usize, last_page_header: bool) -> bool {
    last_page_header || rows < PAGE_SIZE
}

async fn get_all(key: &str, url: &str) -> Result<Vec<Value>> {
    let sep = if url.contains('?') { '&' } else { '?' };
    let mut out = vec![];
    let mut page = 1;
    loop {
        let (v, last) = get(key, &format!("{url}{sep}page={page}&page-size={PAGE_SIZE}")).await?;
        let rows = v.as_array().cloned().unwrap_or_default();
        let n = rows.len();
        out.extend(rows);
        if is_last_page(n, last) {
            return Ok(out);
        }
        page += 1;
    }
}

pub async fn workspaces(conns: &[Account]) -> Result<Vec<(Account, Workspace)>> {
    let mut out = vec![];
    for c in conns {
        let (me, _) = get(&c.token, &format!("{API}/user")).await?;
        let user_id = me["id"].as_str().ok_or_else(|| anyhow!("clockify returned no user id"))?.to_string();
        let user = me["email"].as_str().or(me["name"].as_str()).unwrap_or("?").to_string();
        let (list, _) = get(&c.token, &format!("{API}/workspaces")).await?;
        for w in list.as_array().into_iter().flatten() {
            let Some(id) = w["id"].as_str() else { continue };
            out.push((
                c.clone(),
                Workspace {
                    connector: c.label.clone(),
                    workspace_id: id.to_string(),
                    name: w["name"].as_str().unwrap_or("?").to_string(),
                    user_id: user_id.clone(),
                    user: user.clone(),
                    force_tasks: w["workspaceSettings"]["forceTasks"].as_bool().unwrap_or(false),
                },
            ));
        }
    }
    Ok(out)
}

pub async fn whoami(acct: &Account) -> Result<String> {
    let ws = workspaces(std::slice::from_ref(acct)).await?;
    let user = ws.first().map(|(_, w)| w.user.clone()).unwrap_or_default();
    let names: Vec<String> = ws.iter().map(|(_, w)| w.name.clone()).collect();
    if names.is_empty() {
        bail!("that key's user belongs to no Clockify workspace");
    }
    Ok(format!("{user} @ {}", names.join(", ")))
}

fn project_targets(w: &Workspace, project: &Value, client_name: &str, tasks: &[Value]) -> Vec<Target> {
    let base = Target {
        workspace_id: w.workspace_id.clone(),
        workspace_name: w.name.clone(),
        project_id: project["id"].as_str().unwrap_or_default().to_string(),
        project_name: project["name"].as_str().unwrap_or("?").to_string(),
        client_name: client_name.to_string(),
        task_id: None,
        task_name: String::new(),
    };
    let mut out = vec![];
    if !w.force_tasks || tasks.is_empty() {
        out.push(base.clone());
    }
    for t in tasks.iter().filter(|t| t["status"].as_str() != Some("DONE")) {
        let Some(id) = t["id"].as_str() else { continue };
        out.push(Target { task_id: Some(id.to_string()), task_name: t["name"].as_str().unwrap_or("?").to_string(), ..base.clone() });
    }
    out
}

async fn client_names(key: &str, workspace_id: &str) -> HashMap<String, String> {
    let url = format!("{API}/workspaces/{workspace_id}/clients?archived=false");
    get_all(key, &url)
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|c| Some((c["id"].as_str()?.to_string(), c["name"].as_str()?.to_string())))
        .collect()
}

async fn project_tasks(key: &str, workspace_id: &str, projects: &[Value]) -> Result<HashMap<String, Vec<Value>>> {
    let mut out = HashMap::new();
    let ids: Vec<String> = projects.iter().filter_map(|p| p["id"].as_str().map(str::to_string)).collect();
    for chunk in ids.chunks(TASK_FETCHES_AT_ONCE) {
        let mut set = tokio::task::JoinSet::new();
        for id in chunk {
            let (key, url, id) = (key.to_string(), format!("{API}/workspaces/{workspace_id}/projects/{id}/tasks?is-active=true"), id.clone());
            set.spawn(async move { (id, get_all(&key, &url).await) });
        }
        while let Some(done) = set.join_next().await {
            let (id, tasks) = done?;
            out.insert(id, tasks?);
        }
    }
    Ok(out)
}

pub async fn targets(conns: &[Account]) -> Result<Vec<Target>> {
    let mut out = vec![];
    for (c, w) in workspaces(conns).await? {
        let projects = get_all(&c.token, &format!("{API}/workspaces/{}/projects?archived=false&hydrated=true", w.workspace_id)).await?;
        let needs_clients = projects.iter().any(|p| p["clientName"].as_str().is_none_or(str::is_empty) && p["clientId"].as_str().is_some_and(|c| !c.is_empty()));
        let clients = if needs_clients { client_names(&c.token, &w.workspace_id).await } else { HashMap::new() };
        let tasks = project_tasks(&c.token, &w.workspace_id, &projects).await?;
        for p in &projects {
            let client = p["clientName"]
                .as_str()
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .or_else(|| p["clientId"].as_str().and_then(|id| clients.get(id).cloned()))
                .unwrap_or_default();
            let id = p["id"].as_str().unwrap_or_default();
            out.extend(project_targets(&w, p, &client, tasks.get(id).map(Vec::as_slice).unwrap_or_default()));
        }
    }
    Ok(out)
}

fn parse_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|t| t.timestamp_millis())
}

fn stamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms - ms.rem_euclid(1000))
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn round_hours(ms: i64) -> f64 {
    (ms as f64 / MS_PER_HOUR * 100.0).round() / 100.0
}

fn hours_ms(hours: f64) -> i64 {
    ((hours * 100.0).round() / 100.0 * MS_PER_HOUR).round() as i64
}

fn local_date(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().map(|t| t.date_naive().to_string()).unwrap_or_default()
}

fn local_midnight_ms(date: &str) -> Result<i64> {
    use chrono::TimeZone;
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| anyhow!("{date} is not a YYYY-MM-DD date"))?;
    let midnight = d.and_hms_opt(0, 0, 0).ok_or_else(|| anyhow!("no midnight on {date}"))?;
    chrono::Local
        .from_local_datetime(&midnight)
        .earliest()
        .map(|t| t.timestamp_millis())
        .ok_or_else(|| anyhow!("no local midnight on {date}"))
}

pub fn day_bounds_ms(date: &str) -> Result<(i64, i64)> {
    let start = local_midnight_ms(date)?;
    let next = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")? + chrono::Days::new(1);
    Ok((start, local_midnight_ms(&next.to_string())?))
}

fn entry_row(e: &Value, w: &Workspace, now: i64) -> Value {
    let start = e["timeInterval"]["start"].as_str().and_then(parse_ms);
    let end = e["timeInterval"]["end"].as_str().and_then(parse_ms);
    let running = start.is_some() && end.is_none();
    let ms = match (start, end) {
        (Some(s), Some(t)) => t - s,
        (Some(s), None) => now - s,
        _ => 0,
    };
    json!({
        "id": e["id"], "is_running": running,
        "workspace_id": w.workspace_id, "workspace": w.name,
        "project_id": e["projectId"], "project": e["project"]["name"].as_str().unwrap_or_default(),
        "client": e["project"]["clientName"].as_str().unwrap_or_default(),
        "task_id": e["taskId"], "task": e["task"]["name"].as_str().unwrap_or_default(),
        "notes": e["description"].as_str().unwrap_or_default(),
        "billable": e["billable"],
        "date": start.map(local_date).unwrap_or_default(),
        "start": e["timeInterval"]["start"], "end": e["timeInterval"]["end"],
        "hours": round_hours(ms.max(0)),
    })
}

fn entry_page(v: &Value, w: &Workspace, now: i64, last_page_header: bool, page: u64) -> (Vec<Value>, Option<u64>) {
    let rows: Vec<Value> = v.as_array().into_iter().flatten().map(|e| entry_row(e, w, now)).collect();
    let next = if is_last_page(rows.len(), last_page_header) { None } else { Some(page + 1) };
    (rows, next)
}

pub async fn entries_between(conns: &[Account], from: &str, to: &str) -> Result<Entries> {
    let (start, _) = day_bounds_ms(from)?;
    let (_, end) = day_bounds_ms(to)?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut out = vec![];
    let mut truncated = false;
    for (c, w) in workspaces(conns).await? {
        let base = format!(
            "{API}/workspaces/{}/user/{}/time-entries?start={}&end={}&hydrated=true",
            w.workspace_id,
            w.user_id,
            stamp(start),
            stamp(end)
        );
        let (rows, cut) = crate::connectors::take_capped(ENTRIES_CAP, |page: Option<u64>| {
            let (key, base, w) = (c.token.clone(), base.clone(), w.clone());
            async move {
                let page = page.unwrap_or(1);
                let (v, last) = get(&key, &format!("{base}&page={page}&page-size={PAGE_SIZE}")).await?;
                Ok(entry_page(&v, &w, now, last, page))
            }
        })
        .await?;
        out.extend(rows);
        truncated |= cut;
    }
    Ok(Entries { entries: out, truncated })
}

pub async fn recent_entries(conns: &[Account], days: i64) -> Result<Entries> {
    let today = chrono::Local::now().date_naive();
    let from = today - chrono::Duration::days(days);
    entries_between(conns, &from.to_string(), &today.to_string()).await
}

async fn key_for(conns: &[Account], workspace_id: &str) -> Result<String> {
    for (c, w) in workspaces(conns).await? {
        if w.workspace_id == workspace_id {
            return Ok(c.token);
        }
    }
    bail!("no connected Clockify key reaches workspace {workspace_id}")
}

pub fn description(note: &str, issue_key: Option<&str>) -> String {
    let note = note.trim();
    match issue_key.filter(|k| !k.is_empty()) {
        Some(k) if !crate::store::issue_keys_in(note).iter().any(|n| n == k) => {
            if note.is_empty() { k.to_string() } else { format!("{k}: {note}") }
        }
        _ => note.to_string(),
    }
}

pub fn entry_start_ms(first_ms: Option<i64>, day: (i64, i64), hours: f64, now: i64) -> i64 {
    let (day_start, next_midnight) = day;
    let length = hours_ms(hours);
    let latest_end = next_midnight.min(now).max(day_start);
    let start = first_ms.filter(|f| (day_start..next_midnight).contains(f)).unwrap_or(day_start + WORKDAY_START_HOUR_MS);
    let start = if start + length > latest_end { latest_end - length } else { start };
    start.max(day_start)
}

fn entry_body(target: &TimeTarget, start_ms: i64, hours: f64, description: &str) -> Value {
    let mut body = json!({
        "start": stamp(start_ms),
        "end": stamp(start_ms + hours_ms(hours)),
        "billable": true,
        "description": description,
        "projectId": target.project_id,
    });
    if let Some(t) = target.task_id.as_deref().filter(|t| !t.is_empty()) {
        body["taskId"] = json!(t);
    }
    body
}

pub async fn create_entry(conns: &[Account], target: &TimeTarget, start_ms: i64, hours: f64, description: &str) -> Result<String> {
    let key = key_for(conns, &target.workspace_id).await?;
    let (body, _) = send(
        "the entry",
        http()
            .post(format!("{API}/workspaces/{}/time-entries", target.workspace_id))
            .header("X-Api-Key", &key)
            .json(&entry_body(target, start_ms, hours, description)),
    )
    .await?;
    body["id"].as_str().map(str::to_string).ok_or_else(|| anyhow!("clockify returned no entry id"))
}

fn edited_body(current: &Value, hours: Option<f64>, notes: Option<&str>) -> Result<Value> {
    let start_s = current["timeInterval"]["start"].as_str().ok_or_else(|| anyhow!("that clockify entry has no start"))?;
    let start = parse_ms(start_s).ok_or_else(|| anyhow!("clockify sent an unreadable start {start_s:?}"))?;
    let end = match hours {
        Some(h) => Some(stamp(start + hours_ms(h))),
        None => current["timeInterval"]["end"].as_str().map(str::to_string),
    };
    let mut body = json!({
        "start": stamp(start),
        "billable": current["billable"].as_bool().unwrap_or(true),
        "description": notes.map(str::to_string).or(current["description"].as_str().map(str::to_string)).unwrap_or_default(),
    });
    if let Some(e) = end {
        body["end"] = json!(e);
    }
    for (from, to) in [("projectId", "projectId"), ("taskId", "taskId")] {
        if let Some(v) = current[from].as_str().filter(|v| !v.is_empty()) {
            body[to] = json!(v);
        }
    }
    if let Some(tags) = current["tagIds"].as_array().filter(|t| !t.is_empty()) {
        body["tagIds"] = json!(tags);
    }
    let fields: Vec<Value> = current["customFieldValues"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| Some(json!({ "customFieldId": f["customFieldId"].as_str()?, "value": f["value"] })))
        .collect();
    if !fields.is_empty() {
        body["customFields"] = json!(fields);
    }
    Ok(body)
}

pub async fn update_entry(conns: &[Account], workspace_id: &str, entry_id: &str, hours: Option<f64>, notes: Option<&str>) -> Result<()> {
    let key = key_for(conns, workspace_id).await?;
    let url = format!("{API}/workspaces/{workspace_id}/time-entries/{entry_id}");
    let (current, _) = get(&key, &url).await?;
    let body = edited_body(&current, hours, notes)?;
    send("the edit", http().put(&url).header("X-Api-Key", &key).json(&body)).await?;
    Ok(())
}

pub async fn delete_entry(conns: &[Account], workspace_id: &str, entry_id: &str) -> Result<()> {
    let key = key_for(conns, workspace_id).await?;
    send(
        "the delete",
        http().delete(format!("{API}/workspaces/{workspace_id}/time-entries/{entry_id}")).header("X-Api-Key", &key),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;

    fn ws(force_tasks: bool) -> Workspace {
        Workspace {
            connector: "c".into(),
            workspace_id: "w1".into(),
            name: "Acme".into(),
            user_id: "u1".into(),
            user: "me@example.com".into(),
            force_tasks,
        }
    }

    fn target(task: Option<&str>) -> TimeTarget {
        TimeTarget { workspace_id: "w1".into(), project_id: "p1".into(), task_id: task.map(str::to_string), label: "x".into() }
    }

    #[test]
    fn an_entry_is_billable_spans_its_hours_and_names_a_task_only_when_it_has_one() {
        let start = 1_766_332_800_000;
        let b = entry_body(&target(Some("t1")), start + 123, 1.5, "ABC-1: fixed it");
        assert_eq!(b["start"], "2025-12-21T16:00:00Z");
        assert_eq!(b["end"], "2025-12-21T17:30:00Z");
        assert_eq!(b["billable"], true);
        assert_eq!(b["projectId"], "p1");
        assert_eq!(b["taskId"], "t1");
        assert_eq!(b["description"], "ABC-1: fixed it");
        let b = entry_body(&target(None), start, 0.25, "n");
        assert!(b.get("taskId").is_none());
        assert_eq!(b["end"], "2025-12-21T16:15:00Z");
        assert!(entry_body(&target(Some("")), start, 1.0, "n").get("taskId").is_none());
    }

    #[test]
    fn the_description_carries_the_issue_key_once() {
        assert_eq!(description("fixed the widget", Some("ABC-12")), "ABC-12: fixed the widget");
        assert_eq!(description("ABC-12: fixed the widget", Some("ABC-12")), "ABC-12: fixed the widget");
        assert_eq!(description("fixed ABC-12 and more", Some("ABC-12")), "fixed ABC-12 and more");
        assert_eq!(description("ABC-1: fixed", Some("ABC-12")), "ABC-12: ABC-1: fixed");
        assert_eq!(description("  ", Some("ABC-12")), "ABC-12");
        assert_eq!(description(" plain ", None), "plain");
        assert_eq!(description("plain", Some("")), "plain");
    }

    #[test]
    fn an_entry_starts_at_the_first_session_and_never_ends_past_now_or_midnight() {
        let day = (0, 24 * HOUR);
        assert_eq!(entry_start_ms(Some(10 * HOUR), day, 2.0, 30 * HOUR), 10 * HOUR);
        assert_eq!(entry_start_ms(None, day, 2.0, 30 * HOUR), 9 * HOUR);
        assert_eq!(entry_start_ms(Some(23 * HOUR), day, 2.0, 30 * HOUR), 22 * HOUR);
        assert_eq!(entry_start_ms(Some(10 * HOUR), day, 3.0, 11 * HOUR), 8 * HOUR);
        assert_eq!(entry_start_ms(Some(HOUR), day, 5.0, 2 * HOUR), 0);
        assert_eq!(entry_start_ms(Some(30 * HOUR), day, 1.0, 40 * HOUR), 9 * HOUR);
        assert_eq!(entry_start_ms(Some(-HOUR), day, 1.0, 40 * HOUR), 9 * HOUR);
        assert_eq!(entry_start_ms(None, day, 20.0, 40 * HOUR), 4 * HOUR);
    }

    #[test]
    fn an_entry_reads_its_hours_from_its_interval_and_a_running_one_up_to_now() {
        let e = json!({
            "id": "e1", "description": "ABC-1: n", "projectId": "p1", "taskId": null, "billable": true,
            "project": { "name": "Proj", "clientName": "Client" },
            "timeInterval": { "start": "2025-12-21T16:00:00Z", "end": "2025-12-21T17:21:00Z", "duration": "PT1H21M" },
        });
        let r = entry_row(&e, &ws(false), 0);
        assert_eq!(r["hours"], 1.35);
        assert_eq!(r["is_running"], false);
        assert_eq!((r["project"].as_str(), r["client"].as_str(), r["task"].as_str()), (Some("Proj"), Some("Client"), Some("")));
        assert_eq!(r["workspace_id"], "w1");
        assert_eq!(r["notes"], "ABC-1: n");
        let running = json!({ "id": "e2", "timeInterval": { "start": "2025-12-21T16:00:00Z", "end": null } });
        let now = parse_ms("2025-12-21T16:30:00Z").unwrap();
        let r = entry_row(&running, &ws(false), now);
        assert_eq!((r["hours"].as_f64(), r["is_running"].as_bool()), (Some(0.5), Some(true)));
    }

    #[test]
    fn entry_pages_end_on_the_header_or_a_short_page() {
        let full: Vec<Value> = (0..PAGE_SIZE).map(|i| json!({ "id": i.to_string() })).collect();
        assert_eq!(entry_page(&json!(full), &ws(false), 0, false, 1).1, Some(2));
        assert_eq!(entry_page(&json!(full), &ws(false), 0, true, 1).1, None);
        assert_eq!(entry_page(&json!([{ "id": "x" }]), &ws(false), 0, false, 3).1, None);
        assert_eq!(entry_page(&json!([]), &ws(false), 0, false, 1).0.len(), 0);
    }

    #[test]
    fn a_project_offers_each_open_task_and_the_bare_project_unless_tasks_are_forced() {
        let p = json!({ "id": "p1", "name": "Proj" });
        let tasks = vec![json!({ "id": "t1", "name": "Dev", "status": "ACTIVE" }), json!({ "id": "t2", "name": "Old", "status": "DONE" })];
        let rows = project_targets(&ws(false), &p, "Client", &tasks);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].task_id, None);
        assert_eq!(rows[0].label(), "Client / Proj / no task");
        assert_eq!(rows[1].task_id.as_deref(), Some("t1"));
        assert_eq!(rows[1].label(), "Client / Proj / Dev");
        let forced = project_targets(&ws(true), &p, "", &tasks);
        assert_eq!(forced.len(), 1);
        assert_eq!(forced[0].label(), "Acme / Proj / Dev");
        assert_eq!(project_targets(&ws(true), &p, "", &[]).len(), 1, "a project with no task stays offered");
        assert!(rows[1].is("w1", "p1", Some("t1")) && !rows[1].is("w1", "p1", None));
        assert_eq!(rows[1].time_target().task_id.as_deref(), Some("t1"));
    }

    #[test]
    fn an_edit_keeps_the_start_project_task_tags_and_fields_and_moves_the_end() {
        let cur = json!({
            "id": "e1", "description": "old", "billable": false, "projectId": "p1", "taskId": "t1", "tagIds": ["g1"],
            "customFieldValues": [{ "customFieldId": "f1", "value": "v", "name": "F" }],
            "timeInterval": { "start": "2025-12-21T16:00:00Z", "end": "2025-12-21T17:00:00Z" },
        });
        let b = edited_body(&cur, Some(2.5), Some("new")).unwrap();
        assert_eq!(b["start"], "2025-12-21T16:00:00Z");
        assert_eq!(b["end"], "2025-12-21T18:30:00Z");
        assert_eq!((b["description"].as_str(), b["billable"].as_bool()), (Some("new"), Some(false)));
        assert_eq!((b["projectId"].as_str(), b["taskId"].as_str()), (Some("p1"), Some("t1")));
        assert_eq!(b["tagIds"], json!(["g1"]));
        assert_eq!(b["customFields"], json!([{ "customFieldId": "f1", "value": "v" }]));
        let b = edited_body(&cur, None, None).unwrap();
        assert_eq!((b["end"].as_str(), b["description"].as_str()), (Some("2025-12-21T17:00:00Z"), Some("old")));
        let running = json!({ "timeInterval": { "start": "2025-12-21T16:00:00Z", "end": null } });
        assert!(edited_body(&running, None, Some("n")).unwrap().get("end").is_none());
        assert!(edited_body(&json!({}), Some(1.0), None).is_err());
    }

    #[test]
    fn a_day_runs_from_local_midnight_to_the_next() {
        let (a, b) = day_bounds_ms("2026-03-08").unwrap();
        assert!(b - a >= 23 * HOUR && b - a <= 25 * HOUR);
        assert_eq!(local_date(a), "2026-03-08");
        assert_eq!(local_date(b), "2026-03-09");
        assert!(day_bounds_ms("not a date").is_err());
    }
}
