pub(crate) mod hourly_log;
mod dispatch;
mod draft_recovery;
pub(crate) mod health;
mod submission_recovery;
pub(crate) use dispatch::authorize_dispatch;
use dispatch::{claim_submission, fresh_readings, latest_trigger, TriggerReading};

use crate::{
    bridge::Bridge,
    monitoring::{database, now, parse, put, setting},
};
use chrono::Duration;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tauri::Manager;

pub const PLAN_URL: &str = "https://fh.dji.com/organization/b9fb201d-b230-433d-a1d5-e47736ca06f0/project/c7ea6bbc-110d-4dc9-ac75-4653ebbbca49#/plan";
// When this client process started, in Unix milliseconds. A countdown armed
// before it cannot have been kept by a running scheduler.
static STARTED_AT: std::sync::LazyLock<i64> =
    std::sync::LazyLock::new(|| chrono::Utc::now().timestamp_millis());
#[derive(Default)]
pub struct Flight {
    busy: Arc<AtomicBool>,
    cadence: Mutex<submission_recovery::Cadence>,
    scheduler_at: std::sync::atomic::AtomicI64,
    evaluation_deferred: AtomicBool,
    status_checks: Mutex<std::collections::HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    pub(crate) gate: Mutex<()>,
}
#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DraftPhase {
    #[default]
    Unknown,
    New,
    LegacyEntryUnopened,
    Requested,
    FormEntered,
    ReviewRequired,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    id: String,
    observed_at: String,
    #[serde(default)]
    source_hour: Option<String>,
    potassium: Option<f64>,
    #[serde(default)]
    pm25: Option<f64>,
    #[serde(default)]
    route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    draft_route_id: Option<String>,
    name: String,
    status: String,
    error: Option<String>,
    preview: bool,
    #[serde(default)]
    source: String,
    #[serde(default)]
    manual_confirmation: Option<bool>,
    #[serde(default)]
    draft_phase: DraftPhase,
    #[serde(default)]
    workspace_delayed: bool,
    #[serde(default)]
    launch_at: Option<i64>,
    // Automatic attempts for one source hour keep their own receipt. The count
    // is persisted on the event so a client restart cannot refund attempts and
    // the operator can see why the same hour stopped retrying.
    #[serde(default)]
    pub(crate) attempt: u32,
    #[serde(default)]
    pub(crate) retry_at: Option<i64>,
    // The failed receipt this attempt superseded; released when this attempt
    // actually starts, so the operator cannot retry the same failure again.
    #[serde(default)]
    retried_event_id: Option<String>,
    #[serde(default)]
    status_check_error: Option<String>,
    #[serde(default)]
    status_checked_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    draft_absent_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    draft_wait_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submission_check: Option<submission_recovery::Check>,
    #[serde(default)]
    weather_override_confirmed_at: Option<i64>,
    #[serde(default)]
    weather_checks: Vec<WeatherCheck>,
    #[serde(default)]
    resolved_at: Option<i64>,
    #[serde(default)]
    flight_time: Option<FlightTime>,
    #[serde(default)]
    flight_time_checked_at: Option<i64>,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FlightTime {
    start_time: i64,
    end_time: i64,
    duration_ms: i64,
    source: String,
    precision: String,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WeatherCheck {
    checked_at: i64,
    stage: String,
    weather: crate::weather::View,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    event: Option<Event>,
    threshold: f64,
    delay_minutes: u32,
    records: Vec<Event>,
    tasks_cleared_at: Option<i64>,
    routes: Vec<FlightRoute>,
    selected_route: Option<String>,
    routes_synced_at: Option<i64>,
    // The client shows how much automatic recovery is left; it must not
    // hard-code a limit that the scheduler owns.
    attempt_limit: u32,
    manual_hour_submitted: bool,
    waiting_hour: Option<String>,
    next_draft_check_at: Option<i64>,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct FlightRoute {
    pub route_id: String,
    pub name: String,
    #[serde(default)]
    pub update_time: i64,
    #[serde(default)]
    pub folder_path: Vec<RouteFolder>,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct RouteFolder { pub id: String, pub name: String }
impl FlightRoute {
    fn selection(&self) -> String {
        self.folder_path.iter().map(|f| f.name.as_str()).chain(std::iter::once(self.name.as_str())).collect::<Vec<_>>().join(" / ")
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutesView {
    pub routes: Vec<FlightRoute>,
    pub selected: Option<String>,
    pub synced_at: Option<i64>,
}
fn route_name(value: &str) -> String { value.split_whitespace().collect::<String>().trim().to_string() }
fn read_routes(db: &Connection) -> Result<Vec<FlightRoute>, String> {
    setting(db, "flight_routes")?.map(|raw| serde_json::from_str(&raw).map_err(|e| format!("航线列表读取失败：{e}"))).transpose().map(|v| v.unwrap_or_default())
}
fn selected_route(db: &Connection) -> Result<Option<String>, String> {
    let Some(stored) = setting(db, "flight_route")?.filter(|v| !route_name(v).is_empty()) else {
        return Ok(None);
    };
    let routes = read_routes(db)?;
    // An ambiguous saved name is not a valid selection, but the catalog must
    // remain readable so the operator can choose another route or sync again.
    Ok(exact_route_match(&routes, &stored).unwrap_or(None))
}
fn exact_route_match(routes: &[FlightRoute], requested: &str) -> Result<Option<String>, String> {
    let exact: Vec<_> = routes.iter()
        .filter(|route| route_name(&route.selection()) == route_name(requested) || route_name(&route.name) == route_name(requested))
        .cloned().collect();
    best_route_match(&exact, requested)
}
fn route_view(db: &Connection) -> Result<RoutesView, String> {
    Ok(RoutesView { routes: read_routes(db)?, selected: selected_route(db)?, synced_at: setting(db, "flight_routes_synced_at")?.and_then(|v| v.parse().ok()) })
}
// Route sync and wind rules must not turn a deleted route into a similarly
// named route. Only the platform's copy suffix can extend the configured name.
fn route_copy_suffix(mut suffix: &str) -> bool {
    while !suffix.is_empty() {
        let Some(rest) = suffix.strip_prefix("-副本") else { return false; };
        suffix = rest;
        for (open, close) in [('(', ')'), ('（', '）')] {
            if let Some(number) = rest.strip_prefix(open) {
                let Some((digits, tail)) = number.split_once(close) else { return false; };
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) { return false; }
                suffix = tail;
            }
        }
    }
    true
}
fn best_route_match(routes: &[FlightRoute], requested: &str) -> Result<Option<String>, String> {
    let wanted = route_name(requested);
    if wanted.is_empty() { return Ok(None); }
    let mut candidates: Vec<_> = routes.iter().filter_map(|route| {
        let name = if requested.contains(" / ") { route_name(&route.selection()) } else { route_name(&route.name) };
        (!name.is_empty() && name.strip_prefix(&wanted).or_else(|| wanted.strip_prefix(&name)).is_some_and(route_copy_suffix))
            .then(|| (name.chars().count().abs_diff(wanted.chars().count()), route))
    }).collect();
    candidates.sort_by_key(|(distance, _)| *distance);
    let Some((distance, route)) = candidates.first() else { return Ok(None); };
    if candidates.get(1).is_some_and(|(next, _)| next == distance) {
        return Err(format!("航线“{requested}”有多个差异相同的匹配，请重新选择唯一航线。"));
    }
    Ok(Some(route.selection()))
}
fn direction_in_rule(direction: f64, start: f64, end: f64) -> bool {
    if start < end {
        direction >= start && direction < end
    } else {
        direction >= start || direction < end
    }
}
fn configured_route(
    settings: &crate::settings::Settings,
    routes: &[FlightRoute],
    default_route: Option<String>,
    wind_direction: Option<f64>,
) -> Result<String, String> {
    let default_route = default_route
        .as_deref().map(|selected| exact_route_match(routes, selected))
        .transpose()?.flatten();
    if settings.wind_route_rules.is_empty() {
        return default_route.ok_or_else(|| "请先在监测设置中同步并选择有效的默认航线。".into());
    }
    let Some(direction) = wind_direction
        .filter(|value| value.is_finite() && (0.0..360.0).contains(value)) else {
        return default_route
            .ok_or_else(|| "缺少有效预报风向，请先同步并选择有效的默认航线。".to_string());
    };
    let rule = settings
        .wind_route_rules
        .iter()
        .find(|rule| direction_in_rule(direction, rule.start_degrees, rule.end_degrees));
    let Some(rule) = rule else {
        return default_route
            .ok_or_else(|| format!("当前风向 {:.0}° 未匹配到航线规则，请先同步并选择有效的默认航线。", direction));
    };
    best_route_match(routes, &rule.route)?
        .ok_or_else(|| format!("风向 {:.0}° 对应的航线“{}”不在已同步航线列表中，请重新同步。", direction, rule.route))
}
fn route_configuration_ready(db: &Connection) -> Result<(), String> {
    if selected_route(db)?.is_none() {
        return Err("请先在监测设置中同步并选择有效的默认航线。".into());
    }
    Ok(())
}
fn preparation_route(db: &Connection, event: &Event, wind_direction: Option<f64>) -> Result<FlightRoute, String> {
    let routes = read_routes(db)?;
    let selected = selected_route(db)?.ok_or("请先在监测设置中同步并选择有效的默认航线。")?;
    let original = event.route.as_ref().filter(|_| matches!(event.draft_phase, DraftPhase::Requested | DraftPhase::FormEntered | DraftPhase::LegacyEntryUnopened));
    let selection = match original {
        Some(route) => route.clone(),
        None => configured_route(&crate::settings::read(db)?, &routes, Some(selected), wind_direction)?,
    };
    let mut matches = routes.into_iter().filter(|route| route.selection() == selection && !route.folder_path.is_empty()
        && (original.is_none() || event.draft_route_id.as_ref().is_none_or(|id| &route.route_id == id)));
    let route = matches.next().ok_or("航线缺少文件夹信息或已变化，请重新同步航线")?;
    if matches.next().is_some() { return Err("原计划的航线名称有多个匹配，请重新核对航线。".into()); }
    Ok(route)
}
fn current(db: &Connection) -> Result<Option<Event>, String> {
    setting(db, "flight_event")?
        .map(|s| serde_json::from_str(&s).map_err(|e| format!("计划状态损坏：{e}")))
        .transpose()
}
pub(crate) fn draft_workspace_releasable(db: &Connection, id: &str) -> Result<bool, String> {
    if let Some(event) = current(db)?.filter(|event| event.id == id) {
        return Ok(event.resolved_at.is_some() || matches!(event.status.as_str(),
            "submitted" | "flying" | "paused" | "completed" | "canceled" | "dismissed" | "restricted"
        ) || (event.status == "not_flown" && !trackable(&event)));
    }
    // An unrecognised draft may belong to another installation. A stored archive
    // identifies an event explicitly closed or replaced on this client.
    Ok(setting(db, &format!("flight_history:{id}"))?.is_some())
}
fn save(db: &Connection, event: &Event) -> Result<(), String> {
    hourly_log::store(db, "flight_event", event)
}
fn delay(db: &Connection) -> Result<u32, String> {
    Ok(crate::settings::read(db)?.takeoff_delay_minutes)
}
fn needs_confirmation(event: &Event) -> bool {
    event.preview || event.source == "preview" || event.manual_confirmation == Some(true)
}
pub(crate) fn require_clearable(db: &Connection) -> Result<(), String> {
    if current(db)?.is_some_and(|event| {
        !matches!(event.status.as_str(), "failed" | "completed" | "canceled" | "dismissed" | "restricted" | "not_flown")
            || trackable(&event)
    }) {
        return Err("仍有待执行、执飞中或结果待核查的巡查任务，请先在司空核实并结束处理后再清空数据。".into());
    }
    Ok(())
}
fn terminal(event: &Event) -> bool {
    matches!(
        event.status.as_str(),
        "dismissed" | "canceled" | "completed" | "restricted" | "not_flown"
    )
}
fn trackable(event: &Event) -> bool {
    !event.preview
        && event.source != "preview"
        && matches!(
            event.status.as_str(),
            "review_pending" | "ready" | "submitted" | "uncertain" | "flying" | "paused" | "flight_error"
        )
        || (!event.preview
            && event.source != "preview"
            && event.status == "not_flown"
            && event
                .error
                .as_deref()
                .is_some_and(|message| {
                    message.contains("司空平台天气阻飞：") && message.ends_with("；未继续执行")
                }))
}
// All replacements archive the prior receipt in the same transaction.
fn replace_current(tx: &rusqlite::Transaction<'_>, event: &Event) -> Result<(), String> {
    if let Some(previous) = current(tx)?.filter(|old| old.id != event.id) {
        archive(tx, &previous)?;
    }
    save(tx, event)
}
impl Flight {
    pub(crate) fn monitor_view(&self, db: &Connection) -> Result<View, String> {
        let mut result = view(db)?;
        if let Some(event) = &result.event {
            if draft_recovery::eligible(db, event, now())? {
                result.next_draft_check_at = Some(self.cadence.lock().unwrap()
                    .next_draft_check(event, chrono::Utc::now().timestamp_millis()));
            }
        }
        Ok(result)
    }
}
pub fn view(db: &Connection) -> Result<View, String> {
    reconcile_restriction(db, &crate::settings::read(db)?, now())?;
    let mut stmt = db.prepare("SELECT value FROM monitor_settings AS records WHERE (key LIKE 'flight_history:%' OR key LIKE 'flight_restricted:%') AND NOT EXISTS (SELECT 1 FROM monitor_settings AS hidden WHERE hidden.key = 'flight_task_hidden:' || json_extract(records.value, '$.id')) ORDER BY json_extract(value, '$.observedAt') DESC LIMIT 30").map_err(|e| e.to_string())?;
    let raw = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let mut records = raw
        .iter()
        .map(|v| serde_json::from_str::<Event>(v).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut ids = std::collections::HashSet::new();
    records.retain(|event| ids.insert(event.id.clone()));
    let event = match current(db)? {
        Some(event) if setting(db, &format!("flight_task_hidden:{}", event.id))?.is_none() => {
            Some(event)
        }
        _ => None,
    };
    let tasks_cleared_at = setting(db, "flight_tasks_cleared_at")?
        .map(|value| value.parse::<i64>().map_err(|e| e.to_string()))
        .transpose()?;
    Ok(View {
        event,
        threshold: crate::settings::read(db)?.potassium_threshold,
        delay_minutes: delay(db)?,
        records,
        tasks_cleared_at,
        routes: read_routes(db)?,
        selected_route: selected_route(db)?,
        routes_synced_at: setting(db, "flight_routes_synced_at")?.and_then(|value| value.parse().ok()),
        attempt_limit: AUTOMATIC_ATTEMPTS,
        waiting_hour: setting(db, "flight_waiting_hour")?.filter(|hour| !hour.is_empty()),
        next_draft_check_at: None,
        manual_hour_submitted: submitted_for_hour(db, &dispatch::manual_hour(db, now())?)?,
    })
}
// Keep receipts and duplicate-flight guards intact. Failed preparation can be
// archived and released: no launch request was sent (unlike uncertain/flight_error).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearTasksResult {
    preserved_current_task: bool,
}
fn clear_tasks(db: &Connection, confirmed: bool, at: i64) -> Result<ClearTasksResult, String> {
    if !confirmed {
        return Err("请先确认清空任务列表。".into());
    }
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if let Some(mut event) = current(&tx)?.filter(|event| event.status == "failed") {
        event.resolved_at = Some(at);
        archive(&tx, &event)?;
        tx.execute("DELETE FROM monitor_settings WHERE key='flight_event'", [])
            .map_err(|e| e.to_string())?;
        // Clearing a failure must not immediately dispatch another automatic flight.
        if !event.preview
            && event.source != "preview"
            && setting(&tx, "flight_episode")?.is_none_or(|episode| episode.is_empty())
        {
            put(&tx, "flight_episode", event.source_hour.as_deref().unwrap_or(&event.observed_at))?;
        }
    }
    let preserved = current(&tx)?.filter(|event| !terminal(event));
    let preserved_id = preserved.as_ref().map(|event| event.id.as_str());
    tx.execute("INSERT OR IGNORE INTO monitor_settings(key, value) SELECT 'flight_task_hidden:' || json_extract(value, '$.id'), 'true' FROM monitor_settings WHERE (key='flight_event' OR key LIKE 'flight_history:%' OR key LIKE 'flight_restricted:%') AND (?1 IS NULL OR json_extract(value, '$.id') != ?1)", [preserved_id]).map_err(|e| e.to_string())?;
    put(&tx, "flight_tasks_cleared_at", &at.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(ClearTasksResult {
        preserved_current_task: preserved.is_some(),
    })
}
#[tauri::command]
pub fn clear_task_list(app: tauri::AppHandle, confirmed: bool) -> Result<ClearTasksResult, String> {
    let _access = crate::data_reset::access(&app)?;
    let state = app.state::<Flight>();
    let _gate = state.gate.lock().unwrap();
    clear_tasks(
        &database(&app)?,
        confirmed,
        chrono::Utc::now().timestamp_millis(),
    )
}
fn archive(db: &Connection, event: &Event) -> Result<(), String> {
    hourly_log::store(db, &format!("flight_history:{}", event.id), event)
}
pub(crate) fn reconcile_restriction(
    db: &Connection,
    settings: &crate::settings::Settings,
    at: chrono::NaiveDateTime,
) -> Result<(), String> {
    let Some(event) = current(db)?.filter(|e| e.status == "restricted") else {
        return Ok(());
    };
    if settings.no_fly_reason(at).is_some()
        || (event.source == "auto" && settings.no_fly_reason(parse(&event.observed_at)?).is_some())
    {
        return Ok(());
    }
    // A skip is historical once its restriction no longer applies. Preserve
    // the original reason and handled hour; changing settings is not a replay.
    archive(db, &event)?;
    db.execute("DELETE FROM monitor_settings WHERE key='flight_event' AND json_extract(value, '$.id')=? AND json_extract(value, '$.status')='restricted'", [&event.id]).map_err(|e| e.to_string())?;
    Ok(())
}
fn restriction_reason(
    db: &Connection,
    event: &Event,
    at: chrono::NaiveDateTime,
) -> Result<Option<String>, String> {
    let settings = crate::settings::read(db)?;
    Ok(settings.no_fly_reason(at).or(if event.source == "auto" {
        settings.no_fly_reason(parse(&event.observed_at)?)
    } else {
        None
    }))
}
fn restrict(db: &Connection, event: &mut Event, reason: String) -> Result<(), String> {
    event.status = "restricted".into();
    event.retry_at = None;
    event.error = Some(reason);
    event.launch_at = None;
    archive(db, event)?;
    if event.source == "auto" {
        put(db, "flight_episode", "")?;
    }
    save(db, event)
}
fn submission_hour(event: &Event) -> Option<&str> {
    if event.preview || event.source == "preview" { return None; }
    event.source_hour.as_deref().or_else(|| (event.source == "auto").then_some(event.observed_at.as_str()))
}
fn submitted_for_hour(db: &Connection, hour: &str) -> Result<bool, String> {
    Ok(setting(db, &format!("flight_submission:{hour}"))?.is_some())
}
fn remember_submission(db: &Connection, event: &Event) -> Result<(), String> {
    if matches!(event.status.as_str(), "submitting" | "submitted" | "uncertain" | "not_flown" | "flying" | "paused" | "completed" | "flight_error") {
        if let Some(hour) = submission_hour(event) {
            db.execute("INSERT OR IGNORE INTO monitor_settings(key,value) VALUES (?,?)", rusqlite::params![format!("flight_submission:{hour}"), event.id]).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
fn migrate_submission_hours(db: &Connection) -> Result<(), String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if setting(&tx, "flight_submissions_imported")?.is_some() { return Ok(()); }
    {
        let mut stmt = tx.prepare("SELECT value FROM monitor_settings WHERE key='flight_event' OR key GLOB 'flight_history:*'").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        for row in rows {
            let event = serde_json::from_str(&row.map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            remember_submission(&tx, &event)?;
        }
    }
    put(&tx, "flight_submissions_imported", "true")?;
    tx.commit().map_err(|e| e.to_string())
}
fn skip_superseded_hour(db: &Connection, hour: &str, reason: &str) -> Result<(), String> {
    hourly_log::decision(db, hour, "已跳过", reason.into())?;
    put(db, &format!("flight_superseded:{hour}"), "true")
}
fn auto_handled_for_hour(db: &Connection, hour: &str) -> Result<bool, String> {
    if submitted_for_hour(db, hour)? || setting(db, &format!("flight_superseded:{hour}"))?.is_some() { return Ok(true); }
    if setting(db, &format!("flight_retry_allowed:{hour}"))?.is_some() {
        return Ok(false);
    }
    if setting(db, &format!("flight_handled:{hour}"))?.is_some() {
        return Ok(true);
    }
    let current_match = current(db)?.is_some_and(|event| {
        event.source == "auto"
            && (event
                .source_hour
                .as_deref()
                .is_some_and(|source_hour| source_hour == hour)
                || (event.source_hour.is_none() && event.observed_at == hour))
    });
    if current_match {
        return Ok(true);
    }
    db.query_row(
        "SELECT 1 FROM monitor_settings WHERE key LIKE 'flight_history:%' AND json_extract(value, '$.source')='auto' AND (json_extract(value, '$.sourceHour')=?1 OR (json_extract(value, '$.sourceHour') IS NULL AND json_extract(value, '$.observedAt')=?1)) LIMIT 1",
        [hour],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(|e| e.to_string())
}
fn recover(db: &Connection) -> Result<(), String> {
    // Repair the ended-manual-task release regression: observed_at is the request
    // time, not the monitoring hour. Only repair our confirmed archived receipt.
    if current(db)?.is_none() {
        if let Some(marker) = setting(db, "flight_episode")?.filter(|s| !s.is_empty()) {
            let raw: Option<String> = db.query_row(
                "SELECT value FROM monitor_settings WHERE key LIKE 'flight_history:%' AND json_extract(value, '$.source')='manual' AND json_extract(value, '$.status')='flight_error' AND json_extract(value, '$.observedAt')=?1 AND json_extract(value, '$.error') LIKE '司空任务已结束：%' ORDER BY rowid DESC LIMIT 1",
                [&marker], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
            if let Some(raw) = raw {
                let event: Event = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                if let Some(hour) = event.source_hour.filter(|h| parse(h).is_ok() && h < &marker) {
                    put(db, "flight_episode", &hour)?;
                }
            }
        }
    }
    // Older clients released an uncertain task on explicit refresh and guarded
    // it only with flight_episode. Restore that reservation before interpreting
    // the legacy timestamp as an hourly marker.
    if current(db)?.is_none() {
        if let Some(hour) = setting(db, "flight_episode")?.filter(|s| !s.is_empty()) {
            let legacy: Option<String> = db.query_row(
                "SELECT value FROM monitor_settings WHERE key LIKE 'flight_history:%' AND json_extract(value, '$.status')='uncertain' AND json_extract(value, '$.observedAt')=?1 AND json_extract(value, '$.resolvedAt') IS NULL ORDER BY rowid DESC LIMIT 1",
                [&hour], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
            if let Some(raw) = legacy {
                let event: Event = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                save(db, &event)?;
            }
        }
    }
    if let Some(mut event) = current(db)? {
        if event.status == "flight_error" && trackable(&event) {
            // Earlier clients retained these exact FlightHub receipts as open tasks.
            let outcome = match event.error.as_deref() {
                Some("司空显示任务执行失败，请核查飞行记录。") => Some("执行失败"),
                Some("司空显示任务执行终止，请核查飞行记录。") => Some("执行终止"),
                _ => None,
            };
            if let Some(status) = outcome {
                let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
                archive_platform_outcome(&tx, &mut event, status, None)?;
                return tx.commit().map_err(|e| e.to_string());
            }
        }
        if event.retry_at.is_some() && (event.resolved_at.is_some() || terminal(&event)) {
            event.retry_at = None;
            return save(db, &event);
        }
        match event.status.as_str() {
            "countdown" => {
                event.status = "canceled".into();
                event.error = Some("客户端重启，已取消原倒计时。".into());
            }
            // The worker only returns an entry wait before it can submit.
            // Resume the same draft, including a preview's original intent.
            "preparing" if event.retry_at.is_some() || event.route.is_some() || event.draft_phase == DraftPhase::Requested => {
                if event.draft_phase == DraftPhase::Unknown {
                    // Old clients saved the route before waiting for their browser reply.
                    event.draft_phase = if event.error.as_deref() == Some(ENTRY_WAIT) {
                        DraftPhase::LegacyEntryUnopened
                    } else { DraftPhase::Requested };
                } else if event.retry_at.is_some() { return Ok(()); }
                if event.retry_at.is_none() {
                    event.retry_at = Some(chrono::Utc::now().timestamp_millis() + ENTRY_PROBE_MS);
                    event.error = Some("客户端已恢复，正在检查原巡查计划页。".into());
                }
            }
            "failed" if event.resolved_at.is_none() && event.error.as_deref().is_some_and(legacy_entry_timeout) => {
                if let Some(hour) = submission_hour(&event) {
                    if submitted_for_hour(db, hour)? { return Ok(()); }
                }
                event.status = "preparing".into();
                event.retry_at = Some(chrono::Utc::now().timestamp_millis() + ENTRY_PROBE_MS);
                event.error = Some(ENTRY_WAIT.into());
                event.draft_phase = DraftPhase::LegacyEntryUnopened;
            }
            "failed" if event.retry_at.is_some() && event.route.is_some() && event.resolved_at.is_none() => {
                event.status = "preparing".into();
                event.draft_phase = DraftPhase::Requested;
            }
            "failed" if event.resolved_at.is_none() && event.error.as_deref().is_some_and(|e| e.contains("核对面板")) => {
                // The old worker could reach the form before its review overlay failed.
                // Keep this draft's identity, including when its source hour has since changed.
                require_draft_review(&mut event, "原计划的核对面板未能完成，请在司空核查原草稿。".into());
            }
            "failed" if event.draft_phase == DraftPhase::Unknown && event.route.is_some() && event.resolved_at.is_none() => {
                require_draft_review(&mut event, "旧版客户端已开始准备计划，请在司空核查原草稿。".into());
            }
            "preparing" => {
                event.status = "failed".into();
                event.error = Some("客户端中断，未发送起飞请求；请核查原计划。".into());
            }
            "uncertain" | "submitted" if event.submission_check.is_none() => {}
            "submitting" => {
                event.status = "uncertain".into();
                event.error = Some("提交期间客户端中断，请到司空核查，勿重复起飞。".into());
            }
            _ => return Ok(()),
        }
        submission_recovery::initialize(&mut event, chrono::Utc::now().timestamp_millis());
        event.launch_at = None;
        save(db, &event)?;
    }
    Ok(())
}
// Version migrations run before the scheduler. Keep platform evidence intact:
// a prepared draft alone proves neither submission nor cancellation.
fn migrate_dispatch_format(db: &Connection) -> Result<(), String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if setting(&tx, "dispatch_format_v2")?.is_some() { return Ok(()); }
    tx.execute_batch("UPDATE monitor_settings SET value=json_remove(value, '$.requireManualConfirmation')
        WHERE key='workspace_settings' AND json_type(value,'$.requireManualConfirmation') IS NOT NULL;
        UPDATE monitor_settings SET value=json_set(value, '$.status',
            CASE WHEN json_extract(value,'$.resolvedAt') IS NULL THEN 'review_pending' ELSE 'dismissed' END,
            '$.launchAt', NULL, '$.retryAt', NULL)
        WHERE (key='flight_event' OR key GLOB 'flight_history:*' OR key GLOB 'flight_restricted:*')
            AND json_extract(value,'$.status')='ready'
            AND COALESCE(json_extract(value,'$.preview'),0)=0
            AND COALESCE(json_extract(value,'$.source'),'')!='preview';
        UPDATE hourly_dispositions SET title=replace(replace(title,
            '已过来源数据有效期，仍无人工确认回执', '来源数据已过期，计划状态待核查'),
            '待人工确认', '计划状态待核查')
        WHERE task IS NOT NULL AND (title LIKE '% · 待人工确认%' OR title LIKE '% · 已过来源数据有效期，仍无人工确认回执%');")
        .map_err(|e| e.to_string())?;
    put(&tx, "dispatch_format_v2", "true")?;
    tx.commit().map_err(|e| e.to_string())
}
pub fn initialize(app: &tauri::AppHandle) -> Result<(), String> {
    let db = database(app)?;
    migrate_submission_hours(&db)?;
    hourly_log::import_receipts(&db)?;
    migrate_dispatch_format(&db)?;
    recover(&db)?;
    reconcile_saved_draft(&db)
}
fn new_event(time: String, potassium: Option<f64>, preview: bool) -> Event {
    let suffix: String = time
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(10)
        .collect();
    Event {
        id: uuid::Uuid::new_v4().to_string(),
        observed_at: time,
        source_hour: None,
        potassium,
        pm25: None,
        route: None,
        draft_route_id: None,
        name: format!(
            "{}-{}-{}",
            if preview {
                "司空填写演练"
            } else {
                "钾离子超标巡查"
            },
            &suffix[..8],
            &suffix[8..]
        ),
        status: "preparing".into(),
        error: None,
        preview,
        source: if preview { "preview" } else { "auto" }.into(),
        launch_at: None,
        manual_confirmation: None,
        draft_phase: DraftPhase::New,
        workspace_delayed: false,
        attempt: 1,
        retry_at: None,
        retried_event_id: None,
        status_check_error: None,
        status_checked_at: None,
        draft_absent_at: None,
        draft_wait_detail: None,
        submission_check: None,
        weather_override_confirmed_at: None,
        weather_checks: Vec::new(),
        resolved_at: None,
        flight_time: None,
        flight_time_checked_at: None,
    }
}
#[cfg(test)]
fn observe(
    db: &mut Connection,
    at: chrono::NaiveDateTime,
    weather_available: bool,
) -> Result<Option<Event>, String> {
    let check = if weather_available {
        None
    } else {
        Some(tests::recorded_weather("creation", false, true))
    };
    observe_with_weather(db, at, check)
}
// Retire only the local, unsubmitted automatic draft. A platform observation
// or submission claim moves the task out of this hourly rollover path.
fn retire_older_draft(tx: &rusqlite::Transaction<'_>, latest: &TriggerReading) -> Result<(), String> {
    let Some(mut event) = current(tx)?.filter(|e| {
        e.source == "auto" && !e.preview && e.draft_phase != DraftPhase::ReviewRequired
            && matches!(e.status.as_str(), "ready" | "review_pending")
    }) else { return Ok(()); };
    let hour = event.source_hour.as_deref().unwrap_or(&event.observed_at);
    if parse(&latest.time)? <= parse(hour)? || submitted_for_hour(tx, hour)? {
        return Ok(());
    }
    let reason = format!("收到 {} 的有效数据，自动取消上一小时的本地待核查计划", latest.time);
    skip_superseded_hour(tx, hour, &reason)?;
    event.status = "canceled".into();
    event.resolved_at = Some(chrono::Utc::now().timestamp_millis());
    event.launch_at = None;
    event.retry_at = None;
    archive(tx, &event)?;
    tx.execute("DELETE FROM monitor_settings WHERE key='flight_event'", []).map_err(|e| e.to_string())?;
    if latest.exceeded && !auto_handled_for_hour(tx, &latest.time)? {
        put(tx, "flight_waiting_hour", &latest.time)?;
    }
    Ok(())
}

// Also repair a draft left by a previous client when the newer reading was
// already synchronized. Dispatch still runs through the regular scheduler.
fn reconcile_saved_draft(db: &Connection) -> Result<(), String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if let Some(reading) = latest_trigger(&tx, &crate::settings::read(&tx)?, now())? {
        retire_older_draft(&tx, &reading)?;
    }
    tx.commit().map_err(|e| e.to_string())
}
fn assessment(reading: &TriggerReading, settings: &crate::settings::Settings) -> String {
    let mut values = Vec::new();
    for (name, value, threshold) in [("K⁺", reading.k, settings.potassium_threshold), ("PM2.5", reading.pm25, settings.pm25_threshold)] {
        if let Some(value) = value {
            let comparison = if value > threshold { ">" } else { "≤" };
            values.push(format!("{name} {value} {comparison} {threshold} μg/m³"));
        }
    }
    values.join("、")
}
fn observe_with_weather(
    db: &mut Connection,
    at: chrono::NaiveDateTime,
    check: Option<WeatherCheck>,
) -> Result<Option<Event>, String> {
    let tx = db.transaction().map_err(|e| e.to_string())?;
    let settings = crate::settings::read(&tx)?;
    if setting(&tx, "enabled")?.as_deref() == Some("false") { return Ok(None); }
    let readings = fresh_readings(&tx, &settings, at)?;
    if let Some(reading) = readings.first() {
        retire_older_draft(&tx, reading)?;
    }
    let signal = dispatch::signal(&readings, &settings);
    let selected = signal.as_ref().map(|r| r.time.as_str());
    let waiting = setting(&tx, "flight_waiting_hour")?;
    if let Some(hour) = waiting.as_deref().filter(|h| !h.is_empty() && Some(*h) != selected) {
        skip_superseded_hour(&tx, hour, "等待期间触发指标已更新或来源数据已过期")?;
        put(&tx, "flight_waiting_hour", "")?;
    }
    let mut candidate = None;
    for reading in &readings {
        let key = format!("flight_assessment:{}", reading.time);
        let snapshot = serde_json::json!([reading.k.map(|v| (v, settings.potassium_threshold)), reading.pm25.map(|v| (v, settings.pm25_threshold))]).to_string();
        let changed = setting(&tx, &key)?.as_deref() != Some(&snapshot);
        if changed {
            put(&tx, &key, &snapshot)?;
            hourly_log::assessment(&tx, &reading.time, if reading.exceeded { "超标告警" } else { "未触发告警" }, assessment(reading, &settings))?;
        }
        let hour = Some(reading.time.as_str());
        if hour == selected && (changed || waiting.as_deref() == hour) {
            candidate = signal.as_ref();
        } else if changed && reading.exceeded && hour != selected && !auto_handled_for_hour(&tx, &reading.time)? {
            if selected.is_some_and(|latest| latest > reading.time.as_str()) {
                skip_superseded_hour(&tx, &reading.time, "本轮已有更新的超标小时")?;
            } else {
                // The other metric may still arrive for this unhandled hour.
                hourly_log::decision(&tx, &reading.time, "已跳过", "该指标已有更新读数".into())?;
            }
        } else if changed && !reading.exceeded && Some(&reading.time) == readings.first().map(|r| &r.time) {
            candidate = Some(reading);
        }
    }
    let Some(reading) = candidate else { tx.commit().map_err(|e| e.to_string())?; return Ok(None); };
    let (time, k, pm25) = (reading.time.clone(), reading.k, reading.pm25);
    // Failed means no launch request was sent. All sources, including manual
    // and preview attempts, release their slot on the next valid source hour.
    // Keep the original receipt and handled-hour guards in the same transaction.
    if let Some(event) = current(&tx)?.filter(|e| e.status == "failed") {
        // Manual creation timestamps include minutes/seconds; monitoring::parse
        // deliberately accepts only whole-hour observation timestamps.
        let failed_at =
            chrono::NaiveDateTime::parse_from_str(&event.observed_at, "%Y-%m-%d %H:%M:%S")
                .map_err(|_| "失败任务时间格式错误")?;
        if parse(&readings[0].time)?.and_utc().timestamp().div_euclid(3600)
            > failed_at.and_utc().timestamp().div_euclid(3600)
        {
            archive(&tx, &event)?;
            tx.execute("DELETE FROM monitor_settings WHERE key='flight_event'", [])
                .map_err(|e| e.to_string())?;
            put(&tx, "flight_episode", "")?;
        }
    }
    let potassium_exceeded = k.is_some_and(|value| value > settings.potassium_threshold);
    let pm25_exceeded = pm25.is_some_and(|value| value > settings.pm25_threshold);
    if (potassium_exceeded || pm25_exceeded) && !submitted_for_hour(&tx, &time)? {
        if let Some(reason) = settings
            .no_fly_reason(parse(&time)?)
            .or_else(|| settings.no_fly_reason(at))
        {
            let key = format!("flight_restricted:{time}");
            if setting(&tx, &key)?.is_none() {
                put(&tx, "flight_waiting_hour", "")?;
                let mut record = new_event(time.clone(), k, false);
                record.pm25 = pm25;
                if !potassium_exceeded && pm25_exceeded {
                    record.name = record.name.replace("钾离子超标", "PM2.5超标");
                }
                record.source_hour = Some(time.clone());
                record.weather_checks.extend(check.clone());
                record.status = "restricted".into();
                record.error = Some(reason);
                record.manual_confirmation = Some(false);
                hourly_log::store(&tx, &key, &record)?;
                if setting(&tx, &format!("flight_handled:{time}"))?.is_none() {
                    put(&tx, &format!("flight_handled:{time}"), &record.id)?;
                }
                let previous = current(&tx)?;
                if previous.as_ref().is_none_or(terminal) {
                    replace_current(&tx, &record)?;
                    put(&tx, "flight_episode", "")?;
                }
            }
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(None);
        }
    }
    if !potassium_exceeded && !pm25_exceeded {
        if waiting.as_deref() == Some(&time) {
            hourly_log::decision(&tx, &time, "指标已恢复，结束等待", assessment(reading, &settings))?;
        }
        put(&tx, "flight_waiting_hour", "")?;
        put(&tx, "flight_episode", "")?;
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(None);
    }
    // Legacy episode timestamps now suppress only that hour (and older data).
    // Persistent handled-hour receipts remain authoritative across restarts.
    let active = current(&tx)?.filter(|event| !terminal(event));
    let episode = setting(&tx, "flight_episode")?.filter(|hour| !hour.is_empty() && *hour >= time);
    let handled = auto_handled_for_hour(&tx, &time)?;
    if handled || active.is_some() || episode.is_some() {
        if !handled && episode.is_none() && selected == Some(time.as_str()) {
            if let Some(blocker) = active {
                let detail = format!("上一任务「{}」尚未结束", blocker.name);
                if waiting.as_deref() != Some(&time) {
                    hourly_log::decision(&tx, &time, "等待上一任务结束", detail)?;
                }
                put(&tx, "flight_waiting_hour", &time)?;
            }
        } else {
            if !handled { skip_superseded_hour(&tx, &time, "已有更新的有效小时或处置记录")?; }
            if waiting.as_deref() == Some(&time) { put(&tx, "flight_waiting_hour", "")?; }
        }
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(None);
    }
    put(&tx, "flight_waiting_hour", "")?;
    let mut event = new_event(time.clone(), k, false);
    event.pm25 = pm25;
    if !potassium_exceeded && pm25_exceeded {
        event.name = event.name.replace("钾离子超标", "PM2.5超标");
    }
    event.source_hour = Some(time.clone());
    event.manual_confirmation = Some(false);
    event.weather_checks.extend(check);
    event.status = "countdown".into();
    event.launch_at = Some(
        (at - Duration::hours(8)).and_utc().timestamp_millis() + i64::from(delay(&tx)?) * 60000,
    );
    put(&tx, "flight_episode", &time)?;
    put(&tx, &format!("flight_handled:{time}"), &event.id)?;
    tx.execute("DELETE FROM monitor_settings WHERE key=?1", [format!("flight_retry_allowed:{time}")])
        .map_err(|e| e.to_string())?;
    replace_current(&tx, &event)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(event))
}
struct Busy(Arc<AtomicBool>);
impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}
fn update_current(app: &tauri::AppHandle, event: &Event) -> Result<bool, String> {
    let state = app.state::<Flight>();
    let _gate = state.gate.lock().unwrap();
    let db = database(app)?;
    if let Some(stored) = current(&db)?.filter(|e| e.id == event.id && e.status == "preparing") {
        if stored.workspace_delayed && !event.workspace_delayed {
            let mut event = event.clone();
            event.workspace_delayed = true;
            save(&db, &event)?;
            return Ok(true);
        }
        save(&db, event)?;
        Ok(true)
    } else {
        Ok(false)
    }
}
pub(crate) fn mark_preparation_delivered(db: &Connection, id: &str) -> Result<(), String> {
    let count = db.execute(
        "UPDATE monitor_settings SET value=CASE WHEN json_extract(value,'$.draftPhase')='formEntered'
              THEN value ELSE json_set(value,'$.draftPhase','requested') END
         WHERE key='flight_event' AND json_extract(value,'$.id')=?1
           AND json_extract(value,'$.status')='preparing' AND json_extract(value,'$.resolvedAt') IS NULL",
        [id],
    ).map_err(|e| e.to_string())?;
    if count == 0 { return Err("本次准备任务已结束，已取消浏览器请求。".into()); }
    Ok(())
}
pub(crate) fn authorize_preflight(db: &Connection, id: &str, at: chrono::NaiveDateTime, queued: bool, preparing: bool) -> Result<(), String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let Some(mut event) = current(&tx)?.filter(|e| e.id == id && e.status == "preparing") else {
        return Err("本次准备任务已结束，已取消浏览器请求。".into());
    };
    let stopped = if let Some(reason) = restriction_reason(&tx, &event, at)? {
        restrict(&tx, &mut event, reason)?;
        true
    } else if queued || event.workspace_delayed || event.retry_at.is_some() || event.attempt > 1 {
        cancel_obsolete_wait(&tx, &mut event, at)?
    } else if !dispatch::source_valid(&tx, &event, at, false)? {
        stop_invalid_source(&tx, &mut event)?;
        true
    } else { false };
    if !stopped && queued && !event.workspace_delayed {
        event.workspace_delayed = true;
        save(&tx, &event)?;
    }
    if !stopped && preparing { mark_preparation_delivered(&tx, id)?; }
    tx.commit().map_err(|e| e.to_string())?;
    if stopped { return Err("本次准备任务已结束，已取消浏览器请求。".into()); }
    Ok(())
}
async fn execute(app: &tauri::AppHandle, mut event: Event) -> Result<(), String> {
    if prevent_restricted_launch(app, &mut event)? {
        return Ok(());
    }
    let resumed = event.retry_at.is_some();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let previous_weather = event.weather_checks.iter().find(|check| check.stage == "preflight")
        .filter(|check| resumed && (0..120_000).contains(&(now_ms - check.checked_at)));
    let retained_route = event.route.is_some() && matches!(event.draft_phase, DraftPhase::Requested | DraftPhase::FormEntered | DraftPhase::LegacyEntryUnopened);
    let wind_direction = if retained_route {
        // This event already owns its route. Navigating to the weather view
        // would wait behind the very draft that needs this preparation to finish.
        None
    } else if let Some(check) = previous_weather {
        check.weather.forecast_direction(now_ms / 1000)
    } else if app.state::<Bridge>().owns_draft(&event.id) {
        // Upgraded events may have an owned page but no stored route. Use the
        // existing weather snapshot and configured default just as for missing weather.
        crate::weather::view(app).forecast_direction(now_ms / 1000)
    } else {
        let (weather, direction) = crate::weather::fetch_for_flight(app, &event.id).await;
        event.weather_checks.retain(|check| check.stage != "preflight");
        event.weather_checks.push(WeatherCheck {
            checked_at: chrono::Utc::now().timestamp_millis(), stage: "preflight".into(), weather,
        });
        direction
    };
    if !update_current(app, &event)? || prevent_restricted_launch(app, &mut event)? {
        return Ok(());
    }
    let route_detail = match preparation_route(&database(app)?, &event, wind_direction) {
        Ok(route) => route,
        Err(error) => {
            if resumed {
                return defer_preparation(app, &mut event, error, TRANSIENT_RETRY_MS);
            }
            fail(app, &mut event, error.clone(), false)?;
            return Err(error);
        }
    };
    event.route = Some(route_detail.selection());
    event.draft_route_id = Some(route_detail.route_id.clone());
    if !update_current(app, &event)? { return Ok(()); }
    let auto_submit = !needs_confirmation(&event);
    let result = app.state::<Bridge>()
        .prepare_flight(&event.id, &event.name, &route_detail, auto_submit, event.draft_phase)
        .await;
    // The bridge persists the handoff only when returning a job to the browser.
    // A dropped response must preserve its claim; an undelivered job may still open its first draft.
    let Some(saved) = current(&database(app)?)?.filter(|e| e.id == event.id && e.status == "preparing") else { return Ok(()); };
    event.draft_phase = saved.draft_phase;
    event.workspace_delayed = saved.workspace_delayed;
    let ready = apply_preparation_receipt(&mut event, result, chrono::Utc::now().timestamp_millis());
    if !update_current(app, &event)? || !ready { return Ok(()); }
    if !auto_submit {
        event.manual_confirmation = Some(true);
        event.status = if event.preview { "ready" } else { "review_pending" }.into();
        update_current(app, &event)?;
        return Ok(());
    }
    // Keep the task cancelable throughout the review interval. The browser
    // panel starts its countdown when the verified preparation returns.
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    if prevent_restricted_launch(app, &mut event)? {
        return Ok(());
    }
    // Nothing has been clicked yet, so a readiness loss still ends this attempt
    // before any launch request exists.
    if let Err(error) = crate::readiness::require_flight(app) {
        return defer_preparation(app, &mut event, error, TRANSIENT_RETRY_MS);
    }
    let submit_before;
    // FlightHub decides whether to allow takeoff when the request is submitted.
    // Cancel can win while preparation awaits Chrome. The short gate is held only
    // across the persisted claim, never across browser I/O.
    {
        let state = app.state::<Flight>();
        let _gate = state.gate.lock().unwrap();
        let db = database(app)?;
        event.workspace_delayed |= resumed;
        let Some(deadline) = claim_submission(&db, &mut event, now())? else { return Ok(()); };
        submit_before = deadline;
    }
    let result = app
        .state::<Bridge>()
        .submit_flight(&event.id, &event.name, &route_detail, submit_before)
        .await;
    let state = app.state::<Flight>();
    let _gate = state.gate.lock().unwrap();
    apply_submission_result(&database(app)?, &event.id, &event.name, result)
}
fn apply_submission_result(
    db: &Connection,
    id: &str,
    name: &str,
    result: Result<serde_json::Value, String>,
) -> Result<(), String> {
    let Some(mut event) = current(db)? else {
        return Ok(());
    };
    if event.id != id || event.name != name || event.status != "submitting" {
        return Ok(());
    }
    if let Ok(data) = &result {
        if data["name"] == name && data["clicked"] == true && data["status"] == "submitted" {
            submission_recovery::evidence(&mut event, data, chrono::Utc::now().timestamp_millis());
        }
    }
    // On an ambiguous timeout the renderer may still be running. Its absolute
    // deadline remains in effect across disconnects and restarts.
    match result {
        Ok(data) if data["eventId"] == id && data["submitted"] == false
            && draft_recovery::no_click_evidence(&data)
            && ((data["status"] == "not_dispatched" && (data.get("name").is_none() || data["name"] == name))
                || (data["status"] == "not_clicked" && data["name"] == name)) => {
            put(db, "flight_click_until", "0")?;
            // A missing receipt or an error string must never authorize cleanup.
            if let Some(check) = &mut event.submission_check {
                check.stopped(data["status"].as_str().unwrap_or_default());
            }
            require_draft_review(&mut event, data["detail"].as_str().unwrap_or("提交请求未派发，请核查原草稿。").to_owned());
        }
        Ok(data)
            if data["status"] == "submitted"
                && data["submitted"] == true
                && data["name"] == event.name =>
        {
            put(db, "flight_click_until", "0")?;
            event.status = "submitted".into();
            event.error = None;
        }
        Ok(_) => {
            event.status = "uncertain".into();
            event.error = Some("未获得可核对的提交回执，请到司空核查；不会自动重试。".into());
        }
        // Persist the definitive first receipt before the draft can disappear.
        Err(error) if is_confirmed_weather_block(&error) => {
            return record_weather_block(db, &mut event, &error)
        }
        Err(error) if error == "用户已取消本次作业" => {
            event.status = "canceled".into();
            event.error = None;
        }
        Err(error) => {
            event.status = "uncertain".into();
            event.error = Some(format!("{error} 请到司空核查；不会自动重试。"));
        }
    }
    submission_recovery::initialize(&mut event, chrono::Utc::now().timestamp_millis());
    save(db, &event)
}
fn prevent_restricted_launch(app: &tauri::AppHandle, event: &mut Event) -> Result<bool, String> {
    let state = app.state::<Flight>();
    let _gate = state.gate.lock().unwrap();
    let db = database(app)?;
    if let Some(reason) = restriction_reason(&db, event, now())? {
        if current(&db)?.is_some_and(|e| e.id == event.id && !terminal(&e)) {
            restrict(&db, event, reason)?;
        }
        return Ok(true);
    }
    Ok(false)
}
pub async fn after_sync(app: &tauri::AppHandle) -> Result<(), String> {
    let _access = crate::data_reset::access(&app)?;
    if let Err(error) = crate::readiness::require_flight(app) {
        let state = app.state::<Flight>();
        let _gate = state.gate.lock().unwrap();
        let db = database(app)?;
        state.evaluation_deferred.store(true, Ordering::Relaxed);
        reconcile_saved_draft(&db)?;
        let settings = crate::settings::read(&db)?;
        let readings = fresh_readings(&db, &settings, now())?;
        if let Some(reading) = dispatch::signal(&readings, &settings).as_ref().or_else(|| readings.first()) {
            hourly_log::decision(&db, &reading.time, "运行条件未就绪，本轮跳过评估", error.clone())?;
        }
        crate::runtime_log::record(
            app,
            "warning",
            "flight",
            "flight.evaluate_skipped",
            "同步后未评估巡查：运行条件未就绪",
            serde_json::json!({"reason":error}),
        );
        return Ok(());
    }
    let state = app.state::<Flight>();
    let _gate = state.gate.lock().unwrap();
    let mut db = database(app)?;
    let event = evaluate_pending(&mut db, &state.evaluation_deferred, now())?;
    let waiting_hour = setting(&db, "flight_waiting_hour")?.filter(|hour| !hour.is_empty());
    let blocker = if waiting_hour.is_some() { current(&db)?.filter(|e| !terminal(e)) } else { None };
    crate::runtime_log::record(
        app,
        "info",
        "flight",
        "flight.evaluated",
        if event.is_some() {
            "巡查触发评估产生任务"
        } else if blocker.is_some() {
            "超标巡查正在等待上一任务结束"
        } else {
            "巡查触发评估完成，本轮未产生新任务"
        },
        serde_json::json!({
            "event": event.as_ref().map(|e| serde_json::json!({"id":e.id,"name":e.name,"status":e.status,"observedAt":e.observed_at,"sourceHour":e.source_hour,"potassium":e.potassium,"pm25":e.pm25,"route":e.route,"error":e.error})),
            "waitingHour": waiting_hour,
            "blockingEvent": blocker.map(|e| serde_json::json!({
                "id": e.id, "name": e.name, "status": e.status, "draftPhase": e.draft_phase,
                "error": e.error, "statusCheckError": e.status_check_error,
            })),
        }),
    );
    Ok(())
}
fn claim_due(db: &Connection, at: i64, started_at: i64) -> Result<Option<Event>, String> {
    let Some(mut event) = current(db)? else {
        return Ok(None);
    };
    if event.status == "preparing" && event.retry_at.is_some() {
        return claim_waiting_preparation(db, event, at);
    }
    if event.status != "countdown" {
        // An automatic attempt that failed before any launch request can be
        // retried for the same source hour. Nothing here can submit a flight:
        // the retry only re-prepares a draft and passes the same readiness,
        // no-fly and data-freshness gates the first attempt had to pass.
        return claim_retry(db, event, at);
    }
    // A deadline armed before this process started was never kept by a running
    // scheduler: the client was stopped, updated or suspended during the
    // countdown. Submit only after a fresh preparation instead of taking off
    // from a timer nobody was watching, and never silently lose the hour.
    // Only automatic tasks are affected: a manual task is never armed by this
    // process alone, so its countdown may legitimately predate the start.
    if event.launch_at.is_some_and(|deadline| deadline < started_at) {
        if event.source == "auto" && !event.preview && automatic_retry_allowed(&event) {
            event.launch_at = None;
            event.retry_at = Some(at);
            event.error = Some("客户端在起飞倒计时期间关闭或更新，已改为重新核对后执行。".into());
            event.status = "failed".into();
            eprintln!(
                "Flight countdown interrupted during restart: {} ({}/{})",
                event.name, event.attempt, AUTOMATIC_ATTEMPTS
            );
            return claim_retry(db, event, at);
        }
        return Ok(None);
    }
    let local = chrono::DateTime::from_timestamp_millis(at)
        .ok_or("起飞检查时间无效。")?
        .naive_utc()
        + Duration::hours(8);
    if let Some(reason) = restriction_reason(db, &event, local)? {
        restrict(db, &mut event, reason)?;
        return Ok(None);
    }
    if !dispatch::source_valid(db, &event, local, false)? {
        stop_invalid_source(db, &mut event)?;
        return Ok(None);
    }
    // New automatic tasks use the delay captured when the event was created.
    if !needs_confirmation(&event) && event.launch_at.is_none_or(|deadline| deadline > at) {
        return Ok(None);
    }
    event.status = "preparing".into();
    event.launch_at = None;
    event.retry_at = None;
    // A retry supersedes the archived receipt that scheduled it, so the
    // operator's "retry the failed task" action ends with this attempt.
    event.retried_event_id = None;
    save(db, &event)?;
    Ok(Some(event))
}
const ENTRY_PROBE_MS: i64 = 5000;
const ENTRY_WAIT: &str = "等待司空计划页面加载，入口就绪后自动继续。";

#[derive(Debug, PartialEq)]
enum Preparation {
    Ready,
    WaitingForEntry,
    WaitingForForm(String),
    ReviewRequired(String),
}

fn preparation_outcome(data: &serde_json::Value, event: &Event) -> Result<Preparation, String> {
    if data["submitted"] == false && data["name"] == event.name {
        if data["status"] == "ready" && data.get("eventId").is_none_or(|id| id == &event.id)
            && data["waitingForEntry"] != true && data["url"] == format!("{PLAN_URL}/create-plan") {
            return Ok(Preparation::Ready);
        }
        if data["eventId"] == event.id {
            if data["status"] == "waiting_for_entry" && data["waitingForEntry"] == true {
                return Ok(Preparation::WaitingForEntry);
            }
            if let Some(detail) = data["detail"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                match data["status"].as_str() {
                    Some("waiting_for_form") => return Ok(Preparation::WaitingForForm(detail.to_owned())),
                    Some("review_required") => return Ok(Preparation::ReviewRequired(detail.to_owned())),
                    _ => {}
                }
            }
        }
    }
    Err("计划填写回执不匹配；未发送起飞请求。".into())
}

fn apply_preparation_receipt(event: &mut Event, result: Result<serde_json::Value, String>, at: i64) -> bool {
    if matches!(&result, Err(message) if message == "此任务已经尝试提交，请到司空核查，禁止重复填写")
        || matches!(&result, Ok(data) if data["submitted"] == true)
    {
        if event.preview || event.source == "preview" {
            require_draft_review(event, "演练页面有提交迹象，请在司空核查。".into());
        } else {
            event.status = "uncertain".into();
            event.retry_at = None;
            submission_recovery::initialize(event, at);
            event.error = Some("已收到提交迹象，请到司空核查原任务。".into());
        }
        return false;
    }
    if matches!(&result, Err(message) if message == "用户已取消本次作业") {
        event.status = "canceled".into();
        event.retry_at = None;
        event.error = None;
        return false;
    }
    match result.and_then(|data| preparation_outcome(&data, event)) {
        Ok(Preparation::Ready) => event.draft_phase = DraftPhase::FormEntered,
        Ok(Preparation::WaitingForEntry) => {
            wait_for_preparation(event, ENTRY_WAIT.into(), ENTRY_PROBE_MS, at);
            return false;
        }
        Ok(Preparation::WaitingForForm(detail)) => {
            event.draft_phase = DraftPhase::FormEntered;
            wait_for_preparation(event, detail, TRANSIENT_RETRY_MS, at);
            return false;
        }
        Err(detail) => {
            // At this point a renderer may already own a draft, even if its
            // IPC reply was lost. Retry this event and let the worker inspect it.
            wait_for_preparation(event, detail, TRANSIENT_RETRY_MS, at);
            return false;
        }
        Ok(Preparation::ReviewRequired(detail)) => {
            require_draft_review(event, detail);
            return false;
        }
    }
    event.retry_at = None;
    event.error = None;
    true
}

fn require_draft_review(event: &mut Event, detail: String) {
    event.status = "review_pending".into();
    event.draft_phase = DraftPhase::ReviewRequired;
    event.retry_at = None;
    event.launch_at = None;
    event.error = Some(detail);
}

fn legacy_entry_timeout(message: &str) -> bool {
    matches!(message.strip_prefix("等待新建计划入口超时，已停止填写"), Some(
        "" | "；90 秒后自动重试（第 2/3 次）。" | "；90 秒后自动重试（第 3/3 次）。"
        | "；已达自动重试上限（3 次），请人工核验。"))
}

fn defer_preparation(app: &tauri::AppHandle, event: &mut Event, reason: String, delay: i64) -> Result<(), String> {
    wait_for_preparation(event, reason, delay, chrono::Utc::now().timestamp_millis());
    update_current(app, event).map(|_| ())
}

fn wait_for_preparation(event: &mut Event, reason: String, delay: i64, at: i64) {
    event.retry_at = Some(at + delay);
    event.error = Some(reason);
}

fn claim_waiting_preparation(db: &Connection, mut event: Event, at: i64) -> Result<Option<Event>, String> {
    if event.retry_at.is_none_or(|due| due > at) { return Ok(None); }
    let local = chrono::DateTime::from_timestamp_millis(at).ok_or("起飞检查时间无效。")?.naive_utc()
        + Duration::hours(8);
    if let Some(reason) = restriction_reason(db, &event, local)? {
        restrict(db, &mut event, reason)?;
        return Ok(None);
    }
    if cancel_obsolete_wait(db, &mut event, local)? { return Ok(None); }
    // Keep a durable retry while the worker probes the page. A process
    // interruption here predates the separate persisted submission claim.
    event.retry_at = Some(at + ENTRY_PROBE_MS);
    save(db, &event)?;
    Ok(Some(event))
}

fn stop_invalid_source(db: &Connection, event: &mut Event) -> Result<(), String> {
    let reason = "来源数据已过期、监测已暂停或触发条件已变化";
    if event.draft_phase == DraftPhase::FormEntered && event.resolved_at.is_none() {
        require_draft_review(event, format!("{reason}，已停止提交，请核查原计划草稿。"));
    } else {
        event.status = "canceled".into();
        event.launch_at = None;
        event.retry_at = None;
        event.error = Some(format!("{reason}，已取消本次自动巡查。"));
    }
    save(db, event)
}

fn cancel_obsolete_wait(db: &Connection, event: &mut Event, local: chrono::NaiveDateTime) -> Result<bool, String> {
    let submitted = match submission_hour(event) {
        Some(hour) => submitted_for_hour(db, hour)?,
        None => false,
    };
    let invalid_trigger = !dispatch::source_valid(db, event, local, true)?;
    if invalid_trigger {
        stop_invalid_source(db, event)?;
        return Ok(true);
    }
    if submitted || event.resolved_at.is_some() {
        event.retry_at = None;
        event.status = "canceled".into();
        event.error = Some(if submitted { "本小时已有起飞请求，已取消重复准备" }
            else { "本次巡查的触发条件已解除，已停止等待司空页面" }.into());
        save(db, event)?;
        return Ok(true);
    }
    Ok(false)
}

// Bounded automatic recovery for one source hour. The limit is persisted on
// the event, so restarts cannot refill it, and a cancelled or confirmed task
// never reaches this path. It is also published to the client so the overview
// and the runtime log can say how much recovery is left instead of guessing.
pub(crate) const AUTOMATIC_ATTEMPTS: u32 = 3;
const RETRY_DELAY_MS: i64 = 90_000;
// A page that only needs to load is worth re-checking sooner than a failed
// preparation, and it does not consume the bounded attempt count.
const TRANSIENT_RETRY_MS: i64 = 60_000;
fn automatic_retry_allowed(event: &Event) -> bool {
    event.source == "auto"
        && !event.preview
        && event.manual_confirmation != Some(true)
        && event.source_hour.is_some()
        && event.attempt < AUTOMATIC_ATTEMPTS
}
fn claim_retry(
    db: &Connection,
    mut event: Event,
    at: i64,
) -> Result<Option<Event>, String> {
    if event.status != "failed" || event.attempt == 0 || event.retry_at.is_none_or(|due| due > at) {
        return Ok(None);
    }
    let local = chrono::DateTime::from_timestamp_millis(at)
        .ok_or("起飞检查时间无效。")?
        .naive_utc()
        + Duration::hours(8);
    let settings = crate::settings::read(db)?;
    if let Some(reason) = restriction_reason(db, &event, local)? {
        // The hour may have entered a no-fly window after the first attempt.
        // Record it as skipped so the operator still sees why nothing flew.
        restrict(db, &mut event, reason)?;
        return Ok(None);
    }
    if !automatic_retry_allowed(&event)
        || event.resolved_at.is_some()
        || submitted_for_hour(db, event.source_hour.as_deref().unwrap_or_default())?
    {
        // A config change during the delay must not launch on the old intent.
        if event.retry_at.is_some() {
            event.retry_at = None;
            save(db, &event)?;
        }
        return Ok(None);
    }
    let readings = fresh_readings(db, &settings, local)?;
    let Some(reading) = dispatch::signal(&readings, &settings) else {
        event.retry_at = None;
        save(db, &event)?;
        return Ok(None);
    };
    // The hour that triggered the task must still be the newest exceeding one.
    // A newer normal hour, an expired window or an edited threshold all end it.
    if setting(db, "enabled")?.as_deref() == Some("false") || event.source_hour.as_deref() != Some(reading.time.as_str()) {
        event.retry_at = None;
        save(db, &event)?;
        return Ok(None);
    }
    let mut retry = new_event(reading.time.clone(), reading.k, false);
    retry.pm25 = reading.pm25;
    // Keep one name per source hour so a second draft cannot be mistaken for
    // the first one in the platform list.
    retry.name = event.name.clone();
    retry.source_hour = event.source_hour.clone();
    retry.manual_confirmation = Some(false);
    retry.attempt = event.attempt + 1;
    retry.retried_event_id = Some(event.id.clone());
    retry.weather_checks.extend(event.weather_checks.iter().filter(|check| check.stage != "preflight").cloned());
    retry.weather_override_confirmed_at = event.weather_override_confirmed_at;
    retry.status = "preparing".into();
    // Releasing the failed receipt, archiving it and installing the retry are
    // one commit: a crash must not leave the hour neither handled nor retried.
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    archive(&tx, &event)?;
    replace_current(&tx, &retry)?;
    put(&tx, &format!("flight_handled:{}", reading.time), &retry.id)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(retry))
}
fn evaluate_pending(db: &mut Connection, deferred: &AtomicBool, at: chrono::NaiveDateTime) -> Result<Option<Event>, String> {
    let event = observe_with_weather(db, at, None)?;
    deferred.store(false, Ordering::Relaxed);
    Ok(event)
}
async fn tick(app: &tauri::AppHandle) -> Result<(), String> {
    let _access = crate::data_reset::access(&app)?;
    let state = app.state::<Flight>();
    if state.busy.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let _busy = Busy(state.busy.clone());
    let pending = {
        let _gate = state.gate.lock().unwrap();
        let mut db = database(app)?;
        let deferred = state.evaluation_deferred.load(Ordering::Relaxed);
        let released = setting(&db, "flight_waiting_hour")?.is_some_and(|h| !h.is_empty())
            && current(&db)?.as_ref().is_none_or(terminal);
        if (deferred || released) && setting(&db, "enabled")?.as_deref() != Some("false")
            && crate::readiness::require_flight(app).is_ok()
            && (!deferred || crate::readiness::require_monitoring(app, true).is_ok()) {
            // Only the need for evaluation survives an outage. Never replay a
            // saved trigger, route, countdown or click when FlightHub returns.
            evaluate_pending(&mut db, &state.evaluation_deferred, now())?;
        }
        claim_due(&db, chrono::Utc::now().timestamp_millis(), *STARTED_AT)?
    };
    if let Some(mut event) = pending {
        // Waiting for a page to load is not a flight failure, so the log must
        // not present it as one to the operator reading it later.
        if event.retried_event_id.is_some() && event.retry_at.is_none() {
            let interrupted = event.error.as_deref().is_some_and(|error| error.contains("倒计时期间关闭"));
            let event_name = event.name.clone();
            let source_hour = event.source_hour.clone();
            let previous = event.retried_event_id.clone();
            let attempt = event.attempt;
            crate::runtime_log::record(
                app,
                if interrupted { "warning" } else { "info" },
                "flight",
                if interrupted { "flight.countdown_interrupted" } else { "flight.retry_started" },
                if interrupted {
                    "起飞倒计时因客户端关闭或更新中断，重新核对后执行"
                } else {
                    "同一超标小时未发送起飞请求，开始自动重试"
                },
                serde_json::json!({"name":event_name,"sourceHour":source_hour,"attempt":attempt,"previousId":previous,"limit":AUTOMATIC_ATTEMPTS}),
            );
        }
        if let Err(error) = crate::readiness::verify_flight(app).await {
            if event.retry_at.is_some() {
                defer_preparation(app, &mut event, format!("等待起飞前检查通过：{error}"), TRANSIENT_RETRY_MS)?;
            } else {
                fail(app, &mut event, format!("起飞前检查失败：{error}"), true)?;
            }
        } else {
            let attempt = event.attempt;
            let name = event.name.clone();
            let source_hour = event.source_hour.clone();
            if let Err(error) = execute(app, event).await {
                // A failed attempt used to live only in the task receipt. Keep
                // one line per attempt so the log shows why an hour stopped
                // after three tries instead of only the final state.
                crate::runtime_log::record(
                    app,
                    if attempt >= AUTOMATIC_ATTEMPTS { "warning" } else { "info" },
                    "flight",
                    "flight.attempt_failed",
                    if attempt >= AUTOMATIC_ATTEMPTS {
                        "巡查任务起飞失败，自动重试次数已用完，等待人工核验"
                    } else {
                        "巡查任务起飞失败，将自动重试"
                    },
                    serde_json::json!({"name":name,"sourceHour":source_hour,"attempt":attempt,"limit":AUTOMATIC_ATTEMPTS,"error":error}),
                );
                return Err(error);
            }
        }
    }
    Ok(())
}
// One place decides whether a failed pre-submission attempt may be retried.
// Only automatic tasks retry, only before any launch request was sent, and
// only for the still-current exceeding hour. Everything else keeps the
// existing operator-driven flow.
fn fail(
    app: &tauri::AppHandle,
    event: &mut Event,
    message: String,
    retryable: bool,
) -> Result<(), String> {
    let state = app.state::<Flight>();
    let _gate = state.gate.lock().unwrap();
    let db = database(app)?;
    // The event may have been cancelled or replaced while waiting.
    if !current(&db)?.is_some_and(|e| e.id == event.id && e.status == event.status) {
        return Ok(());
    }
    event.status = "failed".into();
    event.launch_at = None;
    event.retry_at = None;
    let mut receipt = message;
    let retrying = retryable && automatic_retry_allowed(event);
    if retrying {
        // Saying whether another attempt exists is the difference between
        // waiting a minute and sending the operator to the drone.
        receipt = format!(
            "{}；{} 秒后自动重试（第 {}/{} 次）。",
            receipt,
            RETRY_DELAY_MS / 1000,
            event.attempt + 1,
            AUTOMATIC_ATTEMPTS
        );
        event.retry_at = Some(chrono::Utc::now().timestamp_millis() + RETRY_DELAY_MS);
    } else if retryable && event.source == "auto" && !event.preview && event.attempt >= AUTOMATIC_ATTEMPTS {
        receipt = format!("{}；已达自动重试上限（{} 次），请人工核验。", receipt, AUTOMATIC_ATTEMPTS);
    }
    event.error = Some(receipt);
    save(&db, event)
}
fn apply_observation(db: &Connection, id: &str, name: &str, status: &str) -> Result<(), String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let Some(mut event) = current(&tx)? else {
        return Ok(());
    };
    if event.id != id || event.name != name || !trackable(&event) {
        return Ok(());
    }
    event.status_checked_at = Some(chrono::Utc::now().timestamp_millis());
    event.status_check_error = None;
    event.draft_absent_at = None;
    event.draft_wait_detail = None;
    match status {
        "执行中" => {
            event.status = "flying".into();
            event.error = None;
        }
        "已暂停" | "已挂起" => {
            event.status = "paused".into();
            event.error = Some(format!("司空显示任务{status}，请核查设备。"));
        }
        "执行成功" => {
            event.status = "completed".into();
            event.error = None;
            // Preserve the terminal summary until the next event replaces it.
            if event.submission_check.is_some() { archive(&tx, &event)?; }
        }
        "执行失败" | "执行终止" | "已取消" => {
            archive_platform_outcome(&tx, &mut event, status, None)?;
            return tx.commit().map_err(|e| e.to_string());
        }
        "部分执行" => {
            event.status = "flight_error".into();
            event.error = Some(format!("司空显示任务{status}，请核查飞行记录。"));
        }
        "待执行" => {
            if matches!(
                event.status.as_str(),
                "review_pending" | "ready" | "uncertain" | "flight_error" | "not_flown"
            ) {
                event.status = "submitted".into();
                event.error = None;
            }
        }
        _ => return Ok(()),
    }
    submission_recovery::initialize(&mut event, chrono::Utc::now().timestamp_millis());
    save(&tx, &event)?;
    tx.commit().map_err(|e| e.to_string())
}
// Called in the same transaction that matches the receipt to the current task.
fn archive_platform_outcome(db: &Connection, event: &mut Event, status: &str, reason: Option<&str>) -> Result<(), String> {
    event.status = match status { "执行成功" => "completed", "已取消" => "canceled", _ => "flight_error" }.into();
    event.error = if status == "执行成功" { None } else {
        Some(format!("司空任务已结束：{status}{}",
            reason.filter(|s| !s.trim().is_empty()).map(|s| format!("；{s}")).unwrap_or_default()))
    };
    event.retry_at = None;
    event.launch_at = None;
    archive(db, event)?;
    if setting(db, "flight_episode")?.is_none_or(|s| s.is_empty()) {
        put(db, "flight_episode", event.source_hour.as_deref().unwrap_or(&event.observed_at))?;
    }
    db.execute("DELETE FROM monitor_settings WHERE key='flight_event'", []).map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn reconcile_ended_tasks(db: &Connection, tasks: &[crate::flight_report::DjiTask]) -> Result<(), String> {
    let Some(mut event) = current(db)?.filter(|e| trackable(e)) else { return Ok(()); };
    let matches: Vec<_> = tasks.iter().filter(|task| task.mission.mission_name == event.name).collect();
    if matches.len() != 1 { return Ok(()); }
    let task = matches[0];
    if event.submission_check.is_some() && !submission_recovery::matches_task(&event, task, chrono::Utc::now().timestamp_millis()) { return Ok(()); }
    if !matches!(task.status.as_str(), "执行成功" | "部分执行" | "执行失败" | "执行终止") {
        return Ok(());
    }
    if task.actual_time_missing {
        // A failed execution in FlightHub's ended-task API may have no actual flight window.
        if task.status == "执行成功" || task.task_id.is_none() {
            return Ok(());
        }
    } else if task.mission.start_time <= 0 || task.mission.end_time <= task.mission.start_time
        || task.mission.end_time > chrono::Utc::now().timestamp_millis() {
        return Ok(());
    }
    if let Some(check) = &mut event.submission_check {
        check.task_id = task.task_id.clone();
        let (start_time, end_time) = (task.mission.start_time, task.mission.end_time);
        if task.status == "执行成功" && start_time % 60000 == 0 && end_time % 60000 == 0 {
            event.flight_time = Some(FlightTime { start_time, end_time, duration_ms: end_time - start_time,
                source: "dji-plan".into(), precision: "minute".into() });
        }
    }
    event.status_checked_at = Some(chrono::Utc::now().timestamp_millis());
    event.status_check_error = None;
    event.draft_wait_detail = None;
    event.draft_absent_at = None;
    archive_platform_outcome(db, &mut event, &task.status, task.partial_reason.as_deref())
}

// Enrichment is independent of the flight state machine: completed flights
// remain terminal, including while an older record is being backfilled.
fn apply_flight_time(
    db: &Connection,
    id: &str,
    name: &str,
    result: &serde_json::Value,
) -> Result<(), String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let live = current(&tx)?;
    let is_current = live.as_ref().is_some_and(|event| event.id == id);
    let stored = if is_current {
        live
    } else {
        setting(&tx, &format!("flight_history:{id}"))?
            .map(|value| serde_json::from_str::<Event>(&value).map_err(|e| e.to_string()))
            .transpose()?
    };
    let Some(mut event) =
        stored.filter(|event| event.name == name && event.status == "completed" && !event.preview)
    else {
        return Ok(());
    };
    let now = chrono::Utc::now().timestamp_millis();
    event.flight_time_checked_at = Some(now);
    if result["url"] == PLAN_URL && result["name"] == name && result["status"] == "执行成功" {
        if let Ok(time) = serde_json::from_value::<FlightTime>(result["flightTime"].clone()) {
            let duration = time.end_time.checked_sub(time.start_time);
            if time.source == "dji-plan"
                && time.precision == "minute"
                && time.start_time > 0
                && time.end_time <= now
                && time.start_time % 60000 == 0
                && time.end_time % 60000 == 0
                && time.duration_ms > 0
                && time.duration_ms < 86400000
                && duration == Some(time.duration_ms)
            {
                event.flight_time = Some(time);
            }
        }
    }
    if is_current {
        save(&tx, &event)?;
    }
    if !is_current || setting(&tx, &format!("flight_history:{id}"))?.is_some() {
        archive(&tx, &event)?;
    }
    tx.commit().map_err(|e| e.to_string())
}
fn needs_flight_time(event: &Event, now: i64) -> bool {
    event.status == "completed"
        && !event.preview
        && event.flight_time.is_none()
        && event
            .flight_time_checked_at
            .is_none_or(|checked| now.saturating_sub(checked) >= 60000)
}
fn is_confirmed_weather_block(message: &str) -> bool {
    // The adapter emits this receipt only for the exact event's original draft.
    // A missing row, truncated receipt or generic error cannot prove no flight.
    message.starts_with("司空平台天气阻飞：") && message.ends_with("；未继续执行")
}
fn is_draft_wait(data: &serde_json::Value, event: &Event) -> bool {
    data["status"] == "waiting_for_draft" && data["eventId"] == event.id && data["name"] == event.name
        && data["detail"].as_str().is_some_and(|detail| !detail.trim().is_empty())
}
fn record_weather_block(db: &Connection, event: &mut Event, message: &str) -> Result<(), String> {
    // Keep the definitive platform receipt as a no-flight record. The event
    // remains watchable while the operator decides whether to continue in the
    // still-open FlightHub dialog.
    event.status = "not_flown".into();
    event.status_checked_at = Some(chrono::Utc::now().timestamp_millis());
    event.status_check_error = None;
    event.error = Some(match event.error.as_deref() {
        Some(original) if original != message => format!("{original}\n司空核查：{message}"),
        _ => message.into(),
    });
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if setting(&tx, "flight_episode")?.is_none_or(|s| s.is_empty()) {
        put(&tx, "flight_episode", event.source_hour.as_deref().unwrap_or(&event.observed_at))?;
    }
    archive(&tx, event)?;
    save(&tx, event)?;
    tx.commit().map_err(|e| e.to_string())
}
fn record_check_error(db: &Connection, id: &str, name: &str, message: &str) -> Result<(), String> {
    let Some(mut event) = current(db)? else {
        return Ok(());
    };
    if event.id != id || event.name != name || !trackable(&event) {
        return Ok(());
    }
    event.status_checked_at = Some(chrono::Utc::now().timestamp_millis());
    event.draft_absent_at = None;
    event.draft_wait_detail = None;
    if matches!(event.status.as_str(), "review_pending" | "ready" | "uncertain") && is_confirmed_weather_block(message)
    {
        return record_weather_block(db, &mut event, message);
    }
    event.status_check_error = Some(message.chars().take(180).collect());
    save(db, &event)
}
fn handle_unmatched_status(db: &Connection, id: &str, name: &str) -> Result<(), String> {
    record_check_error(db, id, name, "司空列表未识别到该任务状态，请检查平台页面或日期范围；结果未确认，继续核查以避免重复起飞。")
}
fn watch_target(db: &Connection, expected_id: Option<&str>, at: chrono::DateTime<chrono::Utc>) -> Result<Option<Event>, String> {
    let current = current(db)?;
    let now_ms = at.timestamp_millis();
    if let Some(id) = expected_id {
        let event = current.filter(|e| e.id == id).ok_or("任务已变化，请查看当前任务后重试。")?;
        return Ok((trackable(&event) || needs_flight_time(&event, now_ms)).then_some(event));
    }

    let beijing = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let today = at.with_timezone(&beijing).date_naive();
    let from_today = |event: &Event| {
        let start_day = event.flight_time.as_ref()
            .and_then(|t| chrono::DateTime::from_timestamp_millis(t.start_time))
            .map(|t| t.with_timezone(&beijing).date_naive())
            .or_else(|| chrono::NaiveDateTime::parse_from_str(&event.observed_at, "%Y-%m-%d %H:%M:%S")
                .ok().map(|t| t.date()));
        start_day == Some(today)
    };
    let enrich = |event: &Event| needs_flight_time(event, now_ms) && from_today(event);
    if let Some(event) = current {
        let partial = event.submission_check.is_none() && event.status == "flight_error"
            && event.error.as_deref() == Some("司空显示任务部分执行，请核查飞行记录。");
        if (trackable(&event) && (!partial || from_today(&event))) || enrich(&event) {
            return Ok(Some(event));
        }
    }
    // Keep today's missing flight times available to reports after archiving.
    Ok(view(db)?.records.into_iter().find(enrich))
}

async fn watch(app: &tauri::AppHandle, expected_id: Option<&str>) -> Result<(), String> {
    let _access = crate::data_reset::access(&app)?;
    let state = app.state::<Flight>();
    let Some(event) = watch_target(&database(app)?, expected_id, chrono::Utc::now())? else {
        return Ok(());
    };
    // A historical read can wait behind a newer live draft. Serialise receipts
    // for each event without making the live owner's check wait for that history.
    let lock = {
        let mut checks = state.status_checks.lock().unwrap();
        checks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = checks.get(&event.id).and_then(|lock| lock.upgrade()) { lock }
        else {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            checks.insert(event.id.clone(), Arc::downgrade(&lock));
            lock
        }
    };
    let _status_gate = if expected_id.is_some() { lock.lock_owned().await } else {
        let Ok(guard) = lock.try_lock_owned() else { return Ok(()); };
        guard
    };
    // A queued refresh must use the latest state and history cursor. Never
    // run a stale draft check after the previous reader found a submission.
    let event = if event.status == "completed" { event } else {
        let Some(latest) = current(&database(app)?)?.filter(|e| e.id == event.id && e.name == event.name && trackable(e)) else { return Ok(()); };
        latest
    };
    let review_draft = event.status == "review_pending" && draft_recovery::eligible(&database(app)?, &event, now())?;
    let result = app
        .state::<Bridge>()
        .flight_status(&event.id, &event.name, review_draft, submission_recovery::lookup_page(&event),
            submission_recovery::age(&event, chrono::Utc::now().timestamp_millis()) >= 1_800_000)
        .await;
    let _gate = state.gate.lock().unwrap();
    let db = database(app)?;
    if submission_recovery::enabled(&event) {
        if let Ok(data) = &result {
            if let Err(message) = submission_recovery::verify(&db, event.clone(), data) {
                record_check_error(&db, &event.id, &event.name, &message)?;
                return Err(message);
            }
            if current(&db)?.is_none() {
                crate::runtime_log::record(app, "info", "flight", "flight.submission_reconciled",
                    "已核实司空任务结束，保留原小时提交记录并恢复调度",
                    serde_json::json!({"eventId":event.id,"name":event.name,"taskId":data["endedTask"]["taskId"],"outcome":data["endedTask"]["status"]}));
                return Ok(());
            }
        }
    }
    if let Some(wait) = result.as_ref().ok().filter(|data| is_draft_wait(data, &event)) {
        if let Some(mut latest) = current(&db)?.filter(|e| e.id == event.id && trackable(e)) {
            latest.status_check_error = None;
            latest.draft_absent_at = None;
            // The extension also uses the expiry path for a superseded, still-fresh hour.
            latest.draft_wait_detail = wait["detail"].as_str().map(|s| s.chars().take(180).collect::<String>()
                .replace("已退出过期的自动草稿", "已退出旧小时的自动草稿"));
            latest.status_checked_at = Some(chrono::Utc::now().timestamp_millis());
            save(&db, &latest)?;
        }
        return Ok(());
    }
    if event.status == "completed" {
        apply_flight_time(
            &db,
            &event.id,
            &event.name,
            result.as_ref().unwrap_or(&serde_json::Value::Null),
        )?;
        return result.map(|_| ());
    }
    match result {
        Ok(result) if result["url"] == PLAN_URL && result["name"] == event.name => {
            if let Some(status) = result["status"].as_str().filter(|s| {
                matches!(
                    *s,
                    "执行中"
                        | "已暂停"
                        | "已挂起"
                        | "执行成功"
                        | "部分执行"
                        | "执行失败"
                        | "执行终止"
                        | "已取消"
                        | "待执行"
                )
            }) {
                apply_observation(&db, &event.id, &event.name, status)?;
                if status == "执行成功" {
                    apply_flight_time(&db, &event.id, &event.name, &result)?;
                }
                Ok(())
            } else if review_draft && draft_recovery::verified_absence(&result, &event) {
                if draft_recovery::record_absence(&db, &event, now())? {
                    crate::runtime_log::record(app, "info", "flight", "flight.draft_archived",
                        "旧小时自动草稿未提交，司空两次核查均未找到原计划，已结束本地处理",
                        serde_json::json!({"eventId":event.id,"name":event.name,"sourceHour":event.source_hour}));
                }
                Ok(())
            } else {
                let message = "司空列表未识别到该任务状态，请检查平台页面或日期范围。";
                handle_unmatched_status(&db, &event.id, &event.name)?;
                Err(message.into())
            }
        }
        Ok(_) => {
            record_check_error(&db, &event.id, &event.name, "司空状态回执不匹配。")?;
            Err("司空状态回执不匹配。".into())
        }
        Err(error) => {
            record_check_error(&db, &event.id, &event.name, &error)?;
            if current(&db)?.is_some_and(|updated| {
                updated.id == event.id
                    && updated.status == "not_flown"
                    && updated
                        .error
                        .as_deref()
                        .is_some_and(|message| {
                            message.contains("司空平台天气阻飞：")
                                && message.ends_with("；未继续执行")
                        })
            })
            {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}
#[tauri::command]
pub async fn refresh_flight_status(app: tauri::AppHandle, event_id: String) -> Result<(), String> {
    watch(&app, Some(&event_id)).await
}
pub fn start(app: tauri::AppHandle) {
    submission_recovery::start_alerts(app.clone());
    app.state::<Flight>().scheduler_at.store(chrono::Utc::now().timestamp_millis(), Ordering::Relaxed);
    health::start(app.clone());
    let scheduler = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut last_error = None;
        loop {
            let error = tick(&scheduler).await.err();
            if error.is_none() {
                scheduler.state::<Flight>().scheduler_at.store(chrono::Utc::now().timestamp_millis(), Ordering::Relaxed);
            }
            if error != last_error {
                crate::runtime_log::record(
                    &scheduler,
                    if error.is_some() { "error" } else { "info" },
                    "flight",
                    "flight.scheduler",
                    if error.is_some() {
                        "巡查调度出现错误"
                    } else {
                        "巡查调度错误已恢复"
                    },
                    serde_json::json!({"error":error}),
                );
                last_error = error;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    tauri::async_runtime::spawn(async move {
        let last_error = Arc::new(Mutex::new(None));
        loop {
            if !submission_recovery::Cadence::due(&app) {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
            let app = app.clone();
            let previous = last_error.clone();
            tauri::async_runtime::spawn(async move {
                let error = watch(&app, None).await.err();
                let mut stored = previous.lock().unwrap();
                if error == *stored { return; }
                crate::runtime_log::record(
                    &app,
                    if error.is_some() { "error" } else { "info" },
                    "flight",
                    "flight.watcher",
                    if error.is_some() {
                        "巡查状态同步出现错误"
                    } else {
                        "巡查状态同步错误已恢复"
                    },
                    serde_json::json!({"error":error}),
                );
                *stored = error;
            });
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
}
fn cancel(db: &Connection, id: &str) -> Result<(), String> {
    let mut event = current(db)?.ok_or("没有待取消的任务。")?;
    if event.id != id {
        return Err("任务已变化，请刷新后重试。".into());
    }
    if !matches!(event.status.as_str(), "countdown" | "preparing") && !(event.status == "failed" && event.retry_at.is_some()) {
        return Err("任务已进入提交阶段或已结束，请在司空核查。".into());
    }
    event.status = "canceled".into();
    event.launch_at = None;
    event.retry_at = None;
    event.error = None;
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if let Some(hour) = submission_hour(&event) {
        tx.execute("INSERT OR IGNORE INTO monitor_settings(key,value) VALUES (?,?)", rusqlite::params![format!("flight_handled:{hour}"), event.id]).map_err(|e| e.to_string())?;
        if setting(&tx, "flight_waiting_hour")?.as_deref() == Some(hour) { put(&tx, "flight_waiting_hour", "")?; }
    }
    save(&tx, &event)?;
    tx.commit().map_err(|e| e.to_string())
}
#[tauri::command]
pub fn cancel_flight(app: tauri::AppHandle, event_id: String) -> Result<(), String> {
    let _access = crate::data_reset::access(&app)?;
    let state = app.state::<Flight>();
    {
        let _gate = state.gate.lock().unwrap();
        cancel(&database(&app)?, &event_id)?;
    }
    app.state::<Bridge>().cancel_queued_flight(&event_id);
    Ok(())
}
#[tauri::command]
pub async fn sync_flight_routes(
    app: tauri::AppHandle,
    bridge: tauri::State<'_, Bridge>,
) -> Result<RoutesView, String> {
    let _access = crate::data_reset::access(&app)?;
    crate::readiness::require_flight(&app)?;
    let result = bridge.sync_flight_routes().await?;
    if result["url"].as_str() != Some(PLAN_URL) {
        return Err("司空航线同步来源不匹配。".into());
    }
    let mut routes: Vec<FlightRoute> = serde_json::from_value(result["routes"].clone())
        .map_err(|e| format!("司空航线格式错误：{e}"))?;
    routes.retain(|route| !route_name(&route.name).is_empty());
    routes.sort_by(|a, b| route_name(&b.name).len().cmp(&route_name(&a.name).len()).then_with(|| b.update_time.cmp(&a.update_time)).then_with(|| a.name.cmp(&b.name)));
    if routes.is_empty() { return Err("司空航线列表为空。".into()); }
    let mut db = database(&app)?;
    let tx = db.transaction().map_err(|e| e.to_string())?;
    let previous = selected_route(&tx)?;
    // Keep the catalog available even if a legacy unqualified name becomes ambiguous.
    // Clear that selection so the operator can explicitly choose a folder.
    let selected = previous.as_deref()
        .map(|previous| best_route_match(&routes, previous))
        .transpose().unwrap_or(None).flatten();
    put(&tx, "flight_routes", &serde_json::to_string(&routes).map_err(|e| e.to_string())?)?;
    put(&tx, "flight_route", selected.as_deref().unwrap_or(""))?;
    put(&tx, "flight_routes_synced_at", &chrono::Utc::now().timestamp_millis().to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    route_view(&db)
}
#[tauri::command]
pub fn set_flight_route(app: tauri::AppHandle, route: String) -> Result<RoutesView, String> {
    let _access = crate::data_reset::access(&app)?;
    let normalized = route_name(&route);
    if normalized.is_empty() || normalized.len() > 2000 { return Err("航线名称无效。".into()); }
    let db = database(&app)?;
    let routes = read_routes(&db)?;
    let chosen = exact_route_match(&routes, &route)?
        .ok_or("请先同步司空航线列表，再选择航线。")?;
    put(&db, "flight_route", &chosen)?;
    route_view(&db)
}
// Closing is an explicit local disposition, never a platform cancellation or success.
fn close_reviewed(
    db: &Connection,
    id: &str,
    expected_status: &str,
    confirmed: bool,
) -> Result<(), String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut event = current(&tx)?.ok_or("任务已变化，请刷新后重试。")?;
    if event.id != id || event.status != expected_status {
        return Err("任务状态已变化，请刷新后重新核查。".into());
    }
    if !matches!(event.status.as_str(), "failed" | "review_pending" | "ready" | "flight_error")
        && !(event.status == "not_flown" && trackable(&event))
    {
        return Err("当前任务不能结束处理，请继续核查司空状态。".into());
    }
    if !confirmed {
        return Err("请先确认平台任务已结束或已取消。".into());
    }
    event.resolved_at = Some(chrono::Utc::now().timestamp_millis());
    event.retry_at = None;
    archive(&tx, &event)?;
    tx.execute("DELETE FROM monitor_settings WHERE key='flight_event'", [])
        .map_err(|e| e.to_string())?;
    // Releasing a real draft/exception must not immediately dispatch a new flight.
    // A newer source hour may dispatch after explicit resolution; the reviewed
    // hour must not replay. Preview and preparation failures keep existing receipts.
    if !event.preview
        && event.source != "preview"
        && event.status != "failed"
        && setting(&tx, "flight_episode")?.is_none_or(|s| s.is_empty())
    {
        put(&tx, "flight_episode", event.source_hour.as_deref().unwrap_or(&event.observed_at))?;
    }
    tx.commit().map_err(|e| e.to_string())
}
#[tauri::command]
pub fn resolve_flight(
    app: tauri::AppHandle,
    event_id: String,
    expected_status: String,
    confirmed: bool,
) -> Result<(), String> {
    let _access = crate::data_reset::access(&app)?;
    let state = app.state::<Flight>();
    let _gate = state.gate.lock().unwrap();
    close_reviewed(&database(&app)?, &event_id, &expected_status, confirmed)
}
#[cfg(test)]
fn begin_manual_request(
    db: &Connection,
    preview: bool,
    retry_event_id: Option<&str>,
    weather_override_confirmed: bool,
) -> Result<Event, String> {
    begin_manual_with_weather(
        db,
        preview,
        retry_event_id,
        weather_override_confirmed,
        None,
    )
}
fn begin_manual_with_weather(
    db: &Connection,
    preview: bool,
    retry_event_id: Option<&str>,
    weather_override_confirmed: bool,
    check: Option<WeatherCheck>,
) -> Result<Event, String> {
    begin_manual_at(db, preview, retry_event_id, weather_override_confirmed, check, now())
}
fn begin_manual_at(
    db: &Connection, preview: bool, retry_event_id: Option<&str>, weather_override_confirmed: bool,
    check: Option<WeatherCheck>, at: chrono::NaiveDateTime,
) -> Result<Event, String> {
    if !preview {
        if let Some(reason) = crate::settings::read(db)?.no_fly_reason(at) {
            return Err(reason);
        }
    }
    if preview && (weather_override_confirmed || retry_event_id.is_some()) {
        return Err("填写演练不能覆盖天气或重新发起起飞任务。".into());
    }
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let previous = current(&tx)?;
    if let Some(id) = retry_event_id {
        let failed = previous.as_ref()
            .filter(|e| e.id == id && e.status == "failed" && e.resolved_at.is_none())
            .ok_or("原失败任务已变化，请刷新后重新确认。")?;
        if failed.retry_at.is_some() {
            return Err("原任务已安排自动重试，请先取消等待后再发起手动任务。".into());
        }
    } else if previous.is_some_and(|e| !terminal(&e)) {
        return Err("请先处理当前巡飞任务。".into());
    }
    let mut event = new_event(at.format("%Y-%m-%d %H:%M:%S").to_string(), None, preview);
    event.attempt = 0;
    event.retry_at = None;
    let hour = dispatch::manual_hour(&tx, at)?;
    if !preview && submitted_for_hour(&tx, &hour)? { return Err("本小时已有起飞请求，请核查原任务".into()); }
    event.source_hour = Some(hour);
    event.weather_checks.extend(check);
    if !preview {
        event.source = "manual".into();
        event.name = format!(
            "{}-{}",
            event.name.replace("钾离子超标巡查", "手动巡查"),
            &event.id[..8]
        );
    }
    if weather_override_confirmed {
        event.weather_override_confirmed_at = Some(chrono::Utc::now().timestamp_millis());
    }
    replace_current(&tx, &event)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(event)
}
#[cfg(test)]
fn begin_manual(db: &Connection, preview: bool) -> Result<Event, String> {
    begin_manual_request(db, preview, None, false)
}
async fn begin(
    app: tauri::AppHandle,
    preview: bool,
    retry_event_id: Option<String>,
    weather_override_confirmed: bool,
) -> Result<(), String> {
    let access = crate::data_reset::access(&app)?;
    crate::readiness::require_flight(&app)?;
    route_configuration_ready(&database(&app)?)?;
    let state = app.state::<Flight>();
    if state.busy.swap(true, Ordering::SeqCst) {
        return Err("巡飞任务正在处理，请稍候。".into());
    }
    let busy = Busy(state.busy.clone());
    let event = {
        let _gate = state.gate.lock().unwrap();
        database(&app).and_then(|db| {
            begin_manual_with_weather(
                &db,
                preview,
                retry_event_id.as_deref(),
                weather_override_confirmed,
                None,
            )
        })
    };
    let event = event?;
    tauri::async_runtime::spawn(async move {
        let _access = access;
        let _busy = busy;
        if let Err(error) = execute(&app, event).await {
            eprintln!("Flight task: {error}");
        }
    });
    Ok(())
}
#[tauri::command]
pub async fn launch_flight(
    app: tauri::AppHandle,
    retry_event_id: Option<String>,
    weather_override_confirmed: Option<bool>,
) -> Result<(), String> {
    begin(
        app,
        false,
        retry_event_id,
        weather_override_confirmed.unwrap_or(false),
    )
    .await
}
#[tauri::command]
pub async fn prepare_flight(app: tauri::AppHandle, preview: bool) -> Result<(), String> {
    if !preview {
        return Err("请核查并归档原任务后，重新发起手动起飞。".into());
    }
    begin(app, true, None, false).await
}
#[tauri::command]
pub async fn open_prepared_flight(app: tauri::AppHandle) -> Result<(), String> {
    let _access = crate::data_reset::access(&app)?;
    let event = current(&database(&app)?)?.ok_or("没有待查看的巡查计划。")?;
    let bridge = app.state::<Bridge>();
    let snapshot = bridge.status();
    if snapshot.error.is_some()
        || snapshot.clients != 1
        || snapshot
            .versions
            .iter()
            .any(|v| !crate::readiness::compatible(v))
    {
        return Err("请先恢复唯一的 Chrome 插件连接，再查看原计划页面。".into());
    }
    let session = snapshot
        .tabs
        .first()
        .ok_or("未找到原计划所在的 Chrome 会话。")?
        .session
        .clone();
    bridge
        .request(
            session,
            -1,
            serde_json::json!({"type":"dji-open-prepared","eventId":event.id,"name":event.name,"submit":false}),
        )
        .await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    mod dispatch_tests;
    #[test]
    fn dispatch_migration_is_atomic_and_preserves_receipts_and_preview_plans() {
        let db = db();
        let hour = "2026-11-11 13:00:00";
        let mut active = new_event(hour.into(), Some(1.2), false);
        active.status = "ready".into();
        active.source_hour = Some(hour.into());
        active.error = Some("平台原始回执".into());
        save(&db, &active).unwrap();
        put(&db, &format!("flight_handled:{hour}"), &active.id).unwrap();
        let mut closed = active.clone();
        closed.id = "closed".into();
        closed.resolved_at = Some(123);
        archive(&db, &closed).unwrap();
        let mut preview = new_event(hour.into(), None, true);
        preview.status = "ready".into();
        archive(&db, &preview).unwrap();
        let history = |id: &str| -> Event { serde_json::from_str(&setting(&db, &format!("flight_history:{id}")).unwrap().unwrap()).unwrap() };
        let log_count = || db.query_row("SELECT count(*) FROM hourly_dispositions", [], |r| r.get::<_, usize>(0)).unwrap();
        let before = log_count();
        db.execute_batch("CREATE TRIGGER reject_migration BEFORE INSERT ON monitor_settings WHEN NEW.key='dispatch_format_v2' BEGIN SELECT RAISE(ABORT,'rollback'); END;").unwrap();
        assert!(migrate_dispatch_format(&db).is_err());
        assert_eq!(current(&db).unwrap().unwrap().status, "ready");
        assert!(setting(&db, "workspace_settings").unwrap().unwrap().contains("requireManualConfirmation"));
        db.execute_batch("DROP TRIGGER reject_migration").unwrap();
        for _ in 0..2 { migrate_dispatch_format(&db).unwrap(); }
        assert_eq!(log_count(), before);
        let migrated = current(&db).unwrap().unwrap();
        assert_eq!(migrated.status, "review_pending");
        assert_eq!(migrated.id, active.id);
        assert_eq!(migrated.error, active.error);
        assert_eq!(migrated.source_hour, active.source_hour);
        assert!(trackable(&migrated));
        assert!(claim_due(&db, 999999999, 0).unwrap().is_none());
        assert!(!submitted_for_hour(&db, hour).unwrap());
        assert!(auto_handled_for_hour(&db, hour).unwrap());
        assert_eq!(history(&closed.id).status, "dismissed");
        assert_eq!(history(&closed.id).resolved_at, Some(123));
        assert_eq!(history(&preview.id).status, "ready");
        assert!(!setting(&db, "workspace_settings").unwrap().unwrap().contains("requireManualConfirmation"));
        apply_observation(&db, &active.id, &active.name, "待执行").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "submitted");
        assert!(submitted_for_hour(&db, hour).unwrap());
    }
    #[test]
    fn manual_binds_latest_valid_source_hour() {
        let db = db();
        reading(&db, "2026-10-11 10:00:00", Some(0.1));
        reading_pm25(&db, "2026-10-11 11:00:00", Some(80.0));
        let event = begin_manual_at(&db, false, None, false, None, parse("2026-10-11 11:00:00").unwrap()).unwrap();
        assert_eq!(event.source_hour.as_deref(), Some("2026-10-11 11:00:00"));
    }

    #[test]
    fn route_matching_prefers_the_smallest_difference_and_keeps_copy_names() {
        let routes = vec![
            FlightRoute { route_id: "1".into(), name: "东南火点巡查航线".into(), update_time: 1, ..Default::default() },
            FlightRoute { route_id: "2".into(), name: "东南火点巡查航线-改".into(), update_time: 2, ..Default::default() },
            FlightRoute { route_id: "3".into(), name: "东南火点巡查航线-改-副本(6)".into(), update_time: 3, ..Default::default() },
        ];
        assert_eq!(best_route_match(&routes, "东南火点巡查航线").unwrap(), Some("东南火点巡查航线".into()));
        assert!(best_route_match(&routes[1..], "东南火点巡查航线").unwrap().is_none());
        assert_eq!(route_name(" 东南火点巡查航线-改 - 副本(6) "), "东南火点巡查航线-改-副本(6)");
    }
    #[test]
    fn route_selection_has_no_builtin_fallback_and_requires_a_synced_route() {
        let db = db();
        put(&db, "flight_route", "旧的内置航线").unwrap();
        assert_eq!(selected_route(&db).unwrap(), None);
        let routes = vec![FlightRoute { route_id: "1".into(), name: "现场巡查航线".into(), update_time: 1, ..Default::default() }];
        put(&db, "flight_routes", &serde_json::to_string(&routes).unwrap()).unwrap();
        assert_eq!(selected_route(&db).unwrap(), None);
        put(&db, "flight_route", "现场巡查航线").unwrap();
        assert_eq!(selected_route(&db).unwrap(), Some("现场巡查航线".into()));
    }
    #[test]
    fn eight_wind_sectors_match_exact_boundaries_clockwise() {
        let sectors = [
            ("北风", 337.5, 22.5), ("东北风", 22.5, 67.5),
            ("东风", 67.5, 112.5), ("东南风", 112.5, 157.5),
            ("南风", 157.5, 202.5), ("西南风", 202.5, 247.5),
            ("西风", 247.5, 292.5), ("西北风", 292.5, 337.5),
        ];
        let routes: Vec<_> = sectors.iter().enumerate().map(|(i, (name, _, _))| FlightRoute {
            route_id: i.to_string(), name: name.to_string(), update_time: 1, ..Default::default()
        }).collect();
        let mut settings = crate::settings::Settings::default();
        settings.route_selection_mode = "wind".into();
        settings.wind_route_rules = sectors.iter().map(|(name, start, end)| crate::settings::WindRouteRule {
            start_degrees: *start, end_degrees: *end, route: name.to_string(),
        }).collect();
        for (i, (name, start, _)) in sectors.iter().enumerate() {
            assert_eq!(configured_route(&settings, &routes, None, Some(*start)).unwrap(), *name);
            assert_eq!(configured_route(&settings, &routes, None, Some(start - 0.000001)).unwrap(), sectors[(i + 7) % 8].0);
            assert_eq!(configured_route(&settings, &routes, None, Some(start + 0.000001)).unwrap(), *name);
        }
        for direction in [0.0, 359.999999] {
            assert_eq!(configured_route(&settings, &routes, None, Some(direction)).unwrap(), "北风");
        }
        assert_eq!(configured_route(&settings, &routes, None, Some(66.0)).unwrap(), "东北风");
        settings.wind_route_rules.remove(1);
        assert_eq!(configured_route(&settings, &routes, Some("北风".into()), Some(66.0)).unwrap(), "北风");
    }
    #[test]
    fn wind_route_rules_match_normal_and_cross_zero_ranges() {
        let routes = vec![
            FlightRoute { route_id: "1".into(), name: "东南航线".into(), update_time: 1, ..Default::default() },
            FlightRoute { route_id: "2".into(), name: "西北航线".into(), update_time: 1, ..Default::default() },
        ];
        let mut settings = crate::settings::Settings::default();
        settings.route_selection_mode = "wind".into();
        settings.wind_route_rules = vec![
            crate::settings::WindRouteRule { start_degrees: 0.0, end_degrees: 135.0, route: "东南航线".into() },
            crate::settings::WindRouteRule { start_degrees: 315.0, end_degrees: 45.0, route: "西北航线".into() },
        ];
        assert_eq!(configured_route(&settings, &routes, None, Some(90.0)).unwrap(), "东南航线");
        assert_eq!(configured_route(&settings, &routes, None, Some(350.0)).unwrap(), "西北航线");
        assert!(configured_route(&settings, &routes, None, Some(200.0)).unwrap_err().contains("未匹配"));
        assert!(configured_route(&settings, &routes, None, None).unwrap_err().contains("默认航线"));
    }
    #[test]
    fn wind_route_fallback_handles_missing_invalid_and_unconfigured_directions() {
        let routes = vec![
            FlightRoute { route_id: "1".into(), name: "默认航线".into(), update_time: 1, ..Default::default() },
            FlightRoute { route_id: "2".into(), name: "北侧航线".into(), update_time: 1, ..Default::default() },
        ];
        let mut settings = crate::settings::Settings::default();
        settings.route_selection_mode = "wind".into();
        settings.wind_route_rules = vec![crate::settings::WindRouteRule {
            start_degrees: 337.5, end_degrees: 22.5, route: "北侧航线".into(),
        }];
        settings.route_selection_mode = "fixed".into();
        let fallback = Some("默认航线".into());
        assert_eq!(configured_route(&settings, &routes, fallback.clone(), Some(0.0)).unwrap(), "北侧航线");
        for direction in [22.5, 66.0, 337.499999] {
            assert_eq!(configured_route(&settings, &routes, fallback.clone(), Some(direction)).unwrap(), "默认航线");
        }
        for missing in [None, Some("已删除航线".into()), Some("默认".into())] {
            assert!(configured_route(&settings, &routes, missing, Some(66.0)).unwrap_err().contains("默认航线"));
        }
        settings.wind_route_rules[0].route = "已删除航线".into();
        assert!(configured_route(&settings, &routes, fallback.clone(), Some(0.0)).unwrap_err().contains("不在已同步航线列表"));
        for invalid in [None, Some(f64::NAN), Some(f64::INFINITY), Some(-1.0), Some(360.0)] {
            assert_eq!(configured_route(&settings, &routes, fallback.clone(), invalid).unwrap(), "默认航线");
            for missing in [None, Some("已删除航线".into()), Some("默认".into())] {
                assert!(configured_route(&settings, &routes, missing, invalid).unwrap_err().contains("默认航线"));
            }
        }
        settings.wind_route_rules.clear();
        for direction in [None, Some(66.0), Some(f64::NAN)] {
            assert_eq!(configured_route(&settings, &routes, fallback.clone(), direction).unwrap(), "默认航线");
        }
        assert!(configured_route(&settings, &routes, Some("已删除航线".into()), None).is_err());
    }
    #[test]
    fn wind_route_configuration_requires_synced_default_but_allows_no_rules() {
        let db = db();
        let mut settings = crate::settings::Settings::default();
        settings.route_selection_mode = "wind".into();
        crate::settings::save_and_reconcile(&db, &settings, now()).unwrap();
        assert!(route_configuration_ready(&db).unwrap_err().contains("默认航线"));
        let routes = vec![FlightRoute { route_id: "1".into(), name: "默认航线".into(), update_time: 1, ..Default::default() }];
        put(&db, "flight_routes", &serde_json::to_string(&routes).unwrap()).unwrap();
        put(&db, "flight_route", "已删除航线").unwrap();
        assert!(route_configuration_ready(&db).is_err());
        put(&db, "flight_route", "默认航线").unwrap();
        assert!(route_configuration_ready(&db).is_ok());
    }
    #[test]
    fn wind_route_rules_support_platform_copy_names() {
        let routes = vec![FlightRoute { route_id: "1".into(), name: "东南航线-副本(2)".into(), update_time: 1, ..Default::default() }];
        let mut settings = crate::settings::Settings::default();
        settings.route_selection_mode = "wind".into();
        settings.wind_route_rules = vec![crate::settings::WindRouteRule { start_degrees: 0.0, end_degrees: 90.0, route: "东南航线".into() }];
        assert_eq!(configured_route(&settings, &routes, None, Some(45.0)).unwrap(), "东南航线-副本(2)");
    }
    #[test]
    fn clear_task_list_preserves_receipts_guards_and_allows_new_records() {
        let db = db();
        let mut event = new_event("2026-10-09 09:00:00".into(), Some(2.), false);
        event.status = "completed".into();
        save(&db, &event).unwrap();
        archive(&db, &event).unwrap();
        put(&db, "flight_episode", &event.observed_at).unwrap();
        put(&db, "flight_last_hour", &event.observed_at).unwrap();
        assert!(
            !clear_tasks(&db, true, 12345)
                .unwrap()
                .preserved_current_task
        );
        let visible = view(&db).unwrap();
        assert!(visible.event.is_none());
        assert!(visible.records.is_empty());
        assert_eq!(visible.tasks_cleared_at, Some(12345));
        assert_eq!(current(&db).unwrap().unwrap().id, event.id);
        assert!(setting(&db, &format!("flight_history:{}", event.id))
            .unwrap()
            .is_some());
        assert_eq!(
            setting(&db, "flight_episode").unwrap(),
            Some(event.observed_at.clone())
        );
        assert_eq!(
            setting(&db, "flight_last_hour").unwrap(),
            Some(event.observed_at.clone())
        );
        // A new task within the same observed hour must remain visible.
        event.id = uuid::Uuid::new_v4().to_string();
        save(&db, &event).unwrap();
        assert_eq!(view(&db).unwrap().event.unwrap().id, event.id);
    }
    #[test]
    fn clear_task_list_preserves_unresolved_tasks_and_clears_history() {
        for status in [
            "countdown",
            "preparing",
            "ready",
            "submitting",
            "submitted",
            "uncertain",
            "flying",
            "paused",
            "flight_error",
        ] {
            let db = db();
            let mut old = new_event("2026-10-09 08:00:00".into(), None, false);
            old.status = "completed".into();
            archive(&db, &old).unwrap();
            let mut event = new_event("2026-10-09 09:00:00".into(), None, false);
            event.status = status.into();
            event
                .weather_checks
                .push(recorded_weather("creation", true, false));
            save(&db, &event).unwrap();
            archive(&db, &event).unwrap();
            let original = setting(&db, "flight_event").unwrap();
            assert!(clear_tasks(&db, false, 12345).is_err());
            assert!(setting(&db, "flight_tasks_cleared_at").unwrap().is_none());
            for at in [12345, 12346] {
                assert!(
                    clear_tasks(&db, true, at).unwrap().preserved_current_task,
                    "{status}"
                );
                let visible = view(&db).unwrap();
                assert_eq!(visible.event.unwrap().id, event.id);
                assert!(visible.records.iter().all(|record| record.id == event.id));
                assert_eq!(visible.tasks_cleared_at, Some(at));
                assert_eq!(setting(&db, "flight_event").unwrap(), original);
                assert!(setting(&db, &format!("flight_task_hidden:{}", event.id))
                    .unwrap()
                    .is_none());
                assert!(setting(&db, &format!("flight_task_hidden:{}", old.id))
                    .unwrap()
                    .is_some());
            }
            // The preserved task can still receive completion and remain visible.
            event.status = "completed".into();
            save(&db, &event).unwrap();
            assert_eq!(view(&db).unwrap().event.unwrap().status, "completed");
        }
    }
    #[test]
    fn clearing_failed_tasks_removes_rows_and_releases_manual_launch_without_replaying() {
        for source in ["manual", "auto", "preview"] {
            let mut db = db();
            let mut event = new_event("2026-10-11 19:00:00".into(), None, source == "preview");
            event.source = source.into();
            event.status = "failed".into();
            event.error = Some("计划填写失败；未发送起飞请求".into());
            event
                .weather_checks
                .push(recorded_weather("creation", true, false));
            save(&db, &event).unwrap();
            put(&db, "flight_handled:2026-10-11 19:00:00", &event.id).unwrap();
            reading(&db, "2026-10-11 19:00:00", Some(2.));
            assert!(
                !clear_tasks(&db, true, 12345)
                    .unwrap()
                    .preserved_current_task
            );
            recover(&db).unwrap();
            let visible = view(&db).unwrap();
            assert!(visible.event.is_none());
            assert!(visible.records.is_empty());
            assert!(current(&db).unwrap().is_none());
            let receipt: Event = serde_json::from_str(
                &setting(&db, &format!("flight_history:{}", event.id))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(receipt.status, "failed");
            assert_eq!(receipt.error, event.error);
            assert_eq!(receipt.weather_checks.len(), 1);
            assert_eq!(receipt.resolved_at, Some(12345));
            assert_eq!(
                setting(&db, "flight_handled:2026-10-11 19:00:00").unwrap(),
                Some(event.id.clone())
            );
            assert!(observe_with_weather(
                &mut db,
                parse("2026-10-11 19:00:00").unwrap(),
                None
            )
            .unwrap()
            .is_none());
            if source != "preview" {
                // Clearing keeps same-hour dedup, but does not suppress a new hour.
                reading(&db, "2026-10-11 20:00:00", Some(2.));
                let next = observe_with_weather(
                    &mut db,
                    parse("2026-10-11 20:00:00").unwrap(),
                    None,
                )
                .unwrap()
                .unwrap();
                cancel(&db, &next.id).unwrap();
            }
            let next = begin_manual(&db, false).unwrap();
            assert_ne!(next.id, event.id);
            assert_eq!(view(&db).unwrap().event.unwrap().id, next.id);
        }
    }
    #[test]
    fn clear_task_list_rolls_back_visibility_if_cutoff_write_fails() {
        for status in ["completed", "failed"] {
            let db = db();
            let mut event = new_event("2026-10-09 09:00:00".into(), None, false);
            event.status = status.into();
            save(&db, &event).unwrap();
            let original = setting(&db, "flight_event").unwrap();
            db.execute_batch("CREATE TRIGGER reject_clear BEFORE INSERT ON monitor_settings WHEN NEW.key='flight_tasks_cleared_at' BEGIN SELECT RAISE(ABORT, 'test'); END;").unwrap();
            assert!(clear_tasks(&db, true, 12345).is_err());
            assert_eq!(view(&db).unwrap().event.unwrap().id, event.id);
            assert_eq!(setting(&db, "flight_event").unwrap(), original);
            assert!(setting(&db, "flight_episode").unwrap().is_none());
            assert!(setting(&db, &format!("flight_task_hidden:{}", event.id))
                .unwrap()
                .is_none());
            assert!(setting(&db, &format!("flight_history:{}", event.id))
                .unwrap()
                .is_none());
        }
    }
    pub(super) fn recorded_weather(stage: &str, allowed: bool, missing: bool) -> WeatherCheck {
        let weather = serde_json::from_value(serde_json::json!({
            "location": "泰州环境监测 Dock 3", "latitude": 32.434525, "longitude": 119.92992,
            "source": "Open-Meteo", "refreshing": false, "allowed": allowed,
            "level": if allowed { "ok" } else { "unknown" },
            "label": if allowed { "天气条件通过" } else { "暂无法判断" },
            "reasons": if allowed { vec!["无降水，风速及阵风均低于 7 m/s。"] } else { vec!["天气获取超时，请稍后重试。"] },
            "current": if missing { serde_json::Value::Null } else { serde_json::json!({
                "observedAt": 1791507300i64, "fetchedAt": 1791507600i64, "temperature": 23.9, "weatherCode": 2,
                "windSpeed": 2.73, "windGusts": 4.1, "windDirection": 90, "precipitation": 0
            }) }
        })).unwrap();
        WeatherCheck {
            checked_at: 1_791_507_600_000,
            stage: stage.into(),
            weather,
        }
    }
    #[test]
    fn task_weather_survives_failure_archive_and_manual_retry() {
        let mut db = db();
        let at = parse("2026-10-09 09:00:00").unwrap();
        reading(&db, "2026-10-09 09:00:00", Some(2.));
        let mut event = observe_with_weather(
            &mut db,
            at,
            Some(recorded_weather("creation", true, false)),
        )
        .unwrap()
        .unwrap();
        event.status = "failed".into();
        event.error = Some("等待选中航线超时".into());
        save(&db, &event).unwrap();
        let persisted = current(&db).unwrap().unwrap();
        assert_eq!(persisted.weather_checks.len(), 1);
        let raw = serde_json::to_value(&persisted).unwrap();
        assert_eq!(raw["weatherChecks"][0]["stage"], "creation");
        assert_eq!(
            raw["weatherChecks"][0]["weather"]["current"]["windSpeed"],
            2.73
        );
        let manual = begin_manual_with_weather(
            &db,
            false,
            Some(&event.id),
            false,
            Some(recorded_weather("creation", true, false)),
        )
        .unwrap();
        assert_ne!(manual.id, event.id);
        assert_eq!(manual.weather_checks.len(), 1);
        let archived: Event = serde_json::from_str(
            &setting(&db, &format!("flight_history:{}", event.id))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(serde_json::to_value(archived).unwrap(), raw);
    }
    #[test]
    fn restricted_tasks_keep_weather_and_legacy_events_load_without_a_snapshot() {
        let mut db = db();
        morning_restriction(&db);
        reading(&db, "2026-10-09 07:00:00", Some(2.));
        observe_with_weather(
            &mut db,
            parse("2026-10-09 07:00:00").unwrap(),
            Some(recorded_weather("creation", false, true)),
        )
        .unwrap();
        let event = current(&db).unwrap().unwrap();
        assert_eq!(event.status, "restricted");
        assert_eq!(event.weather_checks.len(), 1);
        assert!(!event.weather_checks[0].weather.allowed);
        let mut legacy = serde_json::to_value(event).unwrap();
        legacy.as_object_mut().unwrap().remove("weatherChecks");
        let event: Event = serde_json::from_value(legacy).unwrap();
        assert!(event.weather_checks.is_empty());
    }
    fn db() -> Connection {
        let db = crate::monitoring::connect(std::path::Path::new(":memory:")).unwrap();
        configure(&db, 1.0, 5, true);
        db
    }
    fn reading(db: &Connection, time: &str, k: Option<f64>) {
        db.execute("INSERT OR REPLACE INTO hourly_observations VALUES ('321200',?,?,NULL,'μg/m³','source','A_6','30','sync')", rusqlite::params![time,k]).unwrap();
    }
    fn reading_pm25(db: &Connection, time: &str, pm25: Option<f64>) {
        db.execute("INSERT OR REPLACE INTO hourly_observations VALUES ('321200',?,NULL,?,'μg/m³','source','A_6','30','sync')", rusqlite::params![time,pm25]).unwrap();
    }
    fn dismiss(db: &Connection) {
        let mut e = current(db).unwrap().unwrap();
        e.status = "dismissed".into();
        save(db, &e).unwrap();
    }
    fn time_receipt(event: &Event) -> serde_json::Value {
        let start = chrono::DateTime::parse_from_rfc3339("2026-09-22T20:19:00+08:00")
            .unwrap()
            .timestamp_millis();
        serde_json::json!({"url": PLAN_URL, "name": event.name, "status": "执行成功", "flightTime": {
            "startTime": start, "endTime": start + 1260000, "durationMs": 1260000, "source": "dji-plan", "precision": "minute"
        }})
    }
    #[test]
    fn automatic_flight_time_enrichment_only_queries_todays_beijing_tasks() {
        let db = db();
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-01T16:00:00Z").unwrap().to_utc();
        let mut old = new_event("2026-11-29 07:24:00".into(), None, false);
        old.status = "completed".into();
        save(&db, &old).unwrap();
        archive(&db, &old).unwrap();
        assert!(watch_target(&db, None, at).unwrap().is_none());
        assert_eq!(watch_target(&db, Some(&old.id), at).unwrap().unwrap().id, old.id);
        let mut today = new_event("2026-12-02 00:00:00".into(), None, false);
        today.status = "completed".into();
        archive(&db, &today).unwrap();
        assert_eq!(watch_target(&db, None, at).unwrap().unwrap().id, today.id);
        assert!(watch_target(&db, None, at + Duration::days(1)).unwrap().is_none());
    }

    #[test]
    fn old_partial_outcomes_skip_polling_but_open_or_uncertain_flights_stay_tracked() {
        let db = db();
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-02T12:00:00+08:00").unwrap().to_utc();
        let mut event = new_event("2026-11-29 07:00:00".into(), Some(2.0), false);
        event.status = "submitted".into();
        save(&db, &event).unwrap();
        apply_observation(&db, &event.id, &event.name, "部分执行").unwrap();
        assert!(watch_target(&db, None, at).unwrap().is_none());
        assert!(trackable(&current(&db).unwrap().unwrap()));
        assert_eq!(watch_target(&db, Some(&event.id), at).unwrap().unwrap().id, event.id);

        for state in ["submitted","flying","paused","uncertain","review_pending","flight_error"] {
            event.status = state.into();
            event.error = None;
            save(&db, &event).unwrap();
            assert_eq!(watch_target(&db, None, at).unwrap().unwrap().id, event.id);
        }
    }

    #[test]
    fn completed_flight_time_backfills_without_reopening_the_state_machine() {
        let db = db();
        let mut event = new_event("2026-09-22 20:18:24".into(), None, false);
        event.status = "completed".into();
        save(&db, &event).unwrap();
        assert!(!trackable(&event));
        assert!(needs_flight_time(
            &event,
            chrono::Utc::now().timestamp_millis()
        ));
        apply_flight_time(&db, &event.id, &event.name, &time_receipt(&event)).unwrap();
        let updated = current(&db).unwrap().unwrap();
        assert_eq!(updated.flight_time.as_ref().unwrap().duration_ms, 1260000);
        assert_eq!(updated.status, "completed");
        assert!(!needs_flight_time(
            &updated,
            chrono::Utc::now().timestamp_millis()
        ));
        apply_observation(&db, &event.id, &event.name, "执行中").unwrap();
        apply_flight_time(&db, &event.id, &event.name, &serde_json::Value::Null).unwrap();
        assert_eq!(
            current(&db).unwrap().unwrap().flight_time,
            updated.flight_time
        );
        let raw = serde_json::to_value(updated).unwrap();
        assert!(raw["flightTime"]["startTime"].as_i64().is_some());
        recover(&db).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "completed");
    }
    #[test]
    fn flight_time_late_receipt_updates_archive_not_a_new_current_task() {
        let mut db = db();
        let mut old = new_event("2026-09-22 20:18:24".into(), None, false);
        old.status = "completed".into();
        save(&db, &old).unwrap();
        let next = new_event("2026-09-23 07:00:00".into(), None, false);
        let tx = db.transaction().unwrap();
        replace_current(&tx, &next).unwrap();
        tx.commit().unwrap();
        apply_flight_time(&db, &old.id, &old.name, &time_receipt(&old)).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().id, next.id);
        assert!(current(&db).unwrap().unwrap().flight_time.is_none());
        let archived: Event = serde_json::from_str(
            &setting(&db, &format!("flight_history:{}", old.id))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(archived.flight_time.unwrap().duration_ms, 1260000);
    }
    #[test]
    fn flight_time_rejects_wrong_task_source_and_invalid_duration() {
        let db = db();
        let mut event = new_event("2026-09-22 20:18:24".into(), None, false);
        event.status = "completed".into();
        for (field, value) in [
            ("name", serde_json::json!("other")),
            ("url", serde_json::json!("https://other.test")),
            ("status", serde_json::json!("执行中")),
            ("durationMs", serde_json::json!(1)),
            ("startTime", serde_json::json!(-1)),
            ("endTime", serde_json::json!(i64::MAX)),
            ("source", serde_json::json!("planned")),
            ("precision", serde_json::json!("second")),
        ] {
            save(&db, &event).unwrap();
            let mut receipt = time_receipt(&event);
            if matches!(field, "name" | "url" | "status") {
                receipt[field] = value;
            } else {
                receipt["flightTime"][field] = value;
            }
            apply_flight_time(&db, &event.id, &event.name, &receipt).unwrap();
            let updated = current(&db).unwrap().unwrap();
            assert!(updated.flight_time.is_none(), "{field}");
            assert!(!needs_flight_time(
                &updated,
                chrono::Utc::now().timestamp_millis()
            ));
            assert_eq!(updated.status, "completed");
        }
    }
    #[test]
    fn observed_plan_status_requires_matching_event_and_explicit_completion() {
        let db = db();
        let mut event = new_event("2026-09-23 14:00:00".into(), None, false);
        event.status = "submitted".into();
        save(&db, &event).unwrap();
        recover(&db).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "submitted");
        record_check_error(&db, &event.id, &event.name, "司空暂时不可用").unwrap();
        assert_eq!(
            current(&db).unwrap().unwrap().status_check_error.as_deref(),
            Some("司空暂时不可用")
        );
        apply_observation(&db, "other", &event.name, "执行成功").unwrap();
        apply_observation(&db, &event.id, &event.name, "待执行").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "submitted");
        apply_observation(&db, &event.id, &event.name, "执行中").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "flying");
        assert!(current(&db).unwrap().unwrap().status_check_error.is_none());
        apply_observation(&db, &event.id, &event.name, "执行成功").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "completed");
        apply_observation(&db, &event.id, &event.name, "执行失败").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "completed");
    }
    #[test]
    fn latest_missing_hour_uses_the_latest_valid_exceeded_reading() {
        let mut db = db();
        let t = parse("2026-09-22 14:00:00").unwrap();
        reading(&db, "2026-09-22 11:00:00", Some(2.0));
        reading(&db, "2026-09-22 12:00:00", None);
        reading(&db, "2026-09-22 13:00:00", None);
        reading(&db, "2026-09-22 14:00:00", None);
        let event = observe(&mut db, t, true).unwrap().unwrap();
        assert_eq!(event.observed_at, "2026-09-22 11:00:00");
        assert_eq!(event.source_hour.as_deref(), Some("2026-09-22 11:00:00"));
        dismiss(&db);
        reading(&db, "2026-09-22 14:00:00", Some(2.0));
        let event = observe(&mut db, t, true).unwrap().unwrap();
        assert_eq!(event.observed_at, "2026-09-22 14:00:00");
    }
    #[test]
    fn threshold_missing_history_and_episodes() {
        let mut db = db();
        let t = parse("2026-09-22 10:00:00").unwrap();
        reading(&db, "2026-09-21 10:00:00", Some(8.));
        assert!(observe(&mut db, t, true).unwrap().is_none());
        reading(&db, "2026-09-22 09:00:00", Some(1.));
        assert!(observe(&mut db, t, true).unwrap().is_none());
        reading(&db, "2026-09-22 09:00:00", None);
        assert!(observe(&mut db, t, true).unwrap().is_none());
        reading(&db, "2026-09-22 09:00:00", Some(1.01));
        let event = observe(&mut db, t, true).unwrap().unwrap();
        assert_eq!(event.name, "钾离子超标巡查-20260922-09");
        assert!(observe(&mut db, t, true).unwrap().is_none());
        dismiss(&db);
        reading(&db, "2026-09-22 10:00:00", Some(2.));
        let next = observe(&mut db, t, true).unwrap().unwrap();
        assert_ne!(event.id, next.id);
        dismiss(&db);
        reading(&db, "2026-09-22 10:00:00", None);
        assert!(observe(&mut db, t, true).unwrap().is_none());
        reading(&db, "2026-09-22 10:00:00", Some(0.5));
        observe(&mut db, t, true).unwrap();
        reading(&db, "2026-09-22 10:00:00", Some(2.));
        assert!(observe(&mut db, t, true).unwrap().is_none());
        dismiss(&db);
        reading(&db, "2026-09-22 10:00:00", Some(0.5));
        observe(&mut db, t, true).unwrap();
        reading(&db, "2026-09-22 10:00:00", Some(2.));
        assert!(observe(&mut db, t, true).unwrap().is_none());
    }
    #[test]
    fn waiting_hour_merges_arrivals_and_dispatches_once_when_the_slot_releases() {
        let mut db = db();
        let previous = "2026-09-22 14:00:00";
        let hour = "2026-09-22 15:00:00";
        let at = parse(hour).unwrap();
        let mut old = new_event(previous.into(), Some(2.), false);
        old.source = "manual".into();
        old.status = "ready".into();
        save(&db, &old).unwrap();
        reading_pm25(&db, hour, Some(72.));
        assert!(observe(&mut db, at, true).unwrap().is_none());
        let count = |db: &Connection| db.query_row("SELECT count(*) FROM hourly_dispositions WHERE hour=?", [hour], |r| r.get::<_, i64>(0)).unwrap();
        let first = count(&db);
        assert_eq!(setting(&db, "flight_waiting_hour").unwrap().as_deref(), Some(hour));
        db.execute("UPDATE hourly_observations SET potassium=0 WHERE observed_at=?", [hour]).unwrap();
        for _ in 0..2 { assert!(observe(&mut db, at, true).unwrap().is_none()); }
        assert_eq!(count(&db), first);
        let basis: String = db.query_row("SELECT detail FROM hourly_dispositions WHERE hour=? AND subject='assessment'", [hour], |r| r.get(0)).unwrap();
        assert!(basis.contains("K⁺ 0") && basis.contains("PM2.5 72"));
        close_reviewed(&db, &old.id, "ready", true).unwrap();
        let next = observe(&mut db, at, true).unwrap().unwrap();
        assert_eq!(next.source_hour.as_deref(), Some(hour));
        assert!(observe(&mut db, at, true).unwrap().is_none());
    }

    #[test]
    fn previous_day_draft_review_blocks_pm25_until_resolved_then_rechecks_freshness() {
        for expired in [false, true] {
            let mut db = db();
            configure(&db, 1.0, 1, false);
            let previous = "2026-12-30 11:00:00";
            let hour = "2026-12-31 14:00:00";
            reading(&db, previous, Some(2.0));
            let mut old = observe(&mut db, parse(previous).unwrap(), true).unwrap().unwrap();
            require_draft_review(&mut old, "无法确认原事件是否已打开草稿".into());
            save(&db, &old).unwrap();
            record_check_error(&db, &old.id, &old.name, "司空工作页正被占用").unwrap();
            reading_pm25(&db, hour, Some(80.0));
            let at = parse(hour).unwrap() + Duration::minutes(97);
            assert!(observe(&mut db, at, true).unwrap().is_none());
            assert_eq!(setting(&db, "flight_waiting_hour").unwrap().as_deref(), Some(hour));
            handle_unmatched_status(&db, &old.id, &old.name).unwrap();
            assert!(observe(&mut db, at, true).unwrap().is_none());
            assert_eq!(current(&db).unwrap().unwrap().id, old.id);
            close_reviewed(&db, &old.id, "review_pending", true).unwrap();
            let resumed = if expired { at + Duration::hours(2) } else { at };
            let next = observe(&mut db, resumed, true).unwrap();
            if expired {
                assert!(next.is_none());
            } else {
                let next = next.unwrap();
                assert_eq!(next.name, "PM2.5超标巡查-20261231-14");
                assert_eq!(next.status, "countdown");
            }
            assert!(observe(&mut db, resumed, true).unwrap().is_none());
        }
    }

    #[test]
    fn confirmed_flight_failure_releases_slot_for_the_next_hour() {
        let first = "2026-12-02 14:00:00";
        let second = "2026-12-02 15:00:00";
        let at = parse(second).unwrap();
        for reading_arrived_before_failure in [false, true] {
            for (pm25, should_dispatch) in [(73., true), (40., false)] {
                let mut db = db();
                reading_pm25(&db, first, Some(72.));
                let mut old = observe(&mut db, parse(first).unwrap(), true).unwrap().unwrap();
                old.status = "submitted".into();
                save(&db, &old).unwrap();

                if reading_arrived_before_failure {
                    reading_pm25(&db, second, Some(73.));
                    assert!(observe(&mut db, at, true).unwrap().is_none());
                    assert_eq!(setting(&db, "flight_waiting_hour").unwrap().as_deref(), Some(second));
                }
                apply_observation(&db, &old.id, &old.name, "执行失败").unwrap();
                assert!(current(&db).unwrap().is_none());
                let archived: Event = serde_json::from_str(
                    &setting(&db, &format!("flight_history:{}", old.id)).unwrap().unwrap(),
                ).unwrap();
                assert_eq!(archived.status, "flight_error");
                assert!(archived.error.unwrap().contains("执行失败"));
                assert!(submitted_for_hour(&db, first).unwrap());
                let outcome: String = db.query_row(
                    "SELECT title FROM hourly_dispositions WHERE hour=?1 AND subject=?2 ORDER BY id DESC LIMIT 1",
                    [first, &old.id], |row| row.get(0),
                ).unwrap();
                assert!(outcome.ends_with("执飞异常 · 任务已结束"));

                if !reading_arrived_before_failure {
                    reading_pm25(&db, first, Some(74.));
                    assert!(observe(&mut db, parse(first).unwrap(), true).unwrap().is_none());
                }
                reading_pm25(&db, second, Some(pm25));
                let next = observe(&mut db, at, true).unwrap();
                assert_eq!(next.as_ref().and_then(|e| e.source_hour.as_deref()), should_dispatch.then_some(second));
                if let Some(event) = &next {
                    assert_eq!(event.status, "countdown");
                    assert_eq!(event.pm25, Some(pm25));
                } else if reading_arrived_before_failure {
                    let decision: String = db.query_row(
                        "SELECT title FROM hourly_dispositions WHERE hour=? AND subject='evaluation' ORDER BY id DESC LIMIT 1",
                        [second], |row| row.get(0),
                    ).unwrap();
                    assert_eq!(decision, "指标已恢复，结束等待");
                }
                // A repeated platform receipt for the old task may arrive after dispatch.
                apply_observation(&db, &old.id, &old.name, "执行失败").unwrap();
                assert!(observe(&mut db, at, true).unwrap().is_none());
                assert_eq!(current(&db).unwrap().map(|e| e.id), next.map(|e| e.id));
            }
        }
    }

    #[test]
    fn recovery_releases_only_a_confirmed_flight_failure_and_resumes_the_waiting_hour() {
        let first = "2026-12-02 14:00:00";
        let second = "2026-12-02 15:00:00";
        let at = parse(second).unwrap();
        for (receipt, confirmed) in [
            ("司空显示任务执行失败，请核查飞行记录。", true),
            ("任务状态查询失败，待核查", false),
        ] {
            let mut db = db();
            let mut old = new_event(first.into(), None, false);
            old.status = "submitted".into();
            save(&db, &old).unwrap();
            reading_pm25(&db, second, Some(73.));
            assert!(observe(&mut db, at, true).unwrap().is_none());
            assert_eq!(setting(&db, "flight_waiting_hour").unwrap().as_deref(), Some(second));
            old.status = "flight_error".into();
            old.error = Some(receipt.into());
            save(&db, &old).unwrap();

            recover(&db).unwrap();
            recover(&db).unwrap();
            assert_eq!(current(&db).unwrap().is_none(), confirmed);
            assert_eq!(setting(&db, &format!("flight_history:{}", old.id)).unwrap().is_some(), confirmed);
            assert!(submitted_for_hour(&db, first).unwrap());
            let next = observe(&mut db, at, true).unwrap();
            assert_eq!(next.as_ref().and_then(|e| e.source_hour.as_deref()), confirmed.then_some(second));
            assert!(observe(&mut db, at, true).unwrap().is_none());
        }
    }

    #[test]
    fn newer_normal_value_of_same_metric_closes_waiting_alert_without_replaying_it() {
        let mut db = db();
        let hour = "2026-09-22 15:00:00";
        let next = "2026-09-22 16:00:00";
        let mut old = new_event("2026-09-22 14:00:00".into(), Some(2.), false);
        old.source = "manual".into();
        old.status = "ready".into();
        save(&db, &old).unwrap();
        reading_pm25(&db, hour, Some(72.));
        observe(&mut db, parse(hour).unwrap(), true).unwrap();
        close_reviewed(&db, &old.id, "ready", true).unwrap();
        reading_pm25(&db, next, Some(0.));
        assert!(observe(&mut db, parse(next).unwrap(), true).unwrap().is_none());
        assert_eq!(setting(&db, "flight_waiting_hour").unwrap().as_deref(), Some(""));
        db.execute("UPDATE hourly_observations SET potassium=2 WHERE observed_at=?", [hour]).unwrap();
        assert!(observe(&mut db, parse(next).unwrap(), true).unwrap().is_none());
        assert!(current(&db).unwrap().is_none());
    }

    #[test]
    fn manual_and_auto_share_a_durable_claim_even_without_a_submission_receipt() {
        let mut db = db();
        let hour = &now().format("%Y-%m-%d %H:00:00").to_string();
        reading_pm25(&db, hour, Some(72.));
        let mut manual = begin_manual(&db, false).unwrap();
        assert!(claim_submission(&db, &mut manual, parse(hour).unwrap()).unwrap().is_some());
        assert!(claim_submission(&db, &mut manual, parse(hour).unwrap()).unwrap().is_none());
        recover(&db).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "uncertain");
        assert!(submitted_for_hour(&db, hour).unwrap());
        apply_observation(&db, &manual.id, &manual.name, "执行成功").unwrap();
        assert!(begin_manual(&db, false).is_err());
        assert!(observe(&mut db, parse(hour).unwrap(), true).unwrap().is_none());
        assert!(view(&db).unwrap().manual_hour_submitted);
    }

    #[test]
    fn delayed_potassium_triggers_after_normal_newer_pm25() {
        for same_hour in [true, false] {
            let mut db = db();
            configure(&db, 1.0, 5, false);
            let at = parse("2026-09-22 15:00:00").unwrap();
            reading_pm25(&db, "2026-09-22 15:00:00", Some(20.0));
            assert!(observe(&mut db, at, true).unwrap().is_none());
            let hour = if same_hour { "2026-09-22 15:00:00" } else { "2026-09-22 14:00:00" };
            if same_hour {
                db.execute("UPDATE hourly_observations SET potassium=2", []).unwrap();
            } else { reading(&db, hour, Some(2.0)); }
            let event = observe(&mut db, at, true).unwrap().unwrap();
            assert_eq!(event.source_hour.as_deref(), Some(hour));
            assert_eq!(event.potassium, Some(2.0));
            assert!(observe(&mut db, at, true).unwrap().is_none());
            dismiss(&db);
            assert!(observe(&mut db, at, true).unwrap().is_none());
        }
    }
    #[test]
    fn only_configured_metrics_trigger_and_each_has_own_freshness() {
        for potassium_enabled in [true, false] {
            let mut db = db();
            configure(&db, 1.0, 5, false);
            let mut settings = crate::settings::read(&db).unwrap();
            settings.potassium_enabled = potassium_enabled;
            settings.pm25_enabled = !potassium_enabled;
            put(&db, "workspace_settings", &serde_json::to_string(&settings).unwrap()).unwrap();
            let at = parse("2026-09-22 15:00:00").unwrap();
            reading(&db, "2026-09-22 14:00:00", Some(if potassium_enabled { 0.2 } else { 2.0 }));
            reading_pm25(&db, "2026-09-22 15:00:00", Some(if potassium_enabled { 80.0 } else { 20.0 }));
            assert!(observe(&mut db, at, true).unwrap().is_none());
            if potassium_enabled { reading(&db, "2026-09-22 14:00:00", Some(2.0)); }
            else { reading_pm25(&db, "2026-09-22 15:00:00", Some(80.0)); }
            assert!(observe(&mut db, at, true).unwrap().is_some());
        }
        let mut db = db();
        configure(&db, 1.0, 5, false);
        reading(&db, "2026-09-22 11:00:00", Some(2.0));
        reading_pm25(&db, "2026-09-22 15:00:00", Some(20.0));
        assert!(observe(&mut db, parse("2026-09-22 15:00:00").unwrap(), true).unwrap().is_none());
    }
    #[test]
    fn pm25_threshold_uses_or_rule_and_strict_boundary() {
        let mut db = db();
        configure(&db, 1.0, 5, true);
        let mut settings = crate::settings::read(&db).unwrap();
        settings.pm25_threshold = 30.0;
        put(&db, "workspace_settings", &serde_json::to_string(&settings).unwrap()).unwrap();
        let time = "2026-09-22 09:00:00";
        let at = parse("2026-09-22 10:00:00").unwrap();
        reading_pm25(&db, time, Some(30.0));
        assert!(observe(&mut db, at, true).unwrap().is_none());
        reading_pm25(&db, time, Some(30.1));
        let event = observe(&mut db, at, true).unwrap().unwrap();
        assert_eq!(event.potassium, None);
        assert_eq!(event.pm25, Some(30.1));
        assert_eq!(event.source_hour.as_deref(), Some(time));
    }
    #[test]
    fn platform_weather_verdicts_never_block_creation_and_snapshots_are_preserved() {
        for level in ["ok", "caution", "unsafe", "unknown"] {
            let mut db = db();
            let at = parse("2026-09-22 10:00:00").unwrap();
            reading(&db, "2026-09-22 09:00:00", Some(2.));
            let mut check = recorded_weather("creation", level == "ok", level == "unknown");
            check.weather.level = level.into();
            let snapshot = serde_json::to_value(&check).unwrap();
            let event = observe_with_weather(&mut db, at, Some(check)).unwrap().unwrap();
            assert_eq!(event.status, "countdown");
            assert_eq!(serde_json::to_value(&event.weather_checks[0]).unwrap(), snapshot);
            assert!(observe(&mut db, at, false).unwrap().is_none());
        }
    }
    #[test]
    fn exceedances_always_create_tasks_and_unresolved_plans_block_new_events() {
        let mut db = db();
        let t = parse("2026-09-22 10:00:00").unwrap();
        reading(&db, "2026-09-22 09:00:00", Some(2.));
        assert!(observe(&mut db, t, true).unwrap().is_some());
        reading(&db, "2026-09-22 10:00:00", Some(0.));
        observe(&mut db, t, true).unwrap();
        reading(&db, "2026-09-22 10:00:00", Some(2.));
        assert!(observe(&mut db, t, true).unwrap().is_none());
        dismiss(&db);
        assert!(observe(&mut db, t, true).unwrap().is_some());
    }
    fn configure(db: &Connection, threshold: f64, delay: u32, confirmation: bool) {
        put(db, "workspace_settings", &serde_json::json!({"potassiumThreshold":threshold,"pm25Threshold":60,"takeoffDelayMinutes":delay,"requireManualConfirmation":confirmation,"noFlyPeriods":[]}).to_string()).unwrap();
    }
    fn failed_automatic(db: &mut Connection) -> Event {
        configure(db, 0.5, 5, false);
        let time = "2026-10-08 19:00:00";
        reading(db, time, Some(0.54));
        let mut event = observe(db, parse(time).unwrap(), true).unwrap().unwrap();
        event.status = "failed".into();
        event.launch_at = None;
        event.error = Some("天气条件未通过：阵风 6.1 m/s，超过 6 m/s，需现场复核。".into());
        save(db, &event).unwrap();
        event
    }
    fn morning_restriction(db: &Connection) {
        let mut settings = crate::settings::read(db).unwrap();
        settings.no_fly_periods = crate::settings::Settings::default().no_fly_periods;
        put(
            db,
            "workspace_settings",
            &serde_json::to_string(&settings).unwrap(),
        )
        .unwrap();
    }
    #[test]
    fn deleting_no_fly_settings_refreshes_current_state_but_retains_the_skipped_hour() {
        let mut db = db();
        morning_restriction(&db);
        let time = "2026-10-09 06:00:00";
        let at = parse("2026-10-09 07:00:00").unwrap();
        reading(&db, time, Some(1.33));
        // A previous attempt may already own this hour's deduplication receipt.
        put(&db, &format!("flight_handled:{time}"), "previous-attempt").unwrap();
        observe(&mut db, at, true).unwrap();
        let record = current(&db).unwrap().unwrap();
        let mut settings = crate::settings::read(&db).unwrap();
        settings.no_fly_periods.clear();
        crate::settings::save_and_reconcile(&db, &settings, at).unwrap();
        assert!(current(&db).unwrap().is_none());
        assert!(crate::settings::read(&db)
            .unwrap()
            .no_fly_periods
            .is_empty());
        assert_eq!(
            setting(&db, &format!("flight_handled:{time}"))
                .unwrap()
                .as_deref(),
            Some("previous-attempt")
        );
        assert!(observe(&mut db, at, true).unwrap().is_none());
        crate::settings::save_and_reconcile(&db, &settings, at).unwrap();
        let records = view(&db).unwrap().records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, record.id);
        assert_eq!(records[0].error, record.error);
        assert_eq!(records[0].status, "restricted");
    }
    #[test]
    fn edited_periods_reconcile_only_when_neither_current_nor_data_time_is_restricted() {
        let mut db = db();
        morning_restriction(&db);
        reading(&db, "2026-10-09 06:00:00", Some(1.33));
        let at = parse("2026-10-09 07:00:00").unwrap();
        observe(&mut db, at, true).unwrap();
        let record = current(&db).unwrap().unwrap();
        let mut settings = crate::settings::read(&db).unwrap();
        settings.no_fly_periods.push(crate::settings::NoFlyPeriod {
            start: "12:00".into(),
            end: "13:00".into(),
        });
        crate::settings::save_and_reconcile(&db, &settings, at).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().id, record.id);
        let mut invalid = settings.clone();
        invalid.no_fly_periods[0].end = "05:00".into();
        assert!(crate::settings::save_and_reconcile(&db, &invalid, at).is_err());
        assert_eq!(crate::settings::read(&db).unwrap(), settings);
        assert_eq!(current(&db).unwrap().unwrap().id, record.id);
        settings.no_fly_periods.remove(0);
        crate::settings::save_and_reconcile(&db, &settings, at).unwrap();
        assert!(current(&db).unwrap().is_none());
        assert_eq!(view(&db).unwrap().records.len(), 1);
    }
    #[test]
    fn reading_state_repairs_an_already_saved_removal_without_affecting_active_flights() {
        let mut db = db();
        morning_restriction(&db);
        reading(&db, "2026-10-09 06:00:00", Some(1.33));
        observe(&mut db, parse("2026-10-09 07:00:00").unwrap(), true).unwrap();
        configure(&db, 1.0, 5, false);
        assert!(view(&db).unwrap().event.is_none());
        assert_eq!(view(&db).unwrap().records.len(), 1);
        for status in [
            "countdown",
            "preparing",
            "submitting",
            "submitted",
            "uncertain",
            "flying",
            "failed",
            "canceled",
        ] {
            let mut event = new_event("2026-10-09 06:00:00".into(), Some(1.33), false);
            event.status = status.into();
            save(&db, &event).unwrap();
            let settings = crate::settings::read(&db).unwrap();
            crate::settings::save_and_reconcile(&db, &settings, now()).unwrap();
            assert_eq!(view(&db).unwrap().event.unwrap().id, event.id, "{status}");
        }
    }
    #[test]
    fn restricted_hours_are_persisted_once_and_never_replayed_after_the_window() {
        let mut db = db();
        morning_restriction(&db);
        for hour in [5, 6, 7] {
            let time = format!("2026-10-09 {hour:02}:00:00");
            reading(&db, &time, Some(1.36));
            let at = parse(&time).unwrap();
            assert!(observe(&mut db, at, false).unwrap().is_none());
            let record = current(&db).unwrap().unwrap();
            assert_eq!(record.status, "restricted");
            assert!(record
                .error
                .as_deref()
                .unwrap()
                .contains("禁飞时间：05:00–08:00"));
            assert!(record.launch_at.is_none());
            assert!(observe(&mut db, at, true).unwrap().is_none());
            assert_eq!(current(&db).unwrap().unwrap().id, record.id);
        }
        assert_eq!(view(&db).unwrap().records.len(), 3);
        assert!(
            observe(&mut db, parse("2026-10-09 08:00:00").unwrap(), true)
                .unwrap()
                .is_none()
        );
        assert_eq!(current(&db).unwrap().unwrap().status, "restricted");
        reading(&db, "2026-10-09 08:00:00", Some(1.36));
        let next = observe(&mut db, parse("2026-10-09 08:00:00").unwrap(), true)
            .unwrap()
            .unwrap();
        assert_eq!(next.status, "countdown");
        assert_eq!(next.observed_at, "2026-10-09 08:00:00");
        assert_eq!(view(&db).unwrap().records.len(), 3);
    }
    #[test]
    fn countdown_is_stopped_on_entering_a_period_even_before_its_deadline() {
        let mut db = db();
        configure(&db, 1.0, 180, false);
        reading(&db, "2026-10-09 04:00:00", Some(1.36));
        let event = observe(&mut db, parse("2026-10-09 04:00:00").unwrap(), true)
            .unwrap()
            .unwrap();
        morning_restriction(&db);
        let at = (parse("2026-10-09 05:00:00").unwrap() - Duration::hours(8))
            .and_utc()
            .timestamp_millis();
        assert!(event.launch_at.unwrap() > at);
        assert!(claim_due(&db, at, 0).unwrap().is_none());
        assert_eq!(current(&db).unwrap().unwrap().status, "restricted");
        assert_eq!(setting(&db, "flight_episode").unwrap().as_deref(), Some(""));
        assert!(claim_due(&db, at + 3 * 3600000, 0).unwrap().is_none());
        assert_eq!(view(&db).unwrap().records[0].id, event.id);
    }
    #[test]
    fn manual_weather_override_cannot_bypass_no_fly_time_but_preview_still_does_not_launch() {
        let db = db();
        let at = now();
        let mut settings = crate::settings::read(&db).unwrap();
        settings.no_fly_periods = vec![crate::settings::NoFlyPeriod {
            start: (at - Duration::minutes(1)).format("%H:%M").to_string(),
            end: (at + Duration::minutes(1)).format("%H:%M").to_string(),
        }];
        put(
            &db,
            "workspace_settings",
            &serde_json::to_string(&settings).unwrap(),
        )
        .unwrap();
        assert!(begin_manual_request(&db, false, None, true)
            .unwrap_err()
            .contains("禁飞时间"));
        assert!(current(&db).unwrap().is_none());
        let preview = begin_manual_request(&db, true, None, false).unwrap();
        assert!(preview.preview);
        assert!(needs_confirmation(&preview));
    }
    #[test]
    fn forbidden_observation_is_recorded_without_overwriting_an_unresolved_flight() {
        for status in ["submitted", "uncertain", "flying", "submitting", "paused"] {
            let mut db = db();
            morning_restriction(&db);
            let mut event = new_event("2026-10-09 04:00:00".into(), Some(1.36), false);
            event.status = status.into();
            save(&db, &event).unwrap();
            reading(&db, "2026-10-09 05:00:00", Some(1.36));
            assert!(
                observe(&mut db, parse("2026-10-09 05:00:00").unwrap(), true)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(current(&db).unwrap().unwrap().id, event.id);
            assert_eq!(current(&db).unwrap().unwrap().status, status);
            assert_eq!(view(&db).unwrap().records[0].status, "restricted");
        }
    }
    #[test]
    fn new_restriction_preserves_the_failed_receipt_and_does_not_claim_normal_data() {
        let mut db = db();
        let failed = failed_automatic(&mut db);
        morning_restriction(&db);
        reading(&db, "2026-10-09 05:00:00", Some(1.36));
        observe(&mut db, parse("2026-10-09 06:00:00").unwrap(), true).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "restricted");
        assert!(view(&db)
            .unwrap()
            .records
            .iter()
            .any(|r| r.id == failed.id && r.error == failed.error));
        reading(&db, "2026-10-09 06:00:00", Some(0.2));
        observe(&mut db, parse("2026-10-09 07:00:00").unwrap(), true).unwrap();
        assert!(setting(&db, "flight_restricted:2026-10-09 06:00:00")
            .unwrap()
            .is_none());
    }
    #[test]
    fn new_normal_hour_releases_failed_automatic_task_and_night_exceedance_launches() {
        let mut db = db();
        let failed = failed_automatic(&mut db);
        configure(&db, 1.0, 5, false);
        // The failed 19:00 attempt must not block normal 20:00 data or the
        // following 22:00 exceedance, even when weather is still unsuitable.
        reading(&db, "2026-10-08 20:00:00", Some(0.74));
        assert!(
            observe(&mut db, parse("2026-10-08 21:00:00").unwrap(), false)
                .unwrap()
                .is_none()
        );
        assert!(current(&db).unwrap().is_none());
        assert_eq!(setting(&db, "flight_episode").unwrap().as_deref(), Some(""));
        let history: Event = serde_json::from_str(
            &setting(&db, &format!("flight_history:{}", failed.id))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(history.id, failed.id);
        assert_eq!(history.status, "failed");
        assert_eq!(history.error, failed.error);
        recover(&db).unwrap();
        reading(&db, "2026-10-08 22:00:00", Some(1.35));
        let at = parse("2026-10-08 23:00:00").unwrap();
        let next = observe(&mut db, at, true).unwrap().unwrap();
        assert_ne!(next.id, failed.id);
        assert_eq!(next.name, "钾离子超标巡查-20261008-22");
        assert_eq!(next.status, "countdown");
        assert_eq!(next.potassium, Some(1.35));
        assert_eq!(
            next.launch_at,
            Some((at - Duration::hours(8)).and_utc().timestamp_millis() + 300000)
        );
        assert!(observe(&mut db, at, true).unwrap().is_none());
    }
    #[test]
    fn failed_automatic_retries_only_on_new_hour_and_keeps_old_hour_handled() {
        let mut db = db();
        let failed = failed_automatic(&mut db);
        let at = parse("2026-10-08 20:00:00").unwrap();
        reading(&db, "2026-10-08 19:00:00", Some(1.36));
        assert!(observe(&mut db, at, true).unwrap().is_none());
        assert_eq!(current(&db).unwrap().unwrap().id, failed.id);
        reading(&db, "2026-10-08 20:00:00", Some(1.36));
        let next = observe(&mut db, at, true).unwrap().unwrap();
        assert_ne!(next.id, failed.id);
        assert_eq!(
            setting(&db, "flight_handled:2026-10-08 19:00:00")
                .unwrap()
                .as_deref(),
            Some(failed.id.as_str())
        );
        assert_eq!(
            setting(&db, "flight_handled:2026-10-08 20:00:00")
                .unwrap()
                .as_deref(),
            Some(next.id.as_str())
        );
        assert!(observe(&mut db, at, true).unwrap().is_none());
    }
    fn retryable_failure(db: &mut Connection) -> Event {
        let failed = failed_automatic(db);
        let mut event = failed;
        event.error = Some("司空填写超时；计划填写回执不匹配；未发送起飞请求。".into());
        // The first automatic attempt is number one; failures keep the count.
        event.attempt = 1;
        // Every retry re-reads the trigger, so the source hour must look fresh
        // in the same local format the monitor stores it in.
        use chrono::Timelike;
        let fresh = (now() - Duration::minutes(now().minute() as i64 + 1))
            .with_minute(0).unwrap().with_second(0).unwrap()
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        reading(db, &fresh, Some(0.54));
        event.source_hour = Some(fresh.clone());
        event.error = Some("司空填写超时；计划填写回执不匹配；未发送起飞请求。".into());
        event.retry_at = Some(chrono::Utc::now().timestamp_millis());
        save(db, &event).unwrap();
        event
    }
    #[test]
    fn slow_entry_wait_survives_restart_without_spending_attempts_and_stops_on_cancel() {
        let mut db = db();
        let mut event = failed_automatic(&mut db);
        event.attempt = AUTOMATIC_ATTEMPTS;
        event.error = Some("等待新建计划入口超时，已停止填写；已达自动重试上限（3 次），请人工核验。".into());
        save(&db, &event).unwrap();
        recover(&db).unwrap();
        let waiting = current(&db).unwrap().unwrap();
        assert_eq!(waiting.status, "preparing");
        assert_eq!(waiting.id, event.id);
        assert!(waiting.retry_at.is_some());

        let local = parse(event.source_hour.as_deref().unwrap()).unwrap();
        let start = (local - Duration::hours(8)).and_utc().timestamp_millis();
        let mut waiting = waiting;
        waiting.retry_at = Some(start);
        save(&db, &waiting).unwrap();
        for n in 0..6 {
            recover(&db).unwrap();
            let at = start + n * ENTRY_PROBE_MS;
            let next = claim_due(&db, at, at).unwrap().unwrap();
            assert_eq!(next.id, event.id);
            assert_eq!(next.attempt, AUTOMATIC_ATTEMPTS);
            assert!(claim_due(&db, at + 1, at).unwrap().is_none());
        }
        cancel(&db, &event.id).unwrap();
        recover(&db).unwrap();
        assert!(claim_due(&db, start + 7 * ENTRY_PROBE_MS, 0).unwrap().is_none());
        assert_eq!(current(&db).unwrap().unwrap().retry_at, None);
    }

    #[test]
    fn waiting_keeps_manual_intent_and_revalidates_the_automatic_trigger() {
        let mut db = db();
        let mut automatic = failed_automatic(&mut db);
        let local = parse(automatic.source_hour.as_deref().unwrap()).unwrap();
        let due = (local - Duration::hours(8)).and_utc().timestamp_millis();
        for (source, preview, confirmation) in [("manual", false, false), ("preview", true, true), ("auto", false, true)] {
            let mut event = automatic.clone();
            event.source = source.into();
            event.preview = preview;
            event.manual_confirmation = Some(confirmation);
            event.status = "preparing".into();
            event.retry_at = Some(due);
            save(&db, &event).unwrap();
            recover(&db).unwrap();
            let resumed = claim_due(&db, due, due).unwrap().unwrap();
            assert_eq!(needs_confirmation(&resumed), confirmation);
            assert_eq!(resumed.id, event.id);
        }
        automatic.status = "preparing".into();
        automatic.retry_at = Some(due);
        save(&db, &automatic).unwrap();
        let mut prepared = claim_due(&db, due, due).unwrap().unwrap();
        // A newer normal observation arriving while the form or review is open
        // must still prevent a final claim for the old source hour.
        reading(&db, "2026-10-08 20:00:00", Some(0.1));
        assert!(cancel_obsolete_wait(&db, &mut prepared, local + Duration::hours(1)).unwrap());
        assert!(claim_submission(&db, &mut prepared, local).unwrap().is_none());
        assert!(!submitted_for_hour(&db, automatic.source_hour.as_deref().unwrap()).unwrap());
    }

    #[test]
    fn only_same_event_unsubmitted_wait_receipts_can_resume_preparation() {
        let event = new_event("2026-10-08 19:00:00".into(), Some(2.), false);
        let wait = serde_json::json!({"status":"waiting_for_entry","submitted":false,
            "waitingForEntry":true,"eventId":event.id,"name":event.name});
        assert_eq!(preparation_outcome(&wait, &event), Ok(Preparation::WaitingForEntry));
        for (key, value) in [("eventId", serde_json::json!("other")), ("name", serde_json::json!("other")),
            ("submitted", serde_json::json!(true)), ("waitingForEntry", serde_json::json!(false))] {
            let mut invalid = wait.clone();
            invalid[key] = value;
            assert!(preparation_outcome(&invalid, &event).is_err());
        }
        assert!(!legacy_entry_timeout("提交期间客户端中断，请到司空核查，勿重复起飞。"));
    }

    #[test]
    fn form_wait_survives_restart_on_the_same_event_and_rejects_foreign_receipts() {
        let mut db = db();
        let mut event = failed_automatic(&mut db);
        event.status = "preparing".into();
        event.draft_phase = DraftPhase::Requested;
        let local = parse(event.source_hour.as_deref().unwrap()).unwrap();
        let at = (local - Duration::hours(8)).and_utc().timestamp_millis();
        let receipt = serde_json::json!({"status":"waiting_for_form", "submitted":false,
            "eventId":event.id, "name":event.name, "detail":"等待原草稿控件"});
        assert!(!apply_preparation_receipt(&mut event, Ok(receipt.clone()), at));
        assert_eq!(event.error.as_deref(), Some("等待原草稿控件"));
        assert_eq!(event.retry_at, Some(at + TRANSIENT_RETRY_MS));
        save(&db, &event).unwrap();
        recover(&db).unwrap();
        assert!(claim_due(&db, at, at).unwrap().is_none());
        let due = claim_due(&db, at + TRANSIENT_RETRY_MS, at).unwrap().unwrap();
        assert_eq!((due.id.as_str(), due.attempt, due.draft_phase), (event.id.as_str(), event.attempt, DraftPhase::FormEntered));
        mark_preparation_delivered(&db, &due.id).unwrap();
        let mut interrupted = current(&db).unwrap().unwrap();
        assert_eq!(interrupted.draft_phase, DraftPhase::FormEntered);
        reading(&db, "2026-10-08 20:00:00", Some(2.));
        assert!(cancel_obsolete_wait(&db, &mut interrupted, local + Duration::hours(1)).unwrap());
        assert_eq!(interrupted.status, "review_pending");
        assert_eq!(interrupted.draft_phase, DraftPhase::ReviewRequired);
        assert!(observe(&mut db, local + Duration::hours(1), true).unwrap().is_none());
        assert!(claim_submission(&db, &mut interrupted, local).unwrap().is_none());
        for status in ["waiting_for_form", "review_required"] {
            for key in ["eventId", "name", "submitted", "detail"] {
                let mut invalid = receipt.clone();
                invalid["status"] = status.into();
                invalid.as_object_mut().unwrap().remove(key);
                assert!(preparation_outcome(&invalid, &event).is_err());
            }
        }
        let wrong_ready = serde_json::json!({"status":"ready","submitted":false,
            "eventId":"other","name":event.name,"url":format!("{PLAN_URL}/create-plan")});
        assert!(preparation_outcome(&wrong_ready, &event).is_err());
    }

    #[test]
    fn workspace_release_requires_a_known_closed_or_replaced_draft() {
        let db = db();
        let mut event = new_event("2026-10-08 19:00:00".into(), None, false);
        assert!(!draft_workspace_releasable(&db, &event.id).unwrap());
        for (status, release) in [("preparing", false), ("ready", false), ("review_pending", false),
            ("submitting", false), ("uncertain", false), ("flight_error", false), ("submitted", true),
            ("flying", true), ("completed", true), ("canceled", true)] {
            event.status = status.into();
            save(&db, &event).unwrap();
            assert_eq!(draft_workspace_releasable(&db, &event.id).unwrap(), release, "{status}");
        }
        event.status = "not_flown".into();
        event.error = Some("司空平台天气阻飞：风速过高；未继续执行".into());
        save(&db, &event).unwrap();
        assert!(!draft_workspace_releasable(&db, &event.id).unwrap());
        close_reviewed(&db, &event.id, "not_flown", true).unwrap();
        assert!(draft_workspace_releasable(&db, &event.id).unwrap());
        assert!(!draft_workspace_releasable(&db, "another-installation").unwrap());
        let wait = serde_json::json!({"status":"waiting_for_draft","eventId":event.id,"name":event.name,"detail":"原草稿正在核查"});
        assert!(is_draft_wait(&wait, &event));
        for field in ["eventId", "name", "detail"] {
            let mut invalid = wait.clone();
            invalid[field] = "".into();
            assert!(!is_draft_wait(&invalid, &event));
        }
    }

    #[test]
    fn first_preparation_queued_behind_media_rechecks_its_source_before_delivery() {
        let mut db = db();
        let mut event = failed_automatic(&mut db);
        event.status = "preparing".into();
        save(&db, &event).unwrap();
        let at = parse(event.source_hour.as_deref().unwrap()).unwrap();
        authorize_preflight(&db, &event.id, at, true, false).unwrap();
        assert!(current(&db).unwrap().unwrap().workspace_delayed);
        reading(&db, "2026-10-08 20:00:00", Some(0.0));
        assert!(authorize_preflight(&db, &event.id, at + Duration::hours(1), true, true).is_err());
        assert_eq!(current(&db).unwrap().unwrap().status, "canceled");
        assert!(mark_preparation_delivered(&db, &event.id).is_err());
    }

    #[test]
    fn resuming_the_same_draft_keeps_its_original_route_identity() {
        let db = db();
        let route = |name: &str, id: &str| FlightRoute {
            route_id: id.into(), name: name.into(), update_time: 0,
            folder_path: vec![RouteFolder { name: "目录".into(), id: "folder".into() }],
        };
        let original = route("原航线", "old-id");
        let other = route("新航线", "new-id");
        put(&db, "flight_route", &other.selection()).unwrap();
        put(&db, "flight_routes", &serde_json::to_string(&[&original, &other]).unwrap()).unwrap();
        let mut event = new_event("2026-10-08 19:00:00".into(), None, true);
        assert_eq!(preparation_route(&db, &event, None).unwrap(), other);
        event.route = Some(original.selection());
        event.draft_route_id = Some(original.route_id.clone());
        event.draft_phase = DraftPhase::Requested;
        assert_eq!(preparation_route(&db, &event, None).unwrap(), original);
        let replacement = route("原航线", "different-id");
        put(&db, "flight_routes", &serde_json::to_string(&[replacement, other]).unwrap()).unwrap();
        assert!(preparation_route(&db, &event, None).is_err());
    }

    #[test]
    fn restart_distinguishes_a_queued_request_from_delivery_and_legacy_unopened_entry() {
        let db = db();
        let mut event = new_event("2026-10-08 19:00:00".into(), None, true);
        event.route = Some("测试航线".into());
        save(&db, &event).unwrap();
        recover(&db).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().draft_phase, DraftPhase::New);
        // A single old timeout receipt proves that its first entry click never happened.
        event.status = "failed".into();
        event.error = Some("等待新建计划入口超时，已停止填写".into());
        save(&db, &event).unwrap();
        recover(&db).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().draft_phase, DraftPhase::LegacyEntryUnopened);
        mark_preparation_delivered(&db, &event.id).unwrap();
        recover(&db).unwrap();
        let resumed = current(&db).unwrap().unwrap();
        assert_eq!(resumed.draft_phase, DraftPhase::Requested);
        assert_eq!(resumed.id, event.id);
        assert!(needs_confirmation(&resumed));
        cancel(&db, &event.id).unwrap();
        assert!(mark_preparation_delivered(&db, &event.id).is_err());
    }

    #[test]
    fn draft_review_is_read_only_until_resolved_and_preview_cannot_submit() {
        for preview in [false, true] {
            let mut db = db();
            let mut event = failed_automatic(&mut db);
            event.status = "preparing".into();
            event.preview = preview;
            if preview { event.source = "preview".into(); }
            let receipt = serde_json::json!({"status":"review_required","submitted":false,
                "eventId":event.id,"name":event.name,"detail":"原计划草稿已被替换"});
            assert!(!apply_preparation_receipt(&mut event, Ok(receipt), 100));
            assert_eq!(event.status, "review_pending");
            assert_eq!(event.draft_phase, DraftPhase::ReviewRequired);
            assert_eq!(event.error.as_deref(), Some("原计划草稿已被替换"));
            assert!(event.retry_at.is_none());
            save(&db, &event).unwrap();
            recover(&db).unwrap();
            let next = "2026-10-08 20:00:00";
            reading(&db, next, Some(2.));
            assert!(observe(&mut db, parse(next).unwrap(), true).unwrap().is_none());
            assert_eq!(current(&db).unwrap().unwrap().id, event.id);
            assert!(claim_due(&db, 200, 0).unwrap().is_none());
            assert!(claim_submission(&db, &mut event, now()).unwrap().is_none());
            assert!(begin_manual_request(&db, false, Some(&event.id), false).is_err());
            assert_eq!(trackable(&event), !preview);
            close_reviewed(&db, &event.id, "review_pending", true).unwrap();
            assert!(current(&db).unwrap().is_none());
            assert!(!submitted_for_hour(&db, event.source_hour.as_deref().unwrap()).unwrap());
        }
    }

    #[test]
    fn automatic_failure_before_sending_retries_the_same_hour_with_a_bounded_count() {
        let mut db = db();
        let failed = retryable_failure(&mut db);
        let at = chrono::Utc::now().timestamp_millis();
        let first = claim_due(&db, at, 0).unwrap().unwrap();
        assert_ne!(first.id, failed.id);
        assert_eq!(first.status, "preparing");
        assert_eq!(first.attempt, 2);
        assert_eq!(first.source_hour, failed.source_hour);
        assert_eq!(first.name, failed.name);
        assert_eq!(first.retried_event_id.as_deref(), Some(failed.id.as_str()));
        // The released attempt keeps its receipt, the hour keeps one owner.
        assert!(setting(&db, &format!("flight_history:{}", failed.id)).unwrap().is_some());
        assert!(current(&db).unwrap().is_none_or(|e| e.id == first.id));
        // The retry is a new attempt, not a new hour: it must not re-trigger a
        // second evaluation for the same source hour.
        assert!(observe(&mut db, now(), true).unwrap().is_none());

        // A second failure within the same hour retries again...
        let mut second = current(&db).unwrap().unwrap();
        second.status = "failed".into();
        second.retry_at = Some(at);
        save(&db, &second).unwrap();
        let third = claim_due(&db, at, 0).unwrap().unwrap();
        assert_eq!(third.attempt, 3);
        // ...until the persisted limit is reached.
        let mut third = third;
        third.status = "failed".into();
        third.retry_at = Some(at);
        save(&db, &third).unwrap();
        assert!(claim_due(&db, at, 0).unwrap().is_none());
        assert_eq!(current(&db).unwrap().unwrap().attempt, 3);
    }
    #[test]
    fn retries_stop_when_the_hour_is_no_longer_the_exceeding_one() {
        // A newer, normal hour ends the same-hour retry: the trigger no longer
        // applies and the operator must see the failure instead.
        let mut db = db();
        let failed = retryable_failure(&mut db);
        let at = chrono::Utc::now().timestamp_millis();
        // Raising the threshold makes the same stored hour no longer exceed it.
        let mut settings = crate::settings::read(&db).unwrap();
        settings.potassium_threshold = 0.9;
        crate::settings::save_and_reconcile(&db, &settings, now()).unwrap();
        assert!(claim_due(&db, at, 0).unwrap().is_none());
        assert_eq!(current(&db).unwrap().unwrap().id, failed.id);
        assert!(current(&db).unwrap().unwrap().retry_at.is_none());
    }
    #[test]
    fn a_failure_that_may_have_been_sent_is_never_automatically_retried() {
        let mut db = db();
        let mut event = failed_automatic(&mut db);
        event.error = Some("提交回执不确定，请到司空核查；不会自动重试。".into());
        event.status = "uncertain".into();
        save(&db, &event).unwrap();
        let at = chrono::Utc::now().timestamp_millis();
        assert!(claim_due(&db, at, 0).unwrap().is_none());
        // Manual mode never retries automatically either.
        let mut manual = super::tests::db();
        let mut failed = retryable_failure(&mut manual);
        configure(&manual, 0.5, 5, true);
        failed.attempt = 1;
        failed.manual_confirmation = Some(true);
        save(&manual, &failed).unwrap();
        assert!(claim_due(&manual, at, 0).unwrap().is_none());
    }
    #[test]
    fn claim_due_defensively_rechecks_an_old_deadline_if_startup_recovery_was_bypassed() {
        let mut db = db();
        configure(&db, 0.5, 5, false);
        let time = "2026-10-08 19:00:00";
        reading(&db, time, Some(0.54));
        let event = observe(&mut db, parse(time).unwrap(), true).unwrap().unwrap();
        let deadline = event.launch_at.unwrap();
        // Claimed by a process that started after the deadline was armed.
        let claimed = claim_due(&db, deadline, deadline + 30 * 60 * 1000).unwrap().unwrap();
        assert_ne!(claimed.id, event.id);
        assert_eq!(claimed.source_hour, event.source_hour);
        assert_eq!(claimed.status, "preparing");
        assert_eq!(claimed.attempt, 2);
    }
    #[test]
    fn legacy_review_overlay_failure_keeps_the_original_draft_under_review() {
        let mut db = db();
        let mut failed = failed_automatic(&mut db);
        failed.error = Some("司空核对面板状态缺失，未自动确认".into());
        save(&db, &failed).unwrap();
        let at = parse("2026-10-08 19:00:00").unwrap();
        recover(&db).unwrap();
        assert!(observe(&mut db, at, true).unwrap().is_none());
        let pending = current(&db).unwrap().unwrap();
        assert_eq!(pending.id, failed.id);
        assert_eq!(pending.status, "review_pending");
        assert!(setting(&db, &format!("flight_history:{}", failed.id)).unwrap().is_none());
        assert!(auto_handled_for_hour(&db, failed.source_hour.as_deref().unwrap()).unwrap());
    }
    #[test]
    fn released_failure_creates_next_hour_even_when_weather_is_unavailable() {
        let mut db = db();
        failed_automatic(&mut db);
        let time = "2026-10-08 20:00:00";
        let at = parse(time).unwrap();
        reading(&db, time, Some(1.36));
        let next = observe(&mut db, at, false).unwrap().unwrap();
        assert_eq!(next.weather_checks[0].weather.level, "unknown");
        assert!(serde_json::to_value(&next.weather_checks[0]).unwrap()["weather"]["current"].is_null());
        assert!(observe(&mut db, at, true).unwrap().is_none());
    }
    #[test]
    fn missing_expired_or_future_hours_do_not_release_a_failure() {
        for (time, k) in [
            ("2026-10-08 20:00:00", None),
            ("2026-10-08 20:00:00", Some(1.36)),
            ("2026-10-09 06:00:00", Some(1.36)),
        ] {
            let mut db = db();
            let failed = failed_automatic(&mut db);
            reading(&db, time, k);
            assert!(
                observe(&mut db, parse("2026-10-09 05:00:00").unwrap(), true)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(current(&db).unwrap().unwrap().id, failed.id);
            assert!(setting(&db, &format!("flight_history:{}", failed.id))
                .unwrap()
                .is_none());
        }
    }
    #[test]
    fn new_valid_hour_retires_unsubmitted_automatic_drafts_even_after_prior_assessment() {
        let old_hour = "2026-11-11 13:00:00";
        let new_hour = "2026-12-01 20:00:00";
        for status in ["ready", "review_pending"] {
            for value in [0.0, 73.0] {
                let mut db = db();
                let mut old = new_event(old_hour.into(), None, false);
                old.status = status.into();
                old.status_check_error = Some("司空列表未识别到该任务状态".into());
                save(&db, &old).unwrap();
                reading_pm25(&db, old_hour, Some(73.0));
                observe(&mut db, parse(old_hour).unwrap(), true).unwrap();
                assert_eq!(current(&db).unwrap().unwrap().id, old.id);
                reading_pm25(&db, new_hour, Some(value));
                let at = parse(new_hour).unwrap();
                let reading = latest_trigger(&db, &crate::settings::read(&db).unwrap(), at).unwrap().unwrap();
                let tx = db.transaction().unwrap();
                retire_older_draft(&tx, &reading).unwrap();
                tx.commit().unwrap();
                assert!(current(&db).unwrap().is_none());
                let archived: Event = serde_json::from_str(&setting(&db, &format!("flight_history:{}", old.id)).unwrap().unwrap()).unwrap();
                assert_eq!(archived.status, "canceled");
                assert_eq!(archived.status_check_error, old.status_check_error);
                assert!(auto_handled_for_hour(&db, old_hour).unwrap());
                let next = observe(&mut db, at, true).unwrap();
                assert_eq!(next.as_ref().and_then(|e| e.source_hour.as_deref()), (value == 73.0).then_some(new_hour));
                assert!(observe(&mut db, at, true).unwrap().is_none());
            }
        }
    }
    #[test]
    fn new_hour_does_not_replace_active_or_uncertain_tasks_of_any_source() {
        for source in ["auto", "manual", "preview"] {
            for status in [
                "countdown",
                "preparing",
                "ready",
                "review_pending",
                "submitting",
                "submitted",
                "uncertain",
                "flying",
                "paused",
                "flight_error",
            ] {
                if source == "auto" && matches!(status, "ready" | "review_pending") { continue; }
                let mut db = db();
                let mut event = failed_automatic(&mut db);
                event.source = source.into();
                event.preview = source == "preview";
                event.status = status.into();
                save(&db, &event).unwrap();
                reading(&db, "2026-10-08 20:00:00", Some(1.36));
                assert!(
                    observe(&mut db, parse("2026-10-08 20:00:00").unwrap(), true)
                        .unwrap()
                        .is_none(),
                    "{source}/{status}"
                );
                let actual = current(&db).unwrap().unwrap();
                assert_eq!(actual.id, event.id, "{source}/{status}");
                assert_eq!(actual.status, event.status, "{source}/{status}");
            }
        }
    }
    fn failed_at(db: &Connection, source: &str, time: &str) -> Event {
        let mut event = new_event(time.into(), None, source == "preview");
        event.source = source.into();
        event.status = "failed".into();
        event.error = Some("客户端中断，未发送起飞请求；请核查原计划。".into());
        event
            .weather_checks
            .push(recorded_weather("creation", true, false));
        save(db, &event).unwrap();
        event
    }
    #[test]
    fn next_valid_hour_releases_all_pre_submission_failures_and_preserves_receipts() {
        for source in ["auto", "manual", "preview", ""] {
            let mut db = db();
            configure(&db, 1.0, 5, false);
            let failed = failed_at(
                &db,
                source,
                if source == "auto" {
                    "2026-10-13 23:00:00"
                } else {
                    "2026-10-13 23:27:11"
                },
            );
            let original = serde_json::to_value(&failed).unwrap();
            put(
                &db,
                "flight_handled:2026-10-13 23:00:00",
                "prior-auto-attempt",
            )
            .unwrap();
            // Advancing wall time alone, or receiving late values in the same
            // source hour, must not replay that hour.
            {
                let time = "2026-10-13 23:00:00";
                reading(&db, time, Some(2.));
                assert!(
                    observe(&mut db, parse("2026-10-14 01:00:00").unwrap(), true)
                        .unwrap()
                        .is_none(),
                    "{source}"
                );
                assert_eq!(current(&db).unwrap().unwrap().id, failed.id);
            }
            recover(&db).unwrap();
            reading(&db, "2026-10-14 00:00:00", Some(2.));
            // The new hour can proceed with a recorded weather failure.
            let next = observe(&mut db, parse("2026-10-14 01:00:00").unwrap(), false)
                .unwrap().unwrap();
            let archived: serde_json::Value = serde_json::from_str(
                &setting(&db, &format!("flight_history:{}", failed.id))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(archived, original);
            assert_eq!(
                setting(&db, "flight_handled:2026-10-13 23:00:00")
                    .unwrap()
                    .as_deref(),
                Some("prior-auto-attempt")
            );
            assert_eq!(next.source, "auto");
            assert_eq!(next.status, "countdown");
            assert_ne!(next.id, failed.id);
            assert!(
                observe(&mut db, parse("2026-10-14 01:00:00").unwrap(), true)
                    .unwrap()
                    .is_none()
            );
        }
    }
    #[test]
    fn manual_failure_rollover_honors_missing_data_normal_values_and_no_fly_hours() {
        for (time, value, restricted) in [
            ("2026-10-14 00:00:00", Some(0.5), false),
            ("2026-10-14 00:00:00", None, false),
            ("2026-10-14 05:00:00", Some(2.), true),
        ] {
            let mut db = db();
            morning_restriction(&db);
            let failed = failed_at(&db, "manual", "2026-10-13 23:27:11");
            reading(&db, time, value);
            assert!(observe(&mut db, parse(time).unwrap(), true)
                .unwrap()
                .is_none());
            let event = current(&db).unwrap();
            if value.is_none() {
                assert_eq!(event.unwrap().id, failed.id);
            } else {
                assert!(setting(&db, &format!("flight_history:{}", failed.id))
                    .unwrap()
                    .is_some());
                if restricted {
                    assert_eq!(event.unwrap().status, "restricted");
                } else {
                    assert!(event.is_none());
                }
            }
        }
    }
    #[test]
    fn failed_task_rollover_is_atomic_when_archival_fails() {
        let mut db = db();
        let failed = failed_at(&db, "manual", "2026-10-13 23:27:11");
        reading(&db, "2026-10-14 00:00:00", Some(2.));
        db.execute_batch("CREATE TRIGGER reject_archive BEFORE INSERT ON monitor_settings WHEN NEW.key LIKE 'flight_history:%' BEGIN SELECT RAISE(ABORT, 'fixture archive failure'); END;").unwrap();
        assert!(observe(&mut db, parse("2026-10-14 00:00:00").unwrap(), true).is_err());
        assert_eq!(current(&db).unwrap().unwrap().id, failed.id);
        assert!(setting(&db, "flight_handled:2026-10-14 00:00:00")
            .unwrap()
            .is_none());
    }
    #[test]
    fn consecutive_hours_survive_restart_weather_failure_and_completion() {
        let path =
            std::env::temp_dir().join(format!("hourly-flights-{}.sqlite3", uuid::Uuid::new_v4()));
        let mut db = crate::monitoring::connect(&path).unwrap();
        let mut settings = crate::settings::Settings::default();
        settings.no_fly_periods.clear();
        put(
            &db,
            "workspace_settings",
            &serde_json::to_string(&settings).unwrap(),
        )
        .unwrap();
        for hour in 0..24 {
            let time = format!("2026-10-11 {hour:02}:00:00");
            let at = parse(&time).unwrap();
            reading(&db, &time, Some(2.));
            // A failed weather read is recorded and does not suppress this hour.
            let event = observe(&mut db, at, false).unwrap().unwrap();
            assert_eq!(event.observed_at, time);
            assert!(observe(&mut db, at, true).unwrap().is_none());
            let mut finished = event.clone();
            match hour % 4 {
                0 => {
                    finished.status = "submitted".into();
                    save(&db, &finished).unwrap();
                    apply_observation(&db, &event.id, &event.name, "执行成功").unwrap();
                }
                1 => {
                    finished.status = "uncertain".into();
                    save(&db, &finished).unwrap();
                    record_check_error(
                        &db,
                        &event.id,
                        &event.name,
                        "司空平台天气阻飞：风速过高；未继续执行",
                    )
                    .unwrap();
                }
                2 => {
                    finished.status = "failed".into();
                    save(&db, &finished).unwrap();
                }
                _ => {
                    cancel(&db, &event.id).unwrap();
                }
            }
            drop(db);
            db = crate::monitoring::connect(&path).unwrap();
            recover(&db).unwrap();
            assert!(observe(&mut db, at, true).unwrap().is_none());
        }
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM monitor_settings WHERE key LIKE 'flight_handled:%'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            24
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM monitor_settings WHERE key LIKE 'flight_history:%'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            23
        );
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn countdown_claim_cancel_and_persisted_episode() {
        let mut db = db();
        configure(&db, 1.0, 5, false);
        let t = parse("2026-09-22 10:00:00").unwrap();
        reading(&db, "2026-09-22 09:00:00", Some(2.));
        let event = observe(&mut db, t, true).unwrap().unwrap();
        let due = (t - Duration::hours(8)).and_utc().timestamp_millis() + 300000;
        assert_eq!(event.launch_at, Some(due));
        assert!(claim_due(&db, due - 1, 0).unwrap().is_none());
        assert!(cancel(&db, "stale-id").is_err());
        cancel(&db, &event.id).unwrap();
        assert!(claim_due(&db, due + 1000, 0).unwrap().is_none());
        assert!(observe(&mut db, t, true).unwrap().is_none());
        // Cancellation must not block an intentional manual flight even without K+.
        let manual = begin_manual(&db, false).unwrap();
        assert_eq!(manual.source, "manual");
        assert!(manual.potassium.is_none());
        assert!(begin_manual(&db, false).is_err());
        cancel(&db, &manual.id).unwrap();
        assert!(terminal(&current(&db).unwrap().unwrap()));
    }
    #[test]
    fn canceling_real_tasks_suppresses_later_automatic_dispatch_but_preview_does_not() {
        for preview in [false, true] {
            let mut db = db();
            let t = parse("2026-09-22 10:00:00").unwrap();
            let time = "2026-09-22 09:00:00";
            reading(&db, time, Some(2.));
            let manual = begin_manual_at(&db, preview, None, false, None, t).unwrap();
            // An active task prevents concurrent flights, but must not consume
            // the automatic trigger when a sync observes the same exceedance.
            assert!(observe(&mut db, t, true).unwrap().is_none());
            cancel(&db, &manual.id).unwrap();
            recover(&db).unwrap();
            assert!(setting(&db, "flight_episode").unwrap().is_none());
            let next = observe(&mut db, t, true).unwrap();
            assert_eq!(next.is_some(), preview);
            assert!(setting(&db, &format!("flight_handled:{time}")).unwrap().is_some());
        }
    }
    #[test]
    fn manual_cancellation_preserves_an_already_canceled_automatic_episode() {
        let mut db = db();
        let t = parse("2026-09-22 10:00:00").unwrap();
        let time = "2026-09-22 09:00:00";
        reading(&db, time, Some(2.));
        let automatic = observe(&mut db, t, true).unwrap().unwrap();
        cancel(&db, &automatic.id).unwrap();
        let manual = begin_manual(&db, false).unwrap();
        cancel(&db, &manual.id).unwrap();
        recover(&db).unwrap();
        assert_eq!(
            setting(&db, "flight_episode").unwrap().as_deref(),
            Some(time)
        );
        assert_eq!(
            setting(&db, &format!("flight_handled:{time}"))
                .unwrap()
                .as_deref(),
            Some(automatic.id.as_str())
        );
        assert!(observe(&mut db, t, true).unwrap().is_none());
        reading(&db, "2026-09-22 10:00:00", Some(2.));
        let next = observe(&mut db, t, true).unwrap().unwrap();
        assert_eq!(next.source, "auto");
        cancel(&db, &next.id).unwrap();
        reading(&db, "2026-09-22 10:00:00", Some(0.5));
        observe(&mut db, t, true).unwrap();
        reading(&db, "2026-09-22 10:00:00", Some(2.));
        assert!(observe(&mut db, t, true).unwrap().is_none());
    }
    #[test]
    fn manual_flights_can_share_the_same_latest_hourly_observation() {
        let db = db();
        let hour = "2026-09-22 15:00:00";
        reading(&db, "2026-09-22 14:00:00", Some(2.0));
        db.execute(
            "INSERT OR REPLACE INTO hourly_observations VALUES ('321200',?,?,?,'μg/m³','source','A_6','30','sync')",
            rusqlite::params!["2026-09-22 15:00:00", Option::<f64>::None, Some(15.0_f64)],
        )
        .unwrap();
        let first = begin_manual_at(&db, false, None, false, None, parse(hour).unwrap()).unwrap();
        assert_eq!(first.source_hour.as_deref(), Some(hour));
        cancel(&db, &first.id).unwrap();
        let second = begin_manual_at(&db, false, None, false, None, parse(hour).unwrap()).unwrap();
        assert_eq!(second.source_hour.as_deref(), Some(hour));
        assert_ne!(first.id, second.id);
        let archived: Event = serde_json::from_str(
            &setting(&db, &format!("flight_history:{}", first.id))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(archived.source_hour.as_deref(), Some(hour));
    }
    #[test]
    fn automatic_history_binding_prevents_replay_when_legacy_marker_is_missing() {
        let mut db = db();
        let hour = "2026-09-22 14:00:00";
        reading(&db, hour, Some(2.0));
        let automatic = observe(&mut db, parse(hour).unwrap(), true).unwrap().unwrap();
        cancel(&db, &automatic.id).unwrap();
        let manual = begin_manual(&db, false).unwrap();
        cancel(&db, &manual.id).unwrap();
        db.execute("DELETE FROM monitor_settings WHERE key=?", [format!("flight_handled:{hour}")]).unwrap();
        assert!(observe(&mut db, parse(hour).unwrap(), true).unwrap().is_none());
    }
    #[test]
    fn dynamic_threshold_delay_and_latest_confirmation_gate() {
        let mut db = db();
        configure(&db, 2.5, 0, false);
        let t = parse("2026-09-22 10:00:00").unwrap();
        reading(&db, "2026-09-22 09:00:00", Some(2.5));
        assert!(observe(&mut db, t, true).unwrap().is_none());
        reading(&db, "2026-09-22 09:00:00", Some(2.6));
        let event = observe(&mut db, t, true).unwrap().unwrap();
        let due = event.launch_at.unwrap();
        let mut claimed = claim_due(&db, due, 0).unwrap().unwrap();
        assert_eq!(claimed.status, "preparing");
        assert!(claim_due(&db, due, 0).unwrap().is_none());
        assert!(!needs_confirmation(&claimed));
        configure(&db, 2.5, 1440, true);
        assert!(!needs_confirmation(&claimed));
        claimed.source = "manual".into();
        assert!(!needs_confirmation(&claimed));
        claimed.preview = true;
        assert!(needs_confirmation(&claimed));
        claimed.status = "submitting".into();
        save(&db, &claimed).unwrap();
        assert!(cancel(&db, &claimed.id).is_err());
    }
    #[test]
    fn upgrading_manual_confirmation_installation_automatically_claims_only_new_task() {
        let mut db = db();
        configure(&db, 1.0, 5, true);
        migrate_dispatch_format(&db).unwrap();
        let hour = "2026-09-22 10:00:00";
        reading(&db, hour, Some(2.0));
        let scheduled = observe(&mut db, parse(hour).unwrap(), true).unwrap().unwrap();
        let due = scheduled.launch_at.unwrap();
        assert_eq!(scheduled.manual_confirmation, Some(false));
        assert!(claim_due(&db, due - 1, 0).unwrap().is_none());
        let mut prepared = claim_due(&db, due, 0).unwrap().unwrap();
        assert!(!needs_confirmation(&prepared));
        assert!(claim_submission(&db, &mut prepared, parse(hour).unwrap()).unwrap().is_some());
        assert!(claim_submission(&db, &mut prepared, parse(hour).unwrap()).unwrap().is_none());
        assert!(submitted_for_hour(&db, hour).unwrap());
    }

    #[test]
    fn legacy_confirmation_setting_cannot_shorten_delay_or_submit_a_ready_draft() {
        let mut db = db();
        configure(&db, 1.0, 5, true);
        let hour = "2026-09-22 10:00:00";
        let t = parse(hour).unwrap();
        let now = (t - Duration::hours(8)).and_utc().timestamp_millis();
        reading(&db, hour, Some(2.));
        let mut event = observe(&mut db, t, true).unwrap().unwrap();
        assert_eq!(event.launch_at, Some(now + 300000));
        assert_eq!(view(&db).unwrap().delay_minutes, 5);
        assert!(!needs_confirmation(&event));
        assert!(claim_due(&db, now, 0).unwrap().is_none());
        event.status = "ready".into();
        event.manual_confirmation = None; // Older records predate the per-task snapshot.
        save(&db, &event).unwrap();
        recover(&db).unwrap();
        assert!(claim_due(&db, now + 600000, 0).unwrap().is_none());
        assert_eq!(current(&db).unwrap().unwrap().status, "ready");
    }
    #[test]
    fn restart_never_replays_a_deadline_or_an_ambiguous_submission() {
        let db = db();
        for (before, after) in [
            ("countdown", "canceled"),
            ("preparing", "failed"),
            ("submitting", "uncertain"),
            ("submitted", "submitted"),
        ] {
            let mut event = new_event("2026-09-22 09:00:00".into(), Some(2.), false);
            event.status = before.into();
            event.launch_at = Some(1);
            save(&db, &event).unwrap();
            recover(&db).unwrap();
            assert_eq!(current(&db).unwrap().unwrap().status, after);
            assert!(claim_due(&db, i64::MAX, 0).unwrap().is_none());
        }
    }
    #[test]
    fn legacy_auto_fill_is_not_permission_to_submit_and_manual_ignores_missing_k() {
        let db = crate::monitoring::connect(std::path::Path::new(":memory:")).unwrap();
        configure(&db, 1.0, 5, true);
        let manual = begin_manual(&db, false).unwrap();
        assert_eq!(manual.source, "manual");
        assert!(manual.name.starts_with("手动巡查-"));
    }
    #[test]
    fn manual_retry_replaces_only_the_confirmed_failed_event_and_preserves_automatic_dedup() {
        let mut db = db();
        let t = parse("2026-10-08 19:00:00").unwrap();
        reading(&db, "2026-10-08 19:00:00", Some(2.));
        let mut automatic = observe(&mut db, t, true).unwrap().unwrap();
        automatic.status = "failed".into();
        automatic.error = Some("天气条件未通过".into());
        save(&db, &automatic).unwrap();
        assert!(begin_manual(&db, false).is_err());
        assert!(begin_manual_request(&db, false, Some("stale-id"), true).is_err());
        assert_eq!(current(&db).unwrap().unwrap().id, automatic.id);
        automatic.retry_at = Some(chrono::Utc::now().timestamp_millis() + RETRY_DELAY_MS);
        save(&db, &automatic).unwrap();
        assert!(begin_manual_request(&db, false, Some(&automatic.id), true).is_err());
        assert_eq!(current(&db).unwrap().unwrap().retry_at, automatic.retry_at);
        automatic.retry_at = None;
        save(&db, &automatic).unwrap();
        let manual = begin_manual_request(&db, false, Some(&automatic.id), true).unwrap();
        assert_ne!(manual.id, automatic.id);
        assert_eq!(manual.source, "manual");
        assert!(manual.weather_override_confirmed_at.is_some());
        let history: Event = serde_json::from_str(
            &setting(&db, &format!("flight_history:{}", automatic.id))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(history.status, "failed");
        assert_eq!(history.error, automatic.error);
        assert_eq!(
            setting(&db, "flight_episode").unwrap().as_deref(),
            Some("2026-10-08 19:00:00")
        );
        assert!(begin_manual_request(&db, false, Some(&automatic.id), true).is_err());
        cancel(&db, &manual.id).unwrap();
        let next = begin_manual(&db, false).unwrap();
        assert!(!next.weather_override_confirmed_at.is_some());
        assert!(next.weather_override_confirmed_at.is_none());
    }
    #[test]
    fn manual_override_cannot_replace_a_submitted_uncertain_or_active_flight() {
        let db = db();
        for status in [
            "countdown",
            "preparing",
            "ready",
            "submitting",
            "submitted",
            "uncertain",
            "flying",
            "paused",
            "flight_error",
        ] {
            let mut event = new_event("2026-10-08 19:00:00".into(), Some(2.), false);
            event.status = status.into();
            save(&db, &event).unwrap();
            assert!(begin_manual_request(&db, false, Some(&event.id), true).is_err());
            assert!(begin_manual_request(&db, false, None, true).is_err());
            assert_eq!(current(&db).unwrap().unwrap().id, event.id);
        }
    }
    #[test]
    fn checking_a_pending_platform_task_resolves_uncertainty_without_allowing_retry() {
        let db = db();
        let mut event = new_event("2026-10-11 14:00:00".into(), None, false);
        event.status = "uncertain".into();
        save(&db, &event).unwrap();
        record_check_error(&db, &event.id, &event.name, "之前核查超时").unwrap();
        apply_observation(&db, &event.id, &event.name, "待执行").unwrap();
        let pending = current(&db).unwrap().unwrap();
        assert_eq!(pending.status, "submitted");
        assert!(pending.status_check_error.is_none());
        assert!(pending.status_checked_at.is_some());
        assert!(begin_manual_request(&db, false, Some(&event.id), false).is_err());
    }
    #[test]
    fn first_submission_weather_receipt_releases_next_hour_without_draft_recheck() {
        let mut db = db();
        let hour = "2026-10-13 14:00:00";
        reading(&db, hour, Some(2.));
        let mut event = observe(&mut db, parse(hour).unwrap(), true)
            .unwrap()
            .unwrap();
        event.status = "submitting".into();
        event
            .weather_checks
            .push(recorded_weather("creation", true, false));
        save(&db, &event).unwrap();
        // The draft may be closed immediately after this first, definitive receipt.
        let receipt = "司空平台天气阻飞：在线天气风速过高；未继续执行";
        apply_submission_result(&db, &event.id, &event.name, Err(receipt.into())).unwrap();
        let blocked = current(&db).unwrap().unwrap();
        assert_eq!(blocked.status, "not_flown");
        assert_eq!(blocked.error.as_deref(), Some(receipt));
        assert_eq!(blocked.weather_checks.len(), 1);
        assert!(blocked.status_check_error.is_none());
        assert!(setting(&db, &format!("flight_history:{}", event.id))
            .unwrap()
            .is_some());
        handle_unmatched_status(&db, &event.id, &event.name).unwrap();
        recover(&db).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "not_flown");
        assert!(observe(&mut db, parse(hour).unwrap(), true)
            .unwrap()
            .is_none());
        assert_eq!(
            setting(&db, &format!("flight_handled:{hour}"))
                .unwrap()
                .as_deref(),
            Some(event.id.as_str())
        );
        let next_hour = "2026-10-13 15:00:00";
        reading(&db, next_hour, Some(2.));
        let next = observe(&mut db, parse(next_hour).unwrap(), false).unwrap().unwrap();
        assert_ne!(next.id, event.id);
        assert_eq!(next.observed_at, next_hour);
    }
    #[test]
    fn submission_weather_receipt_takes_precedence_over_cancel_wording() {
        let db = db();
        for (error, expected) in [
            (
                "司空平台天气阻飞：请取消任务后等待天气恢复；未继续执行",
                "not_flown",
            ),
            ("用户已取消本次作业", "canceled"),
        ] {
            let mut event = new_event("2026-10-13 14:00:00".into(), Some(2.), false);
            event.status = "submitting".into();
            save(&db, &event).unwrap();
            apply_submission_result(&db, &event.id, &event.name, Err(error.into())).unwrap();
            assert_eq!(current(&db).unwrap().unwrap().status, expected);
        }
        let mut event = new_event("2026-10-13 15:00:00".into(), Some(2.), false);
        event.status = "submitting".into();
        save(&db, &event).unwrap();
        apply_submission_result(
            &db,
            &event.id,
            &event.name,
            Ok(serde_json::json!({"status":"submitted", "submitted":true, "name":event.name})),
        )
        .unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "submitted");
    }
    #[test]
    fn submission_without_definitive_weather_receipt_keeps_next_hour_blocked() {
        for result in [
            Err("请求超时".into()),
            Err("司空平台天气阻飞：风速过高".into()),
            Err("司空平台要求人工确认：风速过高；未继续执行".into()),
            Ok(serde_json::json!({"status":"submitted", "submitted":true, "name":"other-plan"})),
        ] {
            let mut db = db();
            let mut event = new_event("2026-10-13 14:00:00".into(), Some(2.), false);
            event.status = "submitting".into();
            save(&db, &event).unwrap();
            apply_submission_result(&db, &event.id, &event.name, result).unwrap();
            assert_eq!(current(&db).unwrap().unwrap().status, "uncertain");
            recover(&db).unwrap();
            reading(&db, "2026-10-13 15:00:00", Some(2.));
            assert!(
                observe(&mut db, parse("2026-10-13 15:00:00").unwrap(), true)
                    .unwrap()
                    .is_none()
            );
        }
    }
    #[test]
    fn late_submission_weather_receipt_cannot_replace_another_task_or_known_flight() {
        let db = db();
        for status in ["submitting", "submitted", "flying", "paused", "completed"] {
            let mut event = new_event("2026-10-13 14:00:00".into(), Some(2.), false);
            event.status = status.into();
            save(&db, &event).unwrap();
            let receipt = || Err("司空平台天气阻飞：风速过高；未继续执行".into());
            apply_submission_result(&db, "other-id", &event.name, receipt()).unwrap();
            apply_submission_result(&db, &event.id, "other-name", receipt()).unwrap();
            if status != "submitting" {
                apply_submission_result(&db, &event.id, &event.name, receipt()).unwrap();
            }
            assert_eq!(
                serde_json::to_value(current(&db).unwrap().unwrap()).unwrap(),
                serde_json::to_value(event).unwrap()
            );
        }
    }
    #[test]
    fn confirmed_weather_block_retries_only_on_a_new_hour() {
        let mut db = db();
        let mut event = new_event("2026-10-11 14:00:00".into(), None, false);
        event.status = "uncertain".into();
        event.error = Some("原提交超时回执".into());
        save(&db, &event).unwrap();
        record_check_error(&db, &event.id, &event.name, "司空列表未识别到该任务状态").unwrap();
        assert!(begin_manual(&db, false).is_err());
        let receipt = "司空平台天气阻飞：在线天气风速 12.75m/s；未继续执行";
        record_check_error(&db, "other-event", &event.name, receipt).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "uncertain");
        record_check_error(&db, &event.id, &event.name, receipt).unwrap();
        let checked = current(&db).unwrap().unwrap();
        assert_eq!(checked.status, "not_flown");
        assert!(checked.error.as_ref().unwrap().contains("原提交超时回执"));
        assert!(checked.error.as_ref().unwrap().contains("12.75m/s"));
        assert!(checked.status_check_error.is_none());
        reading(&db, "2026-10-11 14:00:00", Some(2.));
        assert!(
            observe(&mut db, parse("2026-10-11 14:00:00").unwrap(), true)
                .unwrap()
                .is_none()
        );
        recover(&db).unwrap();
        reading(&db, "2026-10-11 15:00:00", Some(2.));
        let next = observe(&mut db, parse("2026-10-11 15:00:00").unwrap(), false)
            .unwrap().unwrap();
        assert_ne!(next.id, event.id);
        assert_eq!(next.source, "auto");
        assert!(view(&db)
            .unwrap()
            .records
            .iter()
            .any(|r| r.id == event.id && r.status == "not_flown"));
    }
    #[test]
    fn weather_errors_cannot_release_a_known_submitted_or_executing_task() {
        let db = db();
        for status in ["submitted", "flying", "paused"] {
            let mut event = new_event("2026-10-11 14:00:00".into(), None, false);
            event.status = status.into();
            save(&db, &event).unwrap();
            record_check_error(
                &db,
                &event.id,
                &event.name,
                "司空平台天气阻飞：在线天气风速 12.75m/s；未继续执行",
            )
            .unwrap();
            assert_eq!(current(&db).unwrap().unwrap().status, status);
            assert!(begin_manual(&db, false).is_err());
        }
    }
    #[test]
    fn explicit_refresh_preserves_unknown_submission_until_platform_confirms_outcome() {
        let mut db = db();
        let mut event = new_event("2026-10-11 14:00:00".into(), None, false);
        event.status = "uncertain".into();
        event.error = Some("原起飞请求超时".into());
        save(&db, &event).unwrap();
        for _ in 0..2 {
            handle_unmatched_status(&db, &event.id, &event.name).unwrap();
            assert_eq!(current(&db).unwrap().unwrap().id, event.id);
            assert!(begin_manual(&db, false).is_err());
        }
        recover(&db).unwrap();
        reading(&db, "2026-10-11 15:00:00", Some(2.));
        assert!(
            observe(&mut db, parse("2026-10-11 15:00:00").unwrap(), true)
                .unwrap()
                .is_none()
        );
        apply_observation(&db, &event.id, &event.name, "执行成功").unwrap();
        assert!(
            observe(&mut db, parse("2026-10-11 15:00:00").unwrap(), true)
                .unwrap()
                .is_some()
        );
    }
    #[test]
    fn upgrade_restores_legacy_unknown_reservation_but_not_completed_history() {
        for status in ["uncertain", "completed"] {
            let mut db = db();
            let mut event = new_event("2026-10-11 14:00:00".into(), Some(2.), false);
            event.status = status.into();
            archive(&db, &event).unwrap();
            put(&db, "flight_episode", &event.observed_at).unwrap();
            recover(&db).unwrap();
            reading(&db, "2026-10-11 15:00:00", Some(2.));
            let next = observe(&mut db, parse("2026-10-11 15:00:00").unwrap(), true).unwrap();
            assert_eq!(next.is_none(), status == "uncertain");
            if status == "uncertain" {
                assert_eq!(current(&db).unwrap().unwrap().id, event.id);
            }
        }
    }
    #[test]
    fn explicit_refresh_does_not_release_known_pending_or_active_flights() {
        let db = db();
        for status in ["submitted", "flying", "paused", "submitting"] {
            let mut event = new_event("2026-10-11 14:00:00".into(), None, false);
            event.status = status.into();
            save(&db, &event).unwrap();
            handle_unmatched_status(&db, &event.id, &event.name).unwrap();
            assert_eq!(current(&db).unwrap().unwrap().status, status);
            assert!(begin_manual(&db, false).is_err());
        }
    }

    #[test]
    fn review_ready_accepts_platform_completion_after_human_submit() {
        let db = db();
        let mut event = new_event("2026-10-11 10:00:00".into(), Some(2.0), false);
        event.status = "ready".into();
        save(&db, &event).unwrap();
        apply_observation(&db, &event.id, &event.name, "执行成功").unwrap();
        assert_eq!(
            current(&db).unwrap().unwrap().status,
            "completed",
            "Human-confirmed flight must leave ready when platform confirms completion"
        );
    }
    #[test]
    fn ended_partial_task_releases_slot_but_keeps_receipt_and_episode() {
        let db = db();
        let mut event = begin_manual(&db, false).unwrap();
        event.status = "flight_error".into();
        save(&db, &event).unwrap();
        let end = chrono::Utc::now().timestamp_millis() - 1000;
        let mut task: crate::flight_report::DjiTask = serde_json::from_value(serde_json::json!({
            "mission": {"missionId":0,"missionName":event.name,"startTime":end-60000,"endTime":end,"geoLocation":""},
            "status":"部分执行","mediaReady":false,"partialReason":"操作员终止任务"
        })).unwrap();
        task.actual_time_missing = true;
        reconcile_ended_tasks(&db, &[task.clone()]).unwrap();
        assert!(current(&db).unwrap().is_some());
        task.actual_time_missing = false;
        reconcile_ended_tasks(&db, &[task.clone(), task.clone()]).unwrap();
        assert!(current(&db).unwrap().is_some());
        let mut unrelated = task.clone();
        unrelated.mission.mission_name = "other".into();
        reconcile_ended_tasks(&db, &[unrelated]).unwrap();
        assert!(current(&db).unwrap().is_some());
        reconcile_ended_tasks(&db, &[task]).unwrap();
        assert!(current(&db).unwrap().is_none());
        let saved: Event = serde_json::from_str(&setting(&db, &format!("flight_history:{}",event.id)).unwrap().unwrap()).unwrap();
        assert_eq!(saved.status, "flight_error");
        assert!(saved.error.unwrap().contains("操作员终止任务"));
        assert_eq!(setting(&db, "flight_episode").unwrap(), event.source_hour);
        assert!(begin_manual(&db, false).is_err());
    }

    #[test]
    fn ended_manual_task_does_not_consume_newer_pm25_hour() {
        for legacy in [false, true] {
            let mut db = db();
            configure(&db, 1.0, 5, false);
            let mut event = new_event("2026-10-31 21:52:39".into(), None, false);
            event.source = "manual".into();
            event.source_hour = Some("2026-10-31 20:00:00".into());
            event.status = "flight_error".into();
            save(&db, &event).unwrap();
            let task: crate::flight_report::DjiTask = serde_json::from_value(serde_json::json!({
                "mission":{"missionId":0,"missionName":event.name,"startTime":1793454780000_i64,"endTime":1793455920000_i64,"geoLocation":""},
                "status":"部分执行","mediaReady":false
            })).unwrap();
            reconcile_ended_tasks(&db, &[task]).unwrap();
            if legacy { put(&db, "flight_episode", &event.observed_at).unwrap(); }
            recover(&db).unwrap();
            assert_eq!(setting(&db, "flight_episode").unwrap().as_deref(), Some("2026-10-31 20:00:00"));
            reading(&db, "2026-10-31 20:00:00", Some(0.94));
            db.execute("UPDATE hourly_observations SET pm25=63", []).unwrap();
            assert!(observe(&mut db, parse("2026-10-31 21:00:00").unwrap(), true).unwrap().is_none());
            reading(&db, "2026-10-31 21:00:00", Some(0.94));
            db.execute("UPDATE hourly_observations SET pm25=63 WHERE observed_at='2026-10-31 21:00:00'", []).unwrap();
            let at = parse("2026-10-31 22:00:00").unwrap();
            let next = observe(&mut db, at, true).unwrap().unwrap();
            assert_eq!(next.status, "countdown");
            assert_eq!(next.source_hour.as_deref(), Some("2026-10-31 21:00:00"));
            assert!(next.name.starts_with("PM2.5超标巡查"));
            assert_eq!(next.launch_at, Some((at-Duration::hours(8)).and_utc().timestamp_millis()+300000));
            assert!(observe(&mut db, at, true).unwrap().is_none());
            assert!(setting(&db, &format!("flight_history:{}",event.id)).unwrap().is_some());
        }
    }

    #[test]
    fn review_flight_error_can_reconcile_later_platform_success() {
        let db = db();
        let mut event = new_event("2026-10-11 10:00:00".into(), Some(2.0), false);
        event.status = "submitted".into();
        save(&db, &event).unwrap();
        apply_observation(&db, &event.id, &event.name, "部分执行").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "flight_error");
        apply_observation(&db, &event.id, &event.name, "执行成功").unwrap();
        assert_eq!(
            current(&db).unwrap().unwrap().status,
            "completed",
            "Reconciled platform outcome must not be ignored forever"
        );
    }
    #[test]
    fn review_completed_manual_task_is_retained_when_next_task_begins() {
        let db = db();
        let at = parse("2026-10-11 10:00:00").unwrap();
        let manual = |time| begin_manual_at(&db, false, None, false, None, time);
        let mut event = manual(at).unwrap();
        event.status = "completed".into();
        save(&db, &event).unwrap();
        assert!(manual(at).is_err());
        reading(&db, "2026-10-11 11:00:00", Some(0.2));
        manual(at + Duration::hours(1)).unwrap();
        assert!(
            setting(&db, &format!("flight_history:{}", event.id))
                .unwrap()
                .is_some(),
            "New manual task overwrote completed event and its weather audit trail"
        );
    }
    #[test]
    fn review_completed_auto_task_is_retained_on_next_episode() {
        let mut db = db();
        reading(&db, "2026-10-11 10:00:00", Some(2.0));
        let mut event = observe(&mut db, parse("2026-10-11 10:00:00").unwrap(), true)
            .unwrap()
            .unwrap();
        event.status = "completed".into();
        save(&db, &event).unwrap();
        reading(&db, "2026-10-11 11:00:00", Some(0.2));
        observe(&mut db, parse("2026-10-11 11:00:00").unwrap(), true).unwrap();
        reading(&db, "2026-10-11 12:00:00", Some(2.0));
        assert!(
            observe(&mut db, parse("2026-10-11 12:00:00").unwrap(), true)
                .unwrap()
                .is_some()
        );
        assert!(
            setting(&db, &format!("flight_history:{}", event.id))
                .unwrap()
                .is_some(),
            "Next automatic episode overwrote completed event and its weather audit trail"
        );
    }
    #[test]
    fn review_not_flown_allows_a_new_episode_after_normal_hour() {
        let mut db = db();
        reading(&db, "2026-10-11 10:00:00", Some(2.0));
        let mut event = observe(&mut db, parse("2026-10-11 10:00:00").unwrap(), true)
            .unwrap()
            .unwrap();
        event.status = "uncertain".into();
        save(&db, &event).unwrap();
        record_check_error(
            &db,
            &event.id,
            &event.name,
            "司空平台天气阻飞：在线天气风速 12.75m/s；未继续执行",
        )
        .unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "not_flown");
        reading(&db, "2026-10-11 11:00:00", Some(0.2));
        observe(&mut db, parse("2026-10-11 11:00:00").unwrap(), true).unwrap();
        assert_eq!(setting(&db, "flight_episode").unwrap().as_deref(), Some(""));
        reading(&db, "2026-10-11 12:00:00", Some(2.0));
        assert!(
            observe(&mut db, parse("2026-10-11 12:00:00").unwrap(), true)
                .unwrap()
                .is_some(),
            "Fresh episode remains blocked by previous not_flown event"
        );
    }

    #[test]
    fn weather_blocked_task_can_follow_manual_platform_confirmation() {
        let db = db();
        let mut event = new_event("2026-10-11 14:00:00".into(), Some(2.), false);
        event.status = "submitting".into();
        save(&db, &event).unwrap();
        let receipt = "司空平台天气阻飞：在线天气风速 12.75m/s；未继续执行";
        apply_submission_result(&db, &event.id, &event.name, Err(receipt.into())).unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "not_flown");
        apply_observation(&db, &event.id, &event.name, "待执行").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "submitted");
        assert!(current(&db).unwrap().unwrap().status_check_error.is_none());
    }

    #[test]
    fn ready_and_exception_tracking_survives_restart_but_never_polls_previews() {
        let db = db();
        for status in ["ready", "flight_error"] {
            let mut event = new_event("2026-10-11 10:00:00".into(), Some(2.), false);
            event.status = status.into();
            save(&db, &event).unwrap();
            recover(&db).unwrap();
            assert!(trackable(&current(&db).unwrap().unwrap()));
            handle_unmatched_status(&db, &event.id, &event.name).unwrap();
            assert_eq!(current(&db).unwrap().unwrap().status, status);
            apply_observation(&db, &event.id, &event.name, "待执行").unwrap();
            assert_eq!(current(&db).unwrap().unwrap().status, "submitted");
            for (platform, expected) in [
                ("执行中", "flying"),
                ("已暂停", "paused"),
                ("执行中", "flying"),
                ("执行成功", "completed"),
            ] {
                apply_observation(&db, &event.id, &event.name, platform).unwrap();
                assert_eq!(current(&db).unwrap().unwrap().status, expected);
            }
        }
        let mut preview = begin_manual(&db, true).unwrap();
        preview.status = "ready".into();
        save(&db, &preview).unwrap();
        assert!(!trackable(&preview));
        apply_observation(&db, &preview.id, &preview.name, "执行成功").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().status, "ready");
        close_reviewed(&db, &preview.id, "ready", true).unwrap();
        assert!(current(&db).unwrap().is_none());
        assert!(setting(&db, "flight_episode").unwrap().is_none());
    }
    #[test]
    fn closing_requires_current_id_state_and_confirmation_and_keeps_weather() {
        let mut db = db();
        for status in ["ready", "flight_error", "failed"] {
            let mut event = new_event("2026-10-11 10:00:00".into(), Some(2.), false);
            event.status = status.into();
            event.error = Some("原始回执".into());
            event
                .weather_checks
                .push(recorded_weather("preparation", true, false));
            save(&db, &event).unwrap();
            assert!(close_reviewed(&db, &event.id, status, false).is_err());
            assert!(close_reviewed(&db, "stale-id", status, true).is_err());
            assert!(close_reviewed(&db, &event.id, "submitting", true).is_err());
            close_reviewed(&db, &event.id, status, true).unwrap();
            assert!(current(&db).unwrap().is_none());
            let archived: Event = serde_json::from_str(
                &setting(&db, &format!("flight_history:{}", event.id))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(archived.status, status);
            assert_eq!(archived.error, event.error);
            assert!(archived.resolved_at.is_some());
            assert_eq!(
                serde_json::to_value(&archived.weather_checks).unwrap(),
                serde_json::to_value(&event.weather_checks).unwrap()
            );
            // A late platform result cannot restore a closed event or overwrite a replacement.
            apply_observation(&db, &event.id, &event.name, "执行中").unwrap();
            assert!(current(&db).unwrap().is_none());
            if status != "failed" {
                reading(&db, "2026-10-11 10:00:00", Some(2.));
                assert!(
                    observe(&mut db, parse("2026-10-11 10:00:00").unwrap(), true)
                        .unwrap()
                        .is_none()
                );
            }
        }
        reading(&db, "2026-10-11 11:00:00", Some(0.2));
        observe(&mut db, parse("2026-10-11 11:00:00").unwrap(), true).unwrap();
        reading(&db, "2026-10-11 12:00:00", Some(2.));
        assert!(
            observe(&mut db, parse("2026-10-11 12:00:00").unwrap(), true)
                .unwrap()
                .is_some()
        );
    }
    #[test]
    fn closure_cannot_bypass_known_active_flight_or_a_changed_status() {
        let db = db();
        for status in [
            "countdown",
            "preparing",
            "submitting",
            "submitted",
            "uncertain",
            "flying",
            "paused",
        ] {
            let mut event = new_event("2026-10-11 10:00:00".into(), Some(2.), false);
            event.status = status.into();
            save(&db, &event).unwrap();
            assert!(close_reviewed(&db, &event.id, status, true).is_err());
            assert!(close_reviewed(&db, &event.id, "ready", true).is_err());
            assert!(close_reviewed(&db, &event.id, "failed", true).is_err());
            assert_eq!(current(&db).unwrap().unwrap().status, status);
            assert!(setting(&db, &format!("flight_history:{}", event.id))
                .unwrap()
                .is_none());
        }
    }
    #[test]
    fn replacement_archive_and_new_event_commit_or_rollback_together() {
        let db = db();
        let mut previous = begin_manual(&db, false).unwrap();
        previous.status = "canceled".into();
        previous
            .weather_checks
            .push(recorded_weather("preparation", true, false));
        save(&db, &previous).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_replacement BEFORE UPDATE ON monitor_settings
            WHEN NEW.key='flight_event' BEGIN SELECT RAISE(ABORT, 'write failure'); END;",
        )
        .unwrap();
        assert!(begin_manual(&db, false).is_err());
        assert_eq!(current(&db).unwrap().unwrap().id, previous.id);
        assert!(setting(&db, &format!("flight_history:{}", previous.id))
            .unwrap()
            .is_none());
        db.execute_batch("DROP TRIGGER reject_replacement").unwrap();
        let next = begin_manual(&db, false).unwrap();
        let history: Event = serde_json::from_str(
            &setting(&db, &format!("flight_history:{}", previous.id))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(history.status, "canceled");
        assert_eq!(history.weather_checks.len(), 1);
        apply_observation(&db, &previous.id, &previous.name, "执行成功").unwrap();
        assert_eq!(current(&db).unwrap().unwrap().id, next.id);
    }

    #[test]
    fn prefix_route_distance_handles_unicode_exact_matches_and_ambiguity() {
        let route = |name: &str, id: &str| FlightRoute {name:name.into(), route_id:id.into(), update_time:0, ..Default::default() };
        let routes = vec![route("北侧航线-副本(123)", "1"), route("北侧航线-副本(1)", "2")];
        assert_eq!(best_route_match(&routes, " 北侧 航线 ").unwrap().as_deref(), Some("北侧航线-副本(1)"));
        assert_eq!(best_route_match(&routes, "北侧航线-副本(123)").unwrap().as_deref(), Some("北侧航线-副本(123)"));
        assert!(best_route_match(&routes, "南侧航线").unwrap().is_none());
        assert!(best_route_match(&routes, "").unwrap().is_none());
        let tied = vec![route("北侧航线-副本(1)", "1"),route("北侧航线-副本(2)", "2")];
        assert!(best_route_match(&tied, "北侧航线").unwrap_err().contains("差异相同"));
        let duplicate = vec![route("北侧航线", "1"),route("北侧航线", "2")];
        assert!(best_route_match(&duplicate, "北侧航线").is_err());
        assert!(exact_route_match(&duplicate, "北侧航线").is_err());
        let db = db();
        put(&db, "flight_routes", &serde_json::to_string(&duplicate).unwrap()).unwrap();
        put(&db, "flight_route", "北侧航线").unwrap();
        assert!(selected_route(&db).unwrap().is_none());
        assert!(route_view(&db).unwrap().selected.is_none());
        assert!(route_configuration_ready(&db).is_err());
        assert!(exact_route_match(&routes, "北侧航线").unwrap().is_none());
        let shorter = vec![route("北侧", "1"),route("北侧航线", "2")];
        assert_eq!(best_route_match(&shorter, "北侧航线-副本(1)").unwrap().as_deref(), Some("北侧航线"));
        for suffix in ["甲", "A", "-测试区域", "-副本(1)-测试", "-副本()", "-副本（2)"] {
            assert!(best_route_match(&[route(&format!("北侧航线{suffix}"), "1")], "北侧航线").unwrap().is_none());
        }
        let mut settings = crate::settings::Settings::default();
        settings.wind_route_rules = vec![crate::settings::WindRouteRule {start_degrees:0.,end_degrees:90.,route:"北侧航线".into()}];
        assert!(configured_route(&settings, &tied, Some(tied[0].name.clone()), Some(45.)).is_err());
        assert_eq!(configured_route(&settings, &routes, Some(routes[0].name.clone()), Some(45.)).unwrap(), "北侧航线-副本(1)");
    }
    #[test]
    fn pm25_only_exceedance_names_both_missing_and_normal_potassium_correctly() {
        for k in [None, Some(0.5), Some(1.0)] {
            let mut db = db(); configure(&db,1.0,5,false);
            let time = "2026-10-27 10:00:00";
            reading(&db,time,k); reading_pm25(&db,time,Some(61.0));
            let event = observe(&mut db,parse(time).unwrap(),true).unwrap().unwrap();
            assert_eq!(event.name,"PM2.5超标巡查-20261027-10");
            assert_eq!(event.source_hour.as_deref(),Some(time));
        }
    }
    #[test]
    fn clearing_preserves_unresolved_flights_even_when_no_operation_is_busy() {
        let db = db();
        let mut event = new_event("2026-10-27 10:00:00".into(),Some(2.),false);
        for status in ["countdown","preparing","ready","submitting","submitted","uncertain","flying","paused","flight_error","unknown"] {
            event.status = status.into(); save(&db,&event).unwrap();
            let before = setting(&db,"flight_event").unwrap();
            assert!(require_clearable(&db).is_err(),"{status}");
            assert_eq!(setting(&db,"flight_event").unwrap(),before);
        }
        for status in ["failed","completed","canceled","dismissed","restricted","not_flown"] {
            event.status = status.into(); save(&db,&event).unwrap();
            assert!(require_clearable(&db).is_ok(),"{status}");
        }
        event.status="not_flown".into();
        event.error=Some("司空平台天气阻飞：风速过高；未继续执行".into());
        save(&db,&event).unwrap();
        assert!(require_clearable(&db).is_err(),"operator can still confirm this platform draft");
        assert!(close_reviewed(&db, &event.id, "not_flown", false).is_err());
        assert!(require_clearable(&db).is_err());
        close_reviewed(&db, &event.id, "not_flown", true).unwrap();
        assert!(require_clearable(&db).is_ok());
        let archived: Event = serde_json::from_str(&setting(&db, &format!("flight_history:{}", event.id)).unwrap().unwrap()).unwrap();
        assert_eq!(archived.error, event.error);
        assert!(archived.resolved_at.is_some());
    }
    #[test]
    fn countdown_is_kept_when_new_data_returns_to_normal() {
        let mut db=db(); configure(&db,1.,120,false);
        reading(&db,"2026-10-27 10:00:00",Some(2.));
        let event=observe(&mut db,parse("2026-10-27 10:00:00").unwrap(),true).unwrap().unwrap();
        reading(&db,"2026-10-27 11:00:00",Some(0.5));
        assert!(observe(&mut db,parse("2026-10-27 11:00:00").unwrap(),true).unwrap().is_none());
        assert_eq!(current(&db).unwrap().unwrap().launch_at,event.launch_at);
        assert_eq!(claim_due(&db,event.launch_at.unwrap(),0).unwrap().unwrap().id,event.id);
    }

}

#[cfg(test)]
mod folder_route_tests {
    use super::*;
    #[test]
    fn folder_names_disambiguate_routes_and_legacy_names_fail_closed() {
        let routes = vec![
            FlightRoute { route_id: "one".into(), name: "巡查航线".into(), folder_path: vec![RouteFolder{id:"a".into(),name:"日常巡逻".into()}], ..Default::default() },
            FlightRoute { route_id: "two".into(), name: "巡查航线".into(), folder_path: vec![RouteFolder{id:"b".into(),name:"油烟巡查".into()}], ..Default::default() },
        ];
        assert!(exact_route_match(&routes,"巡查航线").is_err());
        assert_eq!(exact_route_match(&routes,"日常巡逻 / 巡查航线").unwrap(),Some("日常巡逻 / 巡查航线".into()));
        let restored: Vec<FlightRoute> = serde_json::from_str(&serde_json::to_string(&routes).unwrap()).unwrap();
        assert_eq!(restored,routes);
    }
}
