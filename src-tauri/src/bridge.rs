use axum::{
    extract::Request,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use uuid::Uuid;

pub(crate) const ORIGIN: &str = if crate::environment::IS_TEST {
    env!("BRIDGE_DEV_ORIGIN")
} else {
    env!("BRIDGE_PROD_ORIGIN")
};
pub(crate) const ADDRESS: &str = if crate::environment::IS_TEST {
    env!("BRIDGE_DEV_ADDRESS")
} else {
    env!("BRIDGE_PROD_ADDRESS")
};
fn session_count_error(total: usize, compatible: usize) -> String {
    if crate::environment::IS_TEST {
        return test_session_error(total, compatible);
    }
    format!(
        "请连接且仅保留一个 v{} 或以上 Chrome 桥接插件会话。",
        crate::readiness::MIN_VERSION
    )
}
fn test_session_error(total: usize, compatible: usize) -> String {
    if total == 0 {
        "测试版插件未连接，请在当前 Chrome 中加载并启用开发版插件。".into()
    } else if compatible == 0 {
        format!(
            "测试版插件版本过旧，请在当前 Chrome 中重新加载 v{} 或以上开发版插件。",
            crate::readiness::MIN_VERSION
        )
    } else {
        "检测到多个测试版插件会话，请在当前 Chrome 中只保留一个开发版插件会话。"
            .into()
    }
}

const TTL: Duration = Duration::from_secs(75);
// Keep background browser reads bounded. Each read owns a renderer/CDP
// evaluation, and an unbounded batch can exhaust memory on low-spec Windows
// machines and leave Chrome tabs blank or unresponsive.
const MAX_PARALLEL_READS: usize = 3;
const MAX_PARALLEL_REPORTS: usize = 1;
const MANUAL_DRAFT_NOTICE: &str = "司空工作页停在待人工处理的计划草稿，暂时无法读取任务和照片。请在 Chrome 中核对草稿，确认可以离开后返回司空计划列表，稍等片刻再重试。";

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTab {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    pub id: i64,
    pub title: String,
    pub url: String,
    pub status: String,
}
#[derive(Deserialize)]
struct Heartbeat {
    session: String,
    version: String,
    tabs: Vec<BrowserTab>,
    #[serde(default)]
    busy: bool,
    #[serde(default, rename = "singleJob")]
    single_job: bool,
    #[serde(default, rename = "parallelReports")]
    parallel_reports: bool,
    #[serde(default, rename = "parallelReads")]
    parallel_reads: bool,
    #[serde(default, rename = "djiWorkspaceOwner")]
    workspace_owner: Option<WorkspaceOwner>,
    #[serde(flatten)]
    activity: WorkerActivity,
}
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct WorkerActivity {
    active_workspace: bool,
    active_read_count: usize,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum WorkspaceOwner {
    Draft { #[serde(rename = "eventId")] event_id: String },
    Media { #[serde(rename = "mediaKey")] media_key: String },
    Manual,
}
impl WorkspaceOwner {
    fn valid(&self) -> bool {
        match self {
            Self::Draft { event_id } => Uuid::parse_str(event_id).is_ok(),
            Self::Media { media_key } => !media_key.is_empty() && media_key.len() <= 240
                && media_key.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b)),
            Self::Manual => true,
        }
    }
    fn allows(&self, job: &Value) -> bool {
        if !workspace_job(job) || health_job(job) { return true; }
        match self {
            Self::Draft { event_id } => matches!(job["type"].as_str(), Some("dji-prepare" | "dji-submit" | "dji-open-prepared" | "dji-status"))
                && job["eventId"].as_str() == Some(event_id),
            Self::Media { media_key } => report_job(job) && job["mediaKey"].as_str() == Some(media_key),
            Self::Manual => false,
        }
    }
}

fn workspace_job(job: &Value) -> bool {
    let kind = job["type"].as_str().unwrap_or_default();
    kind.starts_with("dji-") || report_job(job) || job["djiWorkspace"] == true
        || (kind == "open-business-site" && job["url"].as_str().is_some_and(dji_url))
}
fn dji_url(url: &str) -> bool {
    tauri::Url::parse(url).is_ok_and(|u| u.origin().ascii_serialization() == "https://fh.dji.com")
}
struct Client {
    version: String,
    tabs: Vec<BrowserTab>,
    last_seen: Instant,
    activity: WorkerActivity,
}
struct Pending {
    image_base64: String,
    session: String,
    tab_id: i64,
    sent: bool,
    queued_at: Instant,
    dispatched: Option<oneshot::Sender<Result<(), String>>>,
    execution_timeout: u64,
    job: Value,
    result: oneshot::Sender<Result<Value, String>>,
}
impl Pending {
    // A local refusal is not a failed browser execution or a site health result.
    fn reject_before_dispatch(self, reason: String) {
        if let Some(started) = self.dispatched {
            let _ = started.send(Err(reason));
        } else {
            let _ = self.result.send(Err(reason));
        }
    }
}
#[derive(Default)]
struct Inner {
    clients: HashMap<String, Client>,
    pending: HashMap<String, Pending>,
    error: Option<String>,
    instance_id: String,
    logger: Option<crate::runtime_log::RuntimeLog>,
    readiness: Option<crate::readiness::Readiness>,
    flight_db_path: Option<std::path::PathBuf>,
    workspace_owners: HashMap<String, WorkspaceOwner>,
    retiring_workspaces: std::collections::HashSet<String>,
    media_lock: Arc<tokio::sync::Mutex<()>>,
    active_media: Option<(String, String)>,
    media_step: tokio::sync::watch::Sender<()>,
}

pub(crate) struct MediaCollection {
    bridge: Bridge,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}
impl Drop for MediaCollection {
    fn drop(&mut self) {
        let mut inner = self.bridge.0.lock().unwrap();
        inner.active_media = None;
        inner.media_step.send_replace(());
    }
}
#[derive(Clone)]
pub struct Bridge(Arc<Mutex<Inner>>);
struct QueuedRequest<'a> {
    bridge: &'a Bridge,
    id: &'a str,
}
impl Drop for QueuedRequest<'_> {
    fn drop(&mut self) {
        let mut inner = self.bridge.0.lock().unwrap();
        if inner.pending.get(self.id).is_some_and(|p| !p.sent) { inner.pending.remove(self.id); }
    }
}
impl Default for Bridge {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            instance_id: Uuid::new_v4().to_string(),
            ..Inner::default()
        })))
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabStatus {
    pub session: String,
    #[serde(flatten)]
    pub tab: BrowserTab,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStatus {
    #[serde(skip)]
    pub session: Option<String>,
    pub connected: bool,
    pub clients: usize,
    pub versions: Vec<String>,
    pub tabs: Vec<TabStatus>,
    pub error: Option<String>,
}

pub fn allowed_url(value: &str) -> bool {
    // Parse through the browser-compatible URL parser; reject lookalike hosts and ports.
    let Ok(url) = tauri::Url::parse(value) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    matches!(
        (url.scheme(), url.host_str(), url.port_or_known_default()),
        ("http", Some("61.155.4.60"), Some(18080))
            | ("https", Some("fh.dji.com"), Some(443))
            | ("https", Some("aai.airins.cn"), Some(443))
    )
}
fn authorized(headers: &HeaderMap) -> bool {
    headers.get("origin").and_then(|h| h.to_str().ok()) == Some(ORIGIN)
        && headers.get("host").and_then(|h| h.to_str().ok()) == Some(ADDRESS)
        && headers
            .get("x-taizhou-bridge")
            .and_then(|h| h.to_str().ok())
            == Some("1")
}
async fn cors(request: Request, next: Next) -> Response {
    let trusted = request
        .headers()
        .get("origin")
        .and_then(|h| h.to_str().ok())
        == Some(ORIGIN)
        && request.headers().get("host").and_then(|h| h.to_str().ok()) == Some(ADDRESS);
    if !trusted {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = if request.method() == axum::http::Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };
    response
        .headers_mut()
        .insert("access-control-allow-origin", ORIGIN.parse().unwrap());
    response.headers_mut().insert(
        "access-control-allow-methods",
        "POST, OPTIONS".parse().unwrap(),
    );
    response.headers_mut().insert(
        "access-control-allow-headers",
        "content-type, x-taizhou-bridge".parse().unwrap(),
    );
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    response
}
fn prune(inner: &mut Inner) {
    inner
        .clients
        .retain(|_, client| client.last_seen.elapsed() < TTL);
    inner.workspace_owners.retain(|session, _| inner.clients.contains_key(session));
    inner.retiring_workspaces.retain(|session| inner.clients.contains_key(session));
    let now = chrono::Utc::now().timestamp_millis();
    inner.pending.retain(|_, p| !(p.sent && p.result.is_closed() && p.job["expiresAt"].as_i64().is_some_and(|deadline| deadline <= now)));
}
async fn heartbeat(
    State(bridge): State<Bridge>,
    headers: HeaderMap,
    Json(input): Json<Heartbeat>,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    if Uuid::parse_str(&input.session).is_err()
        || input.version.len() > 32
        || input.tabs.len() > 100
        || input.workspace_owner.as_ref().is_some_and(|owner| !owner.valid())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut inner = bridge.0.lock().unwrap();
    prune(&mut inner);
    if inner.clients.len() >= 8 && !inner.clients.contains_key(&input.session) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let tabs = input
        .tabs
        .into_iter()
        .map(|mut tab| {
            tab.purpose = tab.purpose.filter(|role| role.len() <= 160 && !role.chars().any(char::is_control));
            tab
        })
        .filter(|tab| {
            tab.id >= 0 && allowed_url(&tab.url) && tab.url.len() < 8192 && tab.title.len() < 4096
        })
        .collect();
    inner.clients.insert(
        input.session.clone(),
        Client {
            version: input.version.clone(),
            tabs,
            last_seen: Instant::now(),
            activity: input.activity,
        },
    );
    // Keep old-version heartbeats visible so the UI can explain the required
    // upgrade, but never deliver previously queued work to that version.
    if !crate::readiness::compatible(&input.version) {
        inner
            .pending
            .retain(|_, pending| pending.session != input.session);
        return Ok(Json(
            json!({ "ok": true, "jobs": [], "updateRequired": true,
            "minimumExtensionVersion": crate::readiness::MIN_VERSION }),
        ));
    }
    let release = input.workspace_owner.as_ref().filter(|owner| match owner {
        WorkspaceOwner::Manual => false,
        WorkspaceOwner::Media { media_key } => !inner.active_media.as_ref().is_some_and(|(session, key)| session == &input.session && key == media_key),
        WorkspaceOwner::Draft { event_id } => inner.flight_db_path.as_deref().and_then(|path| {
            let db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
            db.busy_timeout(Duration::ZERO).ok()?;
            crate::flight::draft_workspace_releasable(&db, event_id).ok()
        }) == Some(true),
    }).cloned();
    if let Some(owner) = input.workspace_owner {
        inner.workspace_owners.insert(input.session.clone(), owner);
    } else { inner.workspace_owners.remove(&input.session); }
    if release.is_some() { inner.retiring_workspaces.insert(input.session.clone()); }
    else { inner.retiring_workspaces.remove(&input.session); }
    let workspace_busy = active_workspace_job(&inner, &input.session);
    // After a desktop restart the extension may still be completing an image or
    // a form request from the previous process. Wait for its idle heartbeat.
    let release = release.filter(|_| !input.busy && !workspace_busy);
    let owner = inner.workspace_owners.get(&input.session).cloned();
    // The operator may have opened a draft since the last heartbeat. Leave
    // dispatched work and every other session alone, even on busy heartbeats.
    if owner == Some(WorkspaceOwner::Manual) {
        for (_, pending) in inner.pending.extract_if(|_, p|
            p.session == input.session && !p.sent && (report_read(&p.job) || preflight_id(&p.job).is_some())) {
            let reason = if report_read(&pending.job) { MANUAL_DRAFT_NOTICE } else { DRAFT_WAIT };
            pending.reject_before_dispatch(reason.into());
        }
    }
    for p in inner.pending.values_mut().filter(|p| p.session == input.session && !p.sent && launch_job(&p.job)) {
        if workspace_busy || owner.as_ref().is_some_and(|owner| !owner.allows(&p.job)) {
            p.job["queuedForWorkspace"] = json!(true);
        }
    }
    // A worker executing a batch still renews its lease and tab inventory,
    // without claiming more work that it cannot execute yet.
    if input.busy && !input.parallel_reads {
        return Ok(Json(
            json!({ "ok": true, "jobs": [], "keepAliveSupported": true, "djiWorkspaceSupported":true, "releaseDjiWorkspaceOwner":release }),
        ));
    }
    let jobs = if input.parallel_reads {
        claim_parallel_reads(&mut inner, &input.session, input.busy)
    } else {
        claim_jobs(&mut inner, &input.session, input.single_job, input.parallel_reports)
    };
    if let Some(log) = &inner.logger {
        for job in &jobs {
            log.record(
                "info",
                "bridge",
                "job.delivered",
                &browser_job_message(
                    "delivered",
                    job["type"].as_str().unwrap_or_default(),
                    None,
                ),
                json!({"requestId":job["id"],"type":job["type"],"tabId":job["tabId"]}),
            );
        }
    }
    Ok(Json(
        json!({ "ok": true, "jobs": jobs, "keepAliveSupported": true, "singleJobSupported": true, "parallelReadsSupported": true, "djiWorkspaceSupported":true, "releaseDjiWorkspaceOwner":release }),
    ))
}

fn job_priority(job: &Value) -> u8 {
    match job["type"].as_str().unwrap_or("") {
        "dji-weather" | "dji-submit" | "dji-status" => 0,
        "dji-prepare" | "dji-open-prepared" | "jiangsu-hourly" | "airins-realtime" => 1,
        "airins-health-open" => 2,
        "site-health" | "jiangsu-health" | "dji-health-open" => 3,
        "dji-tasks" => 5,
        _ => 4,
    }
}

/// Human-readable browser work names used in the persistent runtime log.
/// Keep the wire-level `type` values unchanged; they are an implementation
/// detail for the extension, while the log is written for people diagnosing
/// what the application is doing.
fn browser_job_label(kind: &str) -> String {
    match kind {
        "capture" => "读取网页内容".into(),
        "site-health" => "检查可飞网站连接".into(),
        "jiangsu-health" => "检查江苏监测网站连接".into(),
        "dji-health-open" => "检查司空 FlightHub 连接".into(),
        "open-business-site" => "打开托管平台页面".into(),
        "airins-health-open" => "检查可飞平台连接".into(),
        "airins-realtime" => "读取可飞实时监测数据".into(),
        "jiangsu-hourly" => "同步江苏小时监测数据".into(),
        "dji-weather" => "获取司空机场天气".into(),
        "dji-routes" => "同步司空航线".into(),
        "dji-tasks" => "同步司空任务".into(),
        "dji-status" => "查询司空任务状态".into(),
        "dji-prepare" => "准备司空巡查任务".into(),
        "dji-open-prepared" => "打开已准备的司空巡查任务".into(),
        "dji-submit" => "提交司空巡查任务".into(),
        "flight-missions" => "查询巡飞任务".into(),
        "flight-airins" => "获取可飞任务数据".into(),
        "flight-dji-list" => "查询司空媒体目录".into(),
        "flight-dji-image" => "下载司空媒体".into(),
        other if other.is_empty() => "浏览器任务".into(),
        other => format!("浏览器任务（{other}）"),
    }
}

fn browser_job_message(event: &str, kind: &str, success: Option<bool>) -> String {
    let label = browser_job_label(kind);
    match (event, success) {
        ("started", _) => format!("正在请求浏览器插件执行“{label}”"),
        ("delivered", _) => format!("已将“{label}”交给浏览器插件，等待插件回执"),
        ("finished", Some(true)) => {
            format!("浏览器插件已返回“{label}”回执，业务结果请查看后续记录")
        }
        ("finished", Some(false)) => format!("浏览器插件执行“{label}”失败"),
        _ => format!("浏览器任务“{label}”状态已更新"),
    }
}

// Only operations which do not manipulate shared page UI may bypass the serial lane.
fn read_job(job: &Value) -> bool {
    matches!(job["type"].as_str(), Some("site-health" | "jiangsu-health" | "airins-health-open" | "dji-health-open" | "jiangsu-hourly" | "dji-routes" | "capture"))
}
fn preflight_id(job: &Value) -> Option<&str> {
    match job["type"].as_str()? {
        "dji-prepare" => job["eventId"].as_str(),
        "dji-weather" => job["preflightEventId"].as_str(),
        _ => None,
    }
}
fn not_dispatched(event_id: &str, detail: String) -> Value {
    json!({"status":"not_dispatched", "eventId":event_id, "submitted":false, "detail":detail})
}
const FLIGHT_PRIORITY: &str = "起飞任务正在等待司空工作页，自动报告将在下轮复用已缓存的照片。";
const DRAFT_WAIT: &str = "司空工作页有人工草稿，请核查并保留需要的内容，返回计划列表后将重新检查起飞条件。";
fn launch_job(job: &Value) -> bool {
    preflight_id(job).is_some() || job["type"] == "dji-submit"
}
fn automatic_media(job: &Value) -> bool {
    report_job(job) && job["automaticReportStart"].is_i64()
}
fn yield_automatic_media(inner: &mut Inner, session: &str) {
    // Finish the current photo and let the collector checkpoint it. Dropping
    // its lease releases the workspace on the next idle heartbeat.
    for (_, pending) in inner.pending.extract_if(|_, p| p.session == session && !p.sent && automatic_media(&p.job)) {
        pending.reject_before_dispatch(FLIGHT_PRIORITY.into());
    }
}
fn allowed_by_workspace(inner: &Inner, pending: &Pending) -> bool {
    !workspace_job(&pending.job) || (!inner.retiring_workspaces.contains(&pending.session) || health_job(&pending.job))
        && inner.workspace_owners.get(&pending.session).is_none_or(|owner| owner.allows(&pending.job))
}
fn active_workspace_job(inner: &Inner, session: &str) -> bool {
    inner.clients.get(session).is_some_and(|client| client.activity.active_workspace)
        || inner.pending.values().any(|p| p.session == session && p.sent && workspace_job(&p.job))
}
fn available_read_slots(inner: &Inner, session: &str) -> usize {
    let worker = inner.clients.get(session).map_or(0, |client| client.activity.active_read_count);
    let dispatched = inner.pending.values().filter(|p| p.session == session && p.sent && read_job(&p.job)).count();
    // A renderer can still be executing after a native timeout or restart.
    // During delivery the bridge may instead know about work not yet seen by Chrome.
    MAX_PARALLEL_READS.saturating_sub(worker.max(dispatched))
}
fn queue_priority(inner: &Inner, p: &Pending) -> (bool, u8) {
    let owned = workspace_job(&p.job) && !health_job(&p.job) && inner.workspace_owners.get(&p.session).is_some_and(|owner| owner.allows(&p.job));
    let rank = match (owned, p.job["type"].as_str()) {
        (true, Some("dji-submit")) => 0,
        (true, Some("dji-prepare")) => 1,
        (true, Some("dji-status" | "dji-open-prepared")) => 2,
        _ => job_priority(&p.job),
    };
    (!owned, rank)
}
fn claim_parallel_reads(inner: &mut Inner, session: &str, worker_busy: bool) -> Vec<Value> {
    let now = chrono::Utc::now().timestamp_millis();
    let serial_busy = worker_busy || inner.pending.values().any(|p| p.session == session && p.sent && !read_job(&p.job));
    let workspace_busy = active_workspace_job(inner, session);
    let read_slots = available_read_slots(inner, session);
    let mut candidates: Vec<_> = inner.pending.iter()
        .filter(|(_, p)| p.session == session && !p.sent && allowed_by_workspace(inner, p)
            && (!workspace_busy || !workspace_job(&p.job)) && p.job["expiresAt"].as_i64().is_none_or(|at| at > now))
        .map(|(id, p)| (id.clone(), queue_priority(inner, p), p.queued_at, read_job(&p.job), report_job(&p.job)))
        .collect();
    candidates.sort_by_key(|(_, priority, queued, _, _)| (*priority, *queued));
    let mut workspace_selected = false;
    candidates.retain(|(id, _, _, read, _)| {
        if (serial_busy && !read) || (*read && read_slots == 0) { return false; }
        !workspace_job(&inner.pending[id].job) || !std::mem::replace(&mut workspace_selected, true)
    });
    let mut selected: Vec<_> = candidates.iter().filter(|c| c.3).take(read_slots).map(|c| c.0.clone()).collect();
    if !serial_busy {
        let serial: Vec<_> = candidates.iter().filter(|c| !c.3).collect();
        if let Some(first) = serial.first() {
            if first.4 { selected.extend(serial.iter().filter(|c| c.4).take(MAX_PARALLEL_REPORTS).map(|c| c.0.clone())); }
            else { selected.push(first.0.clone()); }
        }
    }
    selected.into_iter().filter_map(|id| dispatch(inner, id)).collect()
}
fn dispatch(inner: &mut Inner, id: String) -> Option<Value> {
    let pending = inner.pending.get(&id)?;
    if !allowed_by_workspace(inner, pending) || workspace_job(&pending.job) && active_workspace_job(inner, &pending.session) {
        return None;
    }
    let protect_page = inner.workspace_owners.contains_key(&pending.session) && workspace_job(&pending.job) && health_job(&pending.job);
    let p = inner.pending.get_mut(&id)?;
    // A slow browser can claim a report read after midnight, even if the
    // caller queued it while the flight still belonged to today.
    let eligible = if launch_job(&p.job) {
        // Check and reserve in one transaction before Chrome can see the job.
        inner.flight_db_path.as_deref().ok_or_else(|| "巡查任务数据库尚未就绪。".to_string()).and_then(|path| {
            let db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(|e| e.to_string())?;
            db.busy_timeout(Duration::ZERO).map_err(|e| e.to_string())?;
            let at = crate::monitoring::now();
            if let Some(id) = preflight_id(&p.job) {
                crate::flight::authorize_preflight(&db, id, at, p.job["queuedForWorkspace"] == true, p.job["type"] == "dji-prepare")?;
            } else {
                if inner.clients.values().filter(|c| crate::readiness::compatible(&c.version)).count() > 1 {
                    return Err("存在多个浏览器连接，未派发提交请求，请核查原草稿。".into());
                }
                p.job["expiresAt"] = json!(crate::flight::authorize_dispatch(&db, &p.job, at)?);
            }
            Ok(())
        })
    } else if let Some(start) = p.job.as_object_mut()?.remove("automaticReportStart").and_then(|v| v.as_i64()) {
        crate::flight_report::require_report_day(true, start, chrono::Utc::now())
    } else { Ok(()) };
    if let Err(error) = eligible {
        inner.pending.remove(&id)?.reject_before_dispatch(error);
        return None;
    }
    p.sent = true;
    if p.job["type"] != "dji-submit" {
        p.job["expiresAt"] = json!(chrono::Utc::now().timestamp_millis() + p.execution_timeout as i64 * 1000);
    }
    if let Some(started) = p.dispatched.take() { let _ = started.send(Ok(())); }
    let mut job = p.job.clone();
    job.as_object_mut()?.remove("preflightEventId");
    job.as_object_mut()?.remove("queuedForWorkspace");
    if protect_page { job["refreshPage"] = json!(false); }
    job["id"] = json!(id);
    job["tabId"] = json!(p.tab_id);
    Some(job)
}

fn claim_jobs(inner: &mut Inner, session: &str, single: bool, parallel_reports: bool) -> Vec<Value> {
    // A worker reload must not claim another job while the preceding operation
    // has an outstanding receipt. Busy heartbeats likewise never claim work.
    if single && !parallel_reports && inner.pending.values().any(|p| p.session == session && p.sent) {
        return vec![];
    }
    let now = chrono::Utc::now().timestamp_millis();
    let workspace_busy = active_workspace_job(inner, session);
    let mut candidates: Vec<_> = inner.pending.iter()
        .filter(|(_, p)| p.session == session && !p.sent
            && allowed_by_workspace(inner, p) && (!workspace_busy || !workspace_job(&p.job))
            && p.job["expiresAt"].as_i64().is_none_or(|at| at > now))
        .map(|(id, p)| (id.clone(), queue_priority(inner, p), p.queued_at, report_job(&p.job)))
        .collect();
    candidates.sort_by_key(|(_, priority, queued_at, _)| (*priority, *queued_at));
    let mut read_slots = available_read_slots(inner, session);
    candidates.retain(|(id, _, _, _)| {
        if !read_job(&inner.pending[id].job) { return true; }
        if read_slots == 0 { return false; }
        read_slots -= 1;
        true
    });
    let selected_ids: Vec<String>;
    if parallel_reports {
        // Keep all side-effectful and health work serial. Only report media
        // jobs can be claimed as a batch because each job owns its own tab.
        let active_reports = inner.pending.values()
            .filter(|pending| pending.session == session && pending.sent && report_job(&pending.job))
            .count();
        let available_reports = MAX_PARALLEL_REPORTS.saturating_sub(active_reports);
        if available_reports == 0 || active_reports > 0 {
            return vec![];
        }
        if let Some((id, (false, _), _, true)) = candidates.first() {
            selected_ids = vec![id.clone()];
        } else if let Some((id, _, _, _)) = candidates.iter().find(|(_, _, _, is_report)| !*is_report) {
            selected_ids = vec![id.clone()];
        } else {
            selected_ids = candidates.iter().filter(|(_, _, _, is_report)| *is_report).take(available_reports).map(|(id, _, _, _)| id.clone()).collect();
        }
    } else {
        selected_ids = candidates.into_iter().take(if single { 1 } else { usize::MAX }).map(|(id, _, _, _)| id).collect();
    }
    selected_ids.into_iter().filter_map(|id| dispatch(inner, id)).collect()
}

fn report_job(job: &Value) -> bool {
    matches!(job["type"].as_str(), Some("flight-dji-list") | Some("flight-dji-image"))
}
fn report_read(job: &Value) -> bool {
    report_job(job) || job["type"] == "dji-tasks"
}

// Read-only probe: never register a browser session or deliver queued jobs.
async fn diagnose(
    State(bridge): State<Bridge>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(Json(json!({"instanceId": bridge.instance_id()})))
}
#[derive(Deserialize)]
struct Completion {
    session: String,
    id: String,
    data: Option<Value>,
    error: Option<String>,
    #[serde(rename = "photoSteps", default)]
    photo_steps: Value,
}

// Never copy arbitrary renderer metadata (image data, URLs or page text) into logs.
fn photo_timings(steps: &Value) -> Vec<Value> {
    steps.as_array().into_iter().flatten().take(40).filter_map(|step| {
        let stage = step["stage"].as_str()?;
        let status = step["status"].as_str()?;
        let attempt = step["attempt"].as_u64()?;
        let ms = step["ms"].as_u64()?;
        if !matches!(stage, "read" | "inspect" | "prepare" | "screenshot" | "recalibrate"
            | "normalize" | "capture-inspect" | "restore" | "transfer")
            || !matches!(status, "ok" | "timeout" | "error") || !(1..=3).contains(&attempt) {
            return None;
        }
        Some(json!({"stage": stage, "status": status, "attempt": attempt, "ms": ms}))
    }).collect()
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelFlight {
    event_id: String,
}
#[derive(Deserialize)]
struct ImageChunk { session: String, id: String, offset: usize, chunk: String }

async fn image_chunk(
    State(bridge): State<Bridge>, headers: HeaderMap, Json(input): Json<ImageChunk>,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers) { return Err(StatusCode::FORBIDDEN); }
    let mut inner = bridge.0.lock().unwrap();
    let pending = inner.pending.get_mut(&input.id)
        .filter(|p| p.sent && p.session == input.session &&
            (p.job["type"] == "flight-dji-image" || chunked_map(&p.job)))
        .ok_or(StatusCode::NOT_FOUND)?;
    if input.offset != pending.image_base64.len() || input.chunk.is_empty() {
        return Err(StatusCode::CONFLICT);
    }
    if chunked_map(&pending.job) && input.offset.saturating_add(input.chunk.len())
        > crate::flight_report::ORIGINAL_MAP_MAX_BYTES.div_ceil(3) * 4 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    pending.image_base64.push_str(&input.chunk);
    Ok(Json(json!({"ok":true})))
}

fn chunked_map(job: &Value) -> bool {
    job["type"] == "flight-airins" && job["captureChart"] == true && job["chunkMapOriginal"] == true
}

fn complete_image_data(size: u64, encoded: &str) -> bool {
    size > 0 && size.div_ceil(3).checked_mul(4) == Some(encoded.len() as u64)
        && (3 - size % 3) % 3 == encoded.bytes().rev().take_while(|&b| b == b'=').count() as u64
}

fn assemble_map(mut data: Value, encoded: String) -> Result<Value, String> {
    let map = data.pointer_mut("/chart/map").and_then(Value::as_object_mut)
        .ok_or("缺少可飞轨迹图回执")?;
    let size = map.remove("byteLength").and_then(|v| v.as_u64()).ok_or("轨迹图缺少原图大小")?;
    if map.contains_key("dataUrl") || map.contains_key("originalDataUrl")
        || size > crate::flight_report::ORIGINAL_MAP_MAX_BYTES as u64 || !complete_image_data(size, &encoded) {
        return Err("可飞轨迹图分块与回执不匹配".into());
    }
    map.insert("originalDataUrl".into(), Value::String(format!("data:image/png;base64,{encoded}")));
    Ok(data)
}

fn assemble_photo(mut data: Value, encoded: String) -> Result<Value, String> {
    let fields = data.as_object_mut().ok_or("照片回执错误")?;
    let size = fields.remove("byteLength").and_then(|v| v.as_u64()).ok_or("照片缺少文件大小")?;
    let mut url = match fields.remove("mime").as_ref().and_then(Value::as_str) {
        Some("image/jpeg") => String::from("data:image/jpeg;base64,"),
        Some("image/png") => String::from("data:image/png;base64,"),
        _ => return Err("照片格式错误".into()),
    };
    if !complete_image_data(size, &encoded) {
        return Err("司空照片分块不完整".into());
    }
    url.push_str(&encoded);
    fields.insert("dataUrl".into(), Value::String(url));
    Ok(data)
}

async fn complete(
    State(bridge): State<Bridge>,
    headers: HeaderMap,
    Json(input): Json<Completion>,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    let (pending, next_step, logger) = {
        let mut inner = bridge.0.lock().unwrap();
        if !inner.pending.get(&input.id).is_some_and(|p| p.session == input.session && p.sent) {
            return Err(StatusCode::NOT_FOUND);
        }
        let pending = inner.pending.remove(&input.id).unwrap();
        let wait = report_job(&pending.job) && pending.job["closeAfter"] != true
            && inner.active_media.as_ref().is_some_and(|(session, key)| {
                session == &pending.session && pending.job["mediaKey"] == *key
            });
        (pending, wait.then(|| inner.media_step.subscribe()), inner.logger.clone())
    };
    if pending.job["type"] == "flight-dji-image" {
        if let Some(log) = logger {
            log.record("info", "report", "photo.capture", "司空照片采集分步耗时",
                json!({"requestId":input.id,"name":pending.job["name"],"steps":photo_timings(&input.photo_steps)}));
        }
    }
    let result = match (input.data, input.error) {
        (_, Some(error)) => Err(error.chars().take(500).collect()),
        (Some(data), None) if pending.job["type"] == "flight-dji-image" => assemble_photo(data, pending.image_base64),
        (Some(data), None) if chunked_map(&pending.job) => assemble_map(data, pending.image_base64),
        (Some(data), None) => Ok(data),
        _ => Err("插件未返回采集数据。".into()),
    };
    // The worker polls immediately after /complete returns. Let the collector
    // validate this receipt and enqueue its next image first, or that image
    // often waits for the next 15 s heartbeat. Never hold the bridge lock here.
    let success = result.is_ok();
    if pending.result.send(result).is_ok() && success {
        if let Some(mut step) = next_step {
            let _ = tokio::time::timeout(Duration::from_millis(800), step.changed()).await;
        }
    }
    Ok(Json(json!({ "ok": true })))
}
#[derive(Deserialize)]
struct HealthProgressInput { session: String, id: String, stage: String }
fn health_job(job: &Value) -> bool {
    matches!(job["type"].as_str(), Some("site-health" | "jiangsu-health" | "airins-health-open" | "dji-health-open"))
}
fn health_stage(stage: &str) -> Option<&'static str> {
    match stage {
        "loading" => Some("正在等待网站页面加载"),
        "waking" => Some("正在唤醒休眠页面，并等待页面恢复"),
        "focus_wait" => Some("等待其他网站完成唤醒，即将激活此页面"),
        "activating" => Some("正在短暂激活页面，恢复后台渲染"),
        "reading" => Some("正在验证登录与业务访问"),
        _ => None,
    }
}
async fn health_progress(State(bridge): State<Bridge>, headers: HeaderMap, Json(input): Json<HealthProgressInput>) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers) { return Err(StatusCode::FORBIDDEN); }
    let message = health_stage(&input.stage).ok_or(StatusCode::BAD_REQUEST)?;
    let mut inner = bridge.0.lock().unwrap();
    let pending = inner.pending.get_mut(&input.id)
        .filter(|p| p.session == input.session && p.sent && health_job(&p.job))
        .ok_or(StatusCode::NOT_FOUND)?;
    pending.job["healthProgress"] = json!(message);
    Ok(Json(json!({"ok":true})))
}

impl Bridge {
    pub(crate) fn check_report_workspace(&self, session: &str) -> Result<(), String> {
        let mut inner = self.0.lock().unwrap();
        prune(&mut inner);
        if matches!(inner.workspace_owners.get(session), Some(WorkspaceOwner::Manual)) {
            return Err(MANUAL_DRAFT_NOTICE.into());
        }
        Ok(())
    }
    pub(crate) async fn begin_media_collection(&self, session: &str, key: String) -> MediaCollection {
        let lock = self.0.lock().unwrap().media_lock.clone();
        let guard = lock.lock_owned().await;
        self.0.lock().unwrap().active_media = Some((session.to_owned(), key));
        MediaCollection { bridge: self.clone(), _guard: guard }
    }
    pub(crate) fn owns_draft(&self, id: &str) -> bool {
        self.0.lock().unwrap().workspace_owners.values().any(|owner|
            matches!(owner, WorkspaceOwner::Draft { event_id } if event_id == id))
    }
    pub(crate) fn cancel_queued_flight(&self, event_id: &str) {
        let mut inner = self.0.lock().unwrap();
        let mut removed = inner.pending.extract_if(|_, p| !p.sent &&
            ((p.job["type"] == "dji-prepare" && p.job["eventId"] == event_id) || p.job["preflightEventId"] == event_id));
        for (_, pending) in &mut removed {
            pending.reject_before_dispatch("用户已取消本次作业".into());
        }
    }
    pub fn start(&self, app: tauri::AppHandle) {
        use tauri::Manager;
        self.0.lock().unwrap().flight_db_path = app.path().app_data_dir().ok().map(|path| path.join("monitoring.sqlite3"));
        self.0.lock().unwrap().readiness = Some(app.state::<crate::readiness::Readiness>().inner().clone());
        self.0.lock().unwrap().logger = Some(
            app.state::<crate::runtime_log::RuntimeLog>()
                .inner()
                .clone(),
        );
        let bridge = self.clone();
        tauri::async_runtime::spawn(async move {
            let listener = match tokio::net::TcpListener::bind(ADDRESS).await {
                Ok(listener) => listener,
                Err(error) => {
                    let advice = if error.kind() == std::io::ErrorKind::AddrInUse {
                        "端口已被占用，请检查是否重复运行客户端或有其他程序占用此端口。"
                    } else {
                        "请运行本机连接诊断，检查系统权限或安全软件的拦截记录。"
                    };
                    bridge.0.lock().unwrap().error = Some(format!(
                        "本地连接端口 {ADDRESS} 无法启动：{error}。{advice}"
                    ));
                    return;
                }
            };
            let router = Router::new()
                .route("/diagnose", post(diagnose))
                .route("/heartbeat", post(heartbeat))
                .route("/complete", post(complete))
                .route("/image-chunk", post(image_chunk).layer(DefaultBodyLimit::max(5 * 1024 * 1024)))
                .route("/photo-chunk", post(image_chunk).layer(DefaultBodyLimit::max(5 * 1024 * 1024)))
                .route("/health-progress", post(health_progress))
                .route("/cancel-flight", post(move |headers: HeaderMap, Json(input): Json<CancelFlight>| {
                    let app = app.clone();
                    async move {
                        if !authorized(&headers) { return Err(StatusCode::FORBIDDEN); }
                        crate::flight::cancel_flight(app, input.event_id).map_err(|_| StatusCode::CONFLICT)?;
                        Ok::<_, StatusCode>(Json(json!({"ok":true})))
                    }
                }))
                // Full-resolution annotation and chart captures still use a single completion.
                .layer(DefaultBodyLimit::max(68 * 1024 * 1024))
                .layer(middleware::from_fn(cors))
                .with_state(bridge.clone());
            if let Err(error) = axum::serve(listener, router).await {
                bridge.0.lock().unwrap().error = Some(format!("本地连接服务停止：{error}"));
            }
        });
    }
    pub fn busy(&self) -> bool {
        !self.0.lock().unwrap().pending.is_empty()
    }
    pub(crate) fn instance_id(&self) -> String {
        self.0.lock().unwrap().instance_id.clone()
    }
    pub(crate) async fn wait_for_heartbeat(&self, since: Instant, timeout: Duration) -> bool {
        let deadline = since + timeout;
        loop {
            // Observe real incoming heartbeats without clearing leases or claiming jobs.
            if self.0.lock().unwrap().clients.values().any(|client| {
                client.last_seen >= since
                    && client.last_seen <= deadline
                    && client.last_seen.elapsed() < TTL
            }) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
        }
    }
    pub fn status(&self) -> BridgeStatus {
        let mut inner = self.0.lock().unwrap();
        prune(&mut inner);
        BridgeStatus {
            session: (inner.clients.len() == 1).then(|| inner.clients.keys().next().unwrap().clone()),
            connected: !inner.clients.is_empty(),
            clients: inner.clients.len(),
            versions: inner.clients.values().map(|c| c.version.clone()).collect(),
            tabs: inner
                .clients
                .iter()
                .flat_map(|(session, c)| {
                    c.tabs.iter().map(move |tab| TabStatus {
                        session: session.clone(),
                        tab: tab.clone(),
                    })
                })
                .collect(),
            error: inner.error.clone(),
        }
    }
    pub fn single_session(&self) -> Result<String, String> {
        let mut inner = self.0.lock().unwrap();
        prune(&mut inner);
        let sessions: Vec<_> = inner
            .clients
            .iter()
            .filter(|(_, client)| crate::readiness::compatible(&client.version))
            .map(|(session, _)| session.clone())
            .collect();
        if sessions.len() != 1 {
            return Err(session_count_error(inner.clients.len(), sessions.len()));
        }
        Ok(sessions[0].clone())
    }
    pub async fn capture(&self, session: String, tab_id: i64) -> Result<Value, String> {
        self.request(session, tab_id, json!({"type": "capture"}))
            .await
    }
    pub fn hourly_target(
        &self,
        verified: &crate::readiness::SiteHealth,
    ) -> Result<(String, i64), String> {
        let mut inner = self.0.lock().unwrap();
        prune(&mut inner);
        let mut targets: Vec<_> = inner
            .clients
            .iter()
            .flat_map(|(session, client)| {
                client
                    .tabs
                    .iter()
                    .filter(move |tab| {
                        crate::readiness::compatible(&client.version)
                            && tab.status == "complete"
                            && crate::monitoring::source_page(&tab.url)
                            && verified.state == "ready"
                            && verified.session.as_deref() == Some(session.as_str())
                            && verified.tab_id == Some(tab.id)
                            && verified.url.as_deref() == Some(tab.url.as_str())
                    })
                    .map(move |tab| (session.clone(), tab.id))
            })
            .collect();
        targets.sort();
        targets.into_iter().next().ok_or_else(|| {
            format!(
                "请连接 v{} 或以上插件并完成江苏大气站登录，系统会直接验证数据接口；如持续未就绪，请重新验证。",
                crate::readiness::MIN_VERSION
            )
        })
    }
    pub async fn prepare_flight(
        &self,
        event_id: &str,
        name: &str,
        route: &crate::flight::FlightRoute,
        auto_submit: bool,
        origin: crate::flight::DraftPhase,
    ) -> Result<Value, String> {
        self.flight_job(event_id, name, route, Some(origin), auto_submit, None).await
    }
    pub async fn submit_flight(&self, event_id: &str, name: &str, route: &crate::flight::FlightRoute, submit_before: i64) -> Result<Value, String> {
        self.flight_job(event_id, name, route, None, false, Some(submit_before)).await
    }
    pub async fn sync_flight_routes(&self) -> Result<Value, String> {
        let session = {
            let mut inner = self.0.lock().unwrap();
            prune(&mut inner);
            let mut sessions: Vec<_> = inner
                .clients
                .iter()
                .filter(|(_, client)| crate::readiness::compatible(&client.version))
                .map(|(id, _)| id.clone())
                .collect();
            sessions.sort();
            if sessions.len() != 1 {
                return Err(session_count_error(inner.clients.len(), sessions.len()));
            }
            sessions.remove(0)
        };
        self.request(session, -1, json!({"type":"dji-routes"})).await
    }
    pub async fn flight_status(&self, event_id: &str, name: &str, expired_draft: bool, lookup_page: Option<u32>, check_dock: bool) -> Result<Value, String> {
        let session = {
            let mut inner = self.0.lock().unwrap();
            prune(&mut inner);
            let sessions: Vec<_> = inner
                .clients
                .iter()
                .filter(|(_, client)| crate::readiness::compatible(&client.version))
                .map(|(id, _)| id.clone())
                .collect();
            if sessions.len() != 1 {
                return Err("请连接唯一的兼容 Chrome 插件以读取司空任务状态。".into());
            }
            sessions[0].clone()
        };
        if event_id.is_empty() || name.is_empty() {
            return Err("司空任务状态参数无效。".into());
        }
        self.request(
            session,
            -1,
            json!({"type":"dji-status","eventId":event_id,"name":name,"submit":false,"expiredDraft":expired_draft,"reconcile":lookup_page.is_some(),"lookupPage":lookup_page,"checkDock":check_dock}),
        )
        .await
    }
    async fn flight_job(
        &self,
        event_id: &str,
        name: &str,
        route: &crate::flight::FlightRoute,
        preparation: Option<crate::flight::DraftPhase>,
        auto_submit: bool,
        submit_before: Option<i64>,
    ) -> Result<Value, String> {
        let session = {
            let mut inner = self.0.lock().unwrap();
            prune(&mut inner);
            let mut sessions: Vec<_> = inner
                .clients
                .iter()
                .filter(|(_, client)| crate::readiness::compatible(&client.version))
                .map(|(id, _)| id.clone())
                .collect();
            sessions.sort();
            if sessions.len() != 1 {
                let reason = session_count_error(inner.clients.len(), sessions.len());
                if preparation.is_none() { return Ok(not_dispatched(event_id, reason)); }
                return Err(reason);
            }
            sessions.remove(0)
        };
        let submit = preparation.is_none();
        let mut job = json!({"type": if submit { "dji-submit" } else { "dji-prepare" }, "eventId":event_id, "name":name, "route":route.name, "routeId":route.route_id, "folderPath":route.folder_path, "submit":submit, "autoSubmit":auto_submit});
        if let Some(end) = submit_before { job["expiresAt"] = json!(end); }
        if let Some(origin) = preparation {
            job["resumingPreparation"] = json!(origin != crate::flight::DraftPhase::New);
            if origin == crate::flight::DraftPhase::LegacyEntryUnopened {
                job["legacyEntryUnopened"] = json!(true);
            }
        }
        self.request(session, -1, job).await
    }
    pub fn health_checks(&self) -> Vec<Value> {
        let inner = self.0.lock().unwrap();
        inner.pending.values().filter(|p| health_job(&p.job)).filter_map(|p| {
            let site = match p.job["type"].as_str()? {
                "jiangsu-health" => "map",
                "airins-health-open" => "sniff",
                "dji-health-open" => "dji",
                _ => {
                    let tab = inner.clients.get(&p.session)?.tabs.iter().find(|t| t.id == p.tab_id)?;
                    match tauri::Url::parse(&tab.url).ok()?.host_str()? {
                        "aai.airins.cn" => "sniff", "fh.dji.com" => "dji", "61.155.4.60" => "map", _ => return None,
                    }
                }
            };
            Some(json!({"id":site,"message":if p.sent { p.job["healthProgress"].as_str().unwrap_or("插件已接收，等待网站验证结果") } else { "等待浏览器插件接收验证任务" },
                "elapsedSeconds":p.queued_at.elapsed().as_secs(),
                "remainingSeconds":p.job["expiresAt"].as_i64().map(|deadline| ((deadline - chrono::Utc::now().timestamp_millis()).max(0) + 999) / 1000),
                "dispatched":p.sent}))
        }).collect()
    }
    pub async fn request(&self, session: String, tab_id: i64, job: Value) -> Result<Value, String> {
        let (logger, owner) = {
            let inner = self.0.lock().unwrap();
            (inner.logger.clone(), inner.workspace_owners.get(&session).cloned())
        };
        let id = Uuid::new_v4().to_string();
        let started = Instant::now();
        let mut metadata = json!({"requestId":id,"type":job["type"],"tabId":tab_id,"eventId":job["eventId"],"parameters":job});
        if report_read(&job) {
            metadata["workspaceOwnerAtRequest"] = json!(owner);
        }
        if let Some(log) = &logger {
            log.record(
                "info",
                "bridge",
                "job.started",
                &browser_job_message("started", job["type"].as_str().unwrap_or_default(), None),
                metadata.clone(),
            );
        }
        let result = self.request_inner(session, tab_id, job, id, Duration::from_secs(120)).await;
        if let Some(log) = &logger {
            let mut details = metadata;
            details["elapsedMs"] = json!(started.elapsed().as_millis() as u64);
            details["error"] = json!(result.as_ref().err());
            log.record(
                if result.is_ok() { "info" } else { "error" },
                "bridge",
                "job.finished",
                &browser_job_message(
                    "finished",
                    details["type"].as_str().unwrap_or_default(),
                    Some(result.is_ok()),
                ),
                details,
            );
        }
        result
    }
    async fn request_inner(&self, session: String, tab_id: i64, job: Value, id: String, queue_timeout: Duration) -> Result<Value, String> {
        let timeout = if health_job(&job) {
            120
        } else if job["type"] == "flight-dji-image" {
            // One photo, including bounded same-viewer retries and original transfer.
            180
        } else if job["type"] == "dji-tasks" {
            65 // Reload, wait for the plan table, then read the bounded task batch.
        } else if job["type"] == "dji-prepare" {
            // Each entry probe can yield immediately. Once the form is ready,
            // allow the bounded field checks and receipt to finish on slow PCs.
            180
        } else if job["type"] == "dji-weather" {
            // 25s navigation + 50s page read + focus cleanup and bridge delivery.
            85
        } else if job["type"] == "dji-routes" {
            // Allow the workspace to navigate, refresh the SPA and then read
            // the route catalogue within the same delivery on a slow machine.
            90
        } else {
            100
        };
        let submitting = job["type"] == "dji-submit";
        let preflight = preflight_id(&job).is_some();
        let event_id = job["eventId"].as_str().unwrap_or_default().to_owned();
        let refused = |detail| Ok(not_dispatched(&event_id, detail));
        let queue_timeout = if submitting {
            let remaining = job["expiresAt"].as_i64().unwrap_or_default().saturating_sub(chrono::Utc::now().timestamp_millis());
            if remaining <= 0 { return refused("提交请求已过期，未派发。".into()); }
            queue_timeout.min(Duration::from_millis(remaining as u64))
        } else { queue_timeout };
        let business_site = crate::readiness::business_site(&job);
        let (tx, rx) = oneshot::channel();
        let (started_tx, mut started_rx) = oneshot::channel();
        let wait_for_workspace;
        let media_request = report_job(&job);
        // Automatic report generation also waits on the task-list sync.
        let report_read = report_read(&job);
        let reconciling = job["type"] == "dji-status" && job["reconcile"] == true;
        {
            let mut inner = self.0.lock().unwrap();
            prune(&mut inner);
            if !workspace_job(&job) && !read_job(&job) && inner.pending.values().filter(|p| !workspace_job(&p.job) && !read_job(&p.job)).count() >= 8 {
                return Err("采集任务过多，请稍后重试。".into());
            }
            let unavailable = |detail| if submitting { refused(detail) } else { Err(detail) };
            let Some(client) = inner.clients.get(&session) else {
                return unavailable("插件未连接，请打开 Chrome 并重新加载插件。".into());
            };
            if !crate::readiness::compatible(&client.version) {
                return unavailable(format!("浏览器插件必须更新：当前 v{}，需要 v{} 或以上。请在 Chrome 扩展管理页重新加载插件。", client.version, crate::readiness::MIN_VERSION));
            }
            if !report_job(&job) && job["type"] != "open-business-site"
                && job["type"] != "dji-prepare"
                && job["type"] != "dji-submit"
                && job["type"] != "dji-open-prepared"
                && job["type"] != "dji-status"
                && job["type"] != "dji-tasks"
                && job["type"] != "dji-routes"
                && job["type"] != "airins-realtime"
                && job["type"] != "airins-health-open"
                && job["type"] != "dji-health-open"
                && job["type"] != "dji-weather"
                && job["type"] != "jiangsu-health"
            {
                let tab = client
                    .tabs
                    .iter()
                    .find(|tab| tab.id == tab_id)
                    .ok_or("页面已关闭，请刷新数据源列表。")?;
                if tab.status != "complete" && !(job["type"] == "site-health" && tab.status == "unloaded") {
                    return Err("页面尚未加载完成，请稍后重试。".into());
                }
            } else if job["type"] == "open-business-site"
                && (tab_id != -1
                    || !job["url"].as_str().is_some_and(allowed_url)
                    || job.as_object().is_none_or(|value| value.len() != 2))
            {
                return Err("托管平台页面参数无效。".into());
            } else if (job["type"] == "dji-tasks" || job["type"] == "dji-routes")
                && (tab_id != -1
                    || job.as_object().is_none_or(|value| {
                        value.keys().any(|key| {
                            if job["type"] == "dji-routes" { key != "type" } else { !matches!(key.as_str(), "type" | "cursor" | "includeHistory") }
                        })
                    })
                    || (job["type"] == "dji-tasks" && job
                        .get("includeHistory")
                        .is_some_and(|value| !value.is_boolean()))
                )
            {
                return Err(if job["type"] == "dji-routes" { "司空航线同步参数无效。" } else { "司空任务同步参数无效。" }.into());
            } else if (job["type"] == "airins-health-open" || job["type"] == "dji-health-open")
                && (tab_id != -1 || job.as_object().is_none_or(|value| value.len() != 1))
            {
                return Err("后台网站验证任务参数无效。".into());
            } else if job["type"] == "dji-weather" && (tab_id != -1 || job.as_object().is_none_or(|obj| {
                obj.keys().any(|k| !matches!(k.as_str(), "type" | "preflightEventId"))
                    || obj.get("preflightEventId").is_some_and(|id| id.as_str().is_none_or(|id| Uuid::parse_str(id).is_err()))
            })) {
                return Err("后台网站验证任务参数无效。".into());
            } else if job["type"] == "jiangsu-health"
                && (tab_id < -1 || job.as_object().is_none_or(|value| value.len() != 1))
            {
                return Err("江苏大气站验证任务参数无效。".into());
            } else if !report_job(&job) && job["type"] != "open-business-site"
                && job["type"] != "dji-tasks"
                && job["type"] != "dji-routes"
                && job["type"] != "airins-realtime"
                && job["type"] != "airins-health-open"
                && job["type"] != "dji-health-open"
                && job["type"] != "dji-weather"
                && job["type"] != "jiangsu-health"
                && (tab_id != -1 || job["submit"] != (job["type"] == "dji-submit"))
            {
                return Err("司空任务类型与提交标记不匹配。".into());
            }
            if (report_read || reconciling) && matches!(inner.workspace_owners.get(&session), Some(WorkspaceOwner::Manual)) {
                return Err(MANUAL_DRAFT_NOTICE.into());
            }
            if preflight && matches!(inner.workspace_owners.get(&session), Some(WorkspaceOwner::Manual)) {
                return Err(DRAFT_WAIT.into());
            }
            if automatic_media(&job) && inner.pending.values().any(|p| p.session == session && launch_job(&p.job)) {
                return Err(FLIGHT_PRIORITY.into());
            }
            let mut job = job;
            if let Some(id) = preflight_id(&job) {
                if let Some(path) = inner.flight_db_path.as_deref() {
                    let db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
                    db.busy_timeout(Duration::ZERO).map_err(|e| e.to_string())?;
                    let active: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM monitor_settings WHERE key='flight_event'
                        AND json_extract(value,'$.id')=? AND json_extract(value,'$.status')='preparing')", [id], |r| r.get(0)).map_err(|e| e.to_string())?;
                    if !active { return Err("本次准备任务已结束，已取消浏览器请求。".into()); }
                }
            }
            if launch_job(&job) && (active_workspace_job(&inner, &session)
                || inner.workspace_owners.get(&session).is_some_and(|owner| !owner.allows(&job))) {
                job["queuedForWorkspace"] = json!(true);
            }
            if matches!(job["type"].as_str(), Some("site-health" | "capture"))
                && client.tabs.iter().any(|tab| tab.id == tab_id && dji_url(&tab.url)) {
                job["djiWorkspace"] = json!(true);
            }
            wait_for_workspace = workspace_job(&job);
            if launch_job(&job) { yield_automatic_media(&mut inner, &session); }
            if !wait_for_workspace || report_read || preflight {
                job["expiresAt"] = json!(chrono::Utc::now().timestamp_millis() + queue_timeout.as_millis() as i64);
            }
            inner.pending.insert(
                id.clone(),
                Pending {
                    image_base64: String::new(),
                    session: session.clone(),
                    tab_id,
                    sent: false,
                    queued_at: Instant::now(),
                    dispatched: Some(started_tx),
                    execution_timeout: timeout,
                    job,
                    result: tx,
                },
            );
            if media_request { inner.media_step.send_replace(()); }
        }
        // A caller can close while this job waits on somebody else's draft.
        // Once delivered, keep the browser operation reserved until its receipt or expiry.
        let _queued = QueuedRequest { bridge: self, id: &id };
        // Queue waiting and actual execution have separate deadlines.
        loop {
            match tokio::time::timeout(queue_timeout, &mut started_rx).await {
                Ok(Ok(decision)) => {
                    if let Err(reason) = decision {
                        return if submitting { refused(reason) } else { Err(reason) };
                    }
                    break;
                }
                other => {
                    let mut inner = self.0.lock().unwrap();
                    // Heartbeats can continue indefinitely behind a draft or stuck navigation.
                    if other.is_err() && (submitting || preflight) {
                        if inner.pending.get(&id).is_some_and(|p| p.sent) { break; }
                        if inner.pending.remove(&id).is_some() && submitting {
                            return refused("提交请求排队已过期，未派发，请核查原草稿。".into());
                        }
                        return Err("司空起飞任务排队超时，请检查工作页状态。".into());
                    }
                    if other.is_err() && (report_read || reconciling) {
                        if inner.pending.get(&id).is_some_and(|p| p.sent) { break; }
                        inner.pending.remove(&id);
                        return Err(match inner.workspace_owners.get(&session) {
                            Some(WorkspaceOwner::Draft { .. } | WorkspaceOwner::Manual) =>
                                "司空资料读取排队超时，工作页有待处理的巡查计划，请核对计划状态后重试。",
                            _ => "司空资料读取排队超过 2 分钟，请检查司空工作页是否加载完成后重试。",
                        }.into());
                    }
                    if other.is_err() && wait_for_workspace && inner.clients.get(&session).is_some_and(|c| c.last_seen.elapsed() < TTL) {
                        continue;
                    }
                    inner.pending.remove(&id);
                    return Err(if other.is_err() && !wait_for_workspace { "浏览器任务排队超时，尚未执行网站检查，请稍后重试。" } else { "采集连接已中断。" }.into());
                }
            }
        }
        let started = Instant::now();
        let result = match tokio::time::timeout(Duration::from_secs(timeout), rx).await {
            Ok(Ok(value)) => value,
            Ok(Err(_)) => Err("采集连接已中断。".into()),
            Err(_) => Err("采集超时，请确认 Chrome 正在运行、插件已重新加载，并重试。".into()),
        };
        let readiness = {
            let mut inner = self.0.lock().unwrap();
            inner.pending.remove(&id);
            inner.readiness.clone()
        };
        if let (Some(site), Some(state)) = (business_site, readiness) {
            if !result.as_ref().is_ok_and(|data| data["status"] == "waiting_for_draft") {
                state.business_receipt(site, &session, started, &result);
            }
        }
        result
    }
}
#[tauri::command]
pub fn get_bridge_status(bridge: tauri::State<'_, Bridge>) -> BridgeStatus {
    bridge.status()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photo_diagnostics_only_keep_known_phases_times_and_outcomes() {
        let step = json!({"stage":"screenshot", "status":"timeout", "attempt":1, "ms":35004});
        let mut extra = step.clone();
        extra["url"] = json!("private");
        extra["dataUrl"] = json!("original");
        let unknown = json!({"stage":"not a stage", "status":"timeout", "attempt":1, "ms":0});
        assert_eq!(photo_timings(&json!([null, extra, unknown])), vec![step.clone()]);
        assert_eq!(photo_timings(&Value::Array(vec![step; 200])).len(), 40);
        assert!(photo_timings(&Value::Null).is_empty());
    }

    fn queue_fixture(inner: &mut Inner, session: &str, id: &str, job: Value) -> oneshot::Receiver<Result<Value, String>> {
        let (result, receipt) = oneshot::channel();
        inner.pending.insert(id.into(), Pending {
            image_base64: String::new(), session: session.into(), tab_id: -1, sent: false,
            queued_at: Instant::now() - Duration::from_secs(3600), dispatched: None, execution_timeout: 35, job, result,
        });
        receipt
    }

    fn submission_fixture(inner: &mut Inner, id: &str) -> (tempfile::TempDir, Value) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monitoring.sqlite3");
        let db = crate::monitoring::connect(&path).unwrap();
        inner.flight_db_path = Some(path);
        let hour = crate::monitoring::now().format("%Y-%m-%d %H:00:00").to_string();
        let event = json!({"id":id, "name":"manual", "status":"submitting", "source":"manual",
            "observedAt":hour, "sourceHour":hour, "draftPhase":"formEntered", "draftRouteId":"route",
            "preview":false,"route":"目录 / 测试航线"});
        let settings = crate::settings::Settings { no_fly_periods: vec![], ..Default::default() };
        crate::monitoring::put(&db, "workspace_settings", &serde_json::to_string(&settings).unwrap()).unwrap();
        crate::monitoring::put(&db, "flight_event", &event.to_string()).unwrap();
        crate::monitoring::put(&db, &format!("flight_submission:{hour}"), id).unwrap();
        (dir, json!({"type":"dji-submit", "submit":true, "eventId":id, "name":"manual", "routeId":"route", "route":"测试航线", "folderPath":[{"id":"folder","name":"目录"}],
            "expiresAt":chrono::Utc::now().timestamp_millis()+30_000}))
    }

    #[test]
    fn automatic_media_yields_only_undelivered_photos_in_the_flight_session() {
        let mut inner = Inner::default();
        let photo = json!({"type":"flight-dji-image", "automaticReportStart":1});
        let _running = queue_fixture(&mut inner, "one", "running", photo.clone());
        inner.pending.get_mut("running").unwrap().sent = true;
        let _other = queue_fixture(&mut inner, "two", "other", photo.clone());
        let _manual = queue_fixture(&mut inner, "one", "manual", json!({"type":"flight-dji-image"}));
        let mut automatic = queue_fixture(&mut inner, "one", "queued", photo);
        yield_automatic_media(&mut inner, "one");
        assert_eq!(automatic.try_recv().unwrap().unwrap_err(), FLIGHT_PRIORITY);
        assert_eq!(inner.pending.len(), 3);
        assert!(inner.pending["running"].sent);
    }

    #[test]
    fn flight_queue_expiry_is_final_even_with_a_live_heartbeat() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            let (_dir, job) = {
                let mut inner = bridge.0.lock().unwrap();
                inner.clients.insert(session.clone(), Client { version: crate::readiness::MIN_VERSION.into(),
                    tabs: vec![], last_seen: Instant::now(), activity: WorkerActivity::default() });
                inner.workspace_owners.insert(session.clone(), WorkspaceOwner::Manual);
                submission_fixture(&mut inner, "original")
            };
            let result = tokio::time::timeout(Duration::from_secs(1), bridge.request_inner(
                session.clone(), -1, job, "request".into(), Duration::from_millis(10))).await.unwrap().unwrap();
            assert_eq!(result["status"], "not_dispatched");
            let prepare = json!({"type":"dji-prepare", "eventId":"other", "submit":false});
            assert_eq!(bridge.request(session.clone(), -1, prepare).await.unwrap_err(), DRAFT_WAIT);
            let mut inner = bridge.0.lock().unwrap();
            assert!(inner.pending.is_empty());
            inner.workspace_owners.remove(&session);
            assert!(claim_parallel_reads(&mut inner, &session, false).is_empty());
        });
    }

    #[test]
    fn draft_owner_keeps_all_navigation_queued_and_services_other_sites_and_in_place_health() {
        let mut inner = Inner::default();
        let session = "local";
        let id = "event";
        let (_dir, submit) = submission_fixture(&mut inner, id);
        let deadline = submit["expiresAt"].clone();
        inner.workspace_owners.insert(session.into(), WorkspaceOwner::Draft { event_id: id.into() });
        for (key, job) in [
            ("tasks", json!({"type":"dji-tasks"})), ("routes", json!({"type":"dji-routes"})),
            ("weather", json!({"type":"dji-weather"})), ("media", json!({"type":"flight-dji-image","mediaKey":"m"})),
            ("open", json!({"type":"open-business-site","url":"https://fh.dji.com/"})),
            ("other", json!({"type":"dji-submit","eventId":"other"})),
            ("snapshot", json!({"type":"capture","djiWorkspace":true})),
            ("submit", submit),
            ("health", json!({"type":"dji-health-open"})), ("map", json!({"type":"jiangsu-hourly"})),
        ] { let _receipt = queue_fixture(&mut inner, session, key, job); }
        let jobs = claim_parallel_reads(&mut inner, session, false);
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().any(|job| job["id"] == "map"));
        assert!(jobs.iter().any(|job| job["id"] == "submit" && job["expiresAt"] == deadline));
        assert!(claim_parallel_reads(&mut inner, session, false).is_empty());
        inner.pending.remove("submit");
        let health = claim_parallel_reads(&mut inner, session, false);
        assert_eq!(health.len(), 1);
        assert_eq!(health[0]["id"], "health");
        assert_eq!(health[0]["refreshPage"], false);
        inner.pending.remove("health");
        assert!(claim_parallel_reads(&mut inner, session, false).is_empty());
        inner.workspace_owners.remove(session);
        let jobs = claim_parallel_reads(&mut inner, session, false);
        assert_eq!(jobs.len(), 1, "a free workspace still admits only one shared-page operation");
        assert!(jobs[0]["expiresAt"].as_i64().unwrap() > chrono::Utc::now().timestamp_millis());
    }

    #[test]
    fn worker_activity_preserves_workspace_and_read_capacity_after_native_timeout_or_restart() {
        tauri::async_runtime::block_on(async {
            for parallel in [true, false] {
                let bridge = Bridge::default();
                let session = Uuid::new_v4().to_string();
                let mut headers = HeaderMap::new();
                for (key, value) in [("origin", ORIGIN), ("host", ADDRESS), ("x-taizhou-bridge","1")] {
                    headers.insert(key, value.parse().unwrap());
                }
                let beat = |activity: Option<(bool, usize)>| {
                    let mut input = json!({"session":session,"version":crate::readiness::MIN_VERSION,"tabs":[],"parallelReads":parallel});
                    if let Some((workspace, count)) = activity {
                        input["activeWorkspace"] = json!(workspace);
                        input["activeReadCount"] = json!(count);
                    }
                    heartbeat(State(bridge.clone()), headers.clone(), Json(serde_json::from_value(input).unwrap()))
                };
                {
                    let mut inner = bridge.0.lock().unwrap();
                    let _ = queue_fixture(&mut inner, &session, "weather", json!({"type":"dji-weather"}));
                    for id in ["air1", "air2", "air3", "air4"] {
                        let _ = queue_fixture(&mut inner, &session, id, json!({"type":"airins-health-open"}));
                    }
                }
                // The desktop restarted. Chrome is still executing a workspace read and another site's read.
                let first = beat(Some((true, 2))).await.unwrap().0;
                assert_eq!(first["jobs"].as_array().unwrap().len(), 1);
                assert_eq!(first["jobs"][0]["type"], "airins-health-open");
                {
                    let mut inner = bridge.0.lock().unwrap();
                    // A timeout removes the native receipt while Chrome still has all three slots occupied.
                    inner.pending.remove(first["jobs"][0]["id"].as_str().unwrap());
                }
                assert!(beat(Some((true, 3))).await.unwrap().0["jobs"].as_array().unwrap().is_empty());
                let free = beat(Some((false, 2))).await.unwrap().0;
                assert_eq!(free["jobs"].as_array().unwrap().len(), 2);
                assert!(free["jobs"].as_array().unwrap().iter().any(|job| job["id"] == "weather"));
                {
                    let mut inner = bridge.0.lock().unwrap();
                    for p in inner.pending.values_mut().filter(|p| read_job(&p.job)) { p.sent = true; }
                    let _ = queue_fixture(&mut inner, &session, "extra", json!({"type":"jiangsu-hourly"}));
                }
                // Chrome has not observed the latest native dispatch. Older clients may omit both fields.
                assert!(beat(Some((false, 0))).await.unwrap().0["jobs"].as_array().unwrap().is_empty());
                assert!(beat(None).await.unwrap().0["jobs"].as_array().unwrap().is_empty());
            }
        });
    }

    #[test]
    fn media_owner_survives_gaps_between_images_and_releases_on_collection_end_or_restart() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            let owner = json!({"kind":"media","mediaKey":"a"});
            let mut headers = HeaderMap::new();
            for (key, value) in [("origin", ORIGIN), ("host", ADDRESS), ("x-taizhou-bridge","1")] {
                headers.insert(key, value.parse().unwrap());
            }
            let beat = |bridge: Bridge, busy, active_workspace| heartbeat(State(bridge), headers.clone(), Json(serde_json::from_value(json!({
                "session":session,"version":crate::readiness::MIN_VERSION,"tabs":[],"busy":busy,"activeWorkspace":active_workspace,"parallelReads":true,"djiWorkspaceOwner":owner,
            })).unwrap()));
            let collection = bridge.begin_media_collection(&session, "a".into()).await;
            let _same = queue_fixture(&mut bridge.0.lock().unwrap(), &session, "same", json!({"type":"flight-dji-image","mediaKey":"a"}));
            let _other = queue_fixture(&mut bridge.0.lock().unwrap(), &session, "other", json!({"type":"flight-dji-list","mediaKey":"b"}));
            let _weather = queue_fixture(&mut bridge.0.lock().unwrap(), &session, "weather", json!({"type":"dji-weather"}));
            let first = beat(bridge.clone(), false, false).await.unwrap().0;
            assert_eq!(first["jobs"].as_array().unwrap().len(), 1);
            assert_eq!(first["jobs"][0]["id"], "same");
            assert!(first["releaseDjiWorkspaceOwner"].is_null());
            bridge.0.lock().unwrap().pending.remove("same");
            let idle = beat(bridge.clone(), false, false).await.unwrap().0;
            assert!(idle["jobs"].as_array().unwrap().is_empty());
            assert!(idle["releaseDjiWorkspaceOwner"].is_null());
            drop(collection);
            let release = beat(bridge.clone(), false, false).await.unwrap().0;
            assert_eq!(release["releaseDjiWorkspaceOwner"], owner);
            assert!(release["jobs"].as_array().unwrap().is_empty());
            let restarted = Bridge::default();
            assert!(beat(restarted.clone(), true, false).await.unwrap().0["releaseDjiWorkspaceOwner"].is_null());
            assert!(beat(restarted.clone(), false, true).await.unwrap().0["releaseDjiWorkspaceOwner"].is_null());
            assert_eq!(beat(restarted, false, false).await.unwrap().0["releaseDjiWorkspaceOwner"], owner);
        });
    }

    #[test]
    fn only_the_browser_can_release_an_unowned_manual_draft() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            let mut headers = HeaderMap::new();
            for (key, value) in [("origin", ORIGIN), ("host", ADDRESS), ("x-taizhou-bridge","1")] {
                headers.insert(key, value.parse().unwrap());
            }
            let beat = |owner| heartbeat(State(bridge.clone()), headers.clone(), Json(serde_json::from_value(json!({
                "session":session,"version":crate::readiness::MIN_VERSION,"tabs":[],"parallelReads":true,"djiWorkspaceOwner":owner,
            })).unwrap()));
            assert!(beat(Value::Null).await.unwrap().0["jobs"].as_array().unwrap().is_empty());
            let mut tasks = Box::pin(bridge.request(session.clone(), -1, json!({"type":"dji-tasks"})));
            assert!(tokio::time::timeout(Duration::from_millis(5), &mut tasks).await.is_err());
            let _map = queue_fixture(&mut bridge.0.lock().unwrap(), &session, "map", json!({"type":"jiangsu-hourly"}));
            let _health = queue_fixture(&mut bridge.0.lock().unwrap(), &session, "login", json!({"type":"site-health","djiWorkspace":true}));
            let response = beat(json!({"kind":"manual"})).await.unwrap().0;
            let jobs = response["jobs"].as_array().unwrap();
            assert_eq!(jobs.len(), 2);
            assert!(jobs.iter().any(|j| j["id"] == "login" && j["refreshPage"] == false));
            assert!(jobs.iter().any(|j| j["id"] == "map"));
            assert!(response["releaseDjiWorkspaceOwner"].is_null());
            assert_eq!(response["djiWorkspaceSupported"], true);
            assert_eq!(tokio::time::timeout(Duration::from_secs(1), tasks).await.unwrap().unwrap_err(), MANUAL_DRAFT_NOTICE);
            assert_eq!(bridge.check_report_workspace(&session).unwrap_err(), MANUAL_DRAFT_NOTICE);
            for job in [json!({"type":"flight-dji-list", "mediaKey":"a"}),
                json!({"type":"flight-dji-image", "mediaKey":"a"}), json!({"type":"dji-tasks"}),
                json!({"type":"dji-status","eventId":"old","reconcile":true,"submit":false})] {
                let result = tokio::time::timeout(Duration::from_secs(1), bridge.request(session.clone(), -1, job)).await.unwrap();
                assert_eq!(result.unwrap_err(), MANUAL_DRAFT_NOTICE);
            }
            bridge.0.lock().unwrap().pending.remove("login");
            assert!(beat(json!({"kind":"manual"})).await.unwrap().0["jobs"].as_array().unwrap().is_empty());
            assert!(beat(Value::Null).await.unwrap().0["jobs"].as_array().unwrap().is_empty());
            bridge.check_report_workspace(&session).unwrap();
            let _retry = queue_fixture(&mut bridge.0.lock().unwrap(), &session, "retry", json!({"type":"flight-dji-list"}));
            assert_eq!(beat(Value::Null).await.unwrap().0["jobs"][0]["id"], "retry");
        });
    }

    #[test]
    fn manual_takeover_on_busy_heartbeat_rejects_only_undelivered_report_reads_in_that_session() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            let mut headers = HeaderMap::new();
            for (key, value) in [("origin", ORIGIN), ("host", ADDRESS), ("x-taizhou-bridge", "1")] {
                headers.insert(key, value.parse().unwrap());
            }
            let mut queued = {
                let mut inner = bridge.0.lock().unwrap();
                let queued = queue_fixture(&mut inner, &session, "list", json!({"type":"flight-dji-list"}));
                let _sent = queue_fixture(&mut inner, &session, "sent", json!({"type":"flight-dji-image"}));
                inner.pending.get_mut("sent").unwrap().sent = true;
                let _other = queue_fixture(&mut inner, "other", "other", json!({"type":"dji-tasks"}));
                let _status = queue_fixture(&mut inner, &session, "status", json!({"type":"dji-status"}));
                queued
            };
            let response = heartbeat(State(bridge.clone()), headers, Json(serde_json::from_value(json!({
                "session":session,"version":crate::readiness::MIN_VERSION,"tabs":[],"busy":true,
                "djiWorkspaceOwner":{"kind":"manual"},
            })).unwrap())).await.unwrap().0;
            assert!(response["jobs"].as_array().unwrap().is_empty());
            assert!(response["releaseDjiWorkspaceOwner"].is_null());
            assert_eq!(queued.try_recv().unwrap().unwrap_err(), MANUAL_DRAFT_NOTICE);
            let inner = bridge.0.lock().unwrap();
            assert_eq!(inner.pending.len(), 3);
            assert!(inner.pending["sent"].sent);
            assert!(!inner.pending["other"].sent);
            assert!(!inner.pending["status"].sent);
        });
    }

    #[test]
    fn report_queue_expires_even_with_live_heartbeat_and_preserves_flight_draft() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            {
                let mut inner = bridge.0.lock().unwrap();
                inner.clients.insert(session.clone(), Client {
                    version: crate::readiness::MIN_VERSION.into(), tabs: vec![],
                    last_seen: Instant::now(), activity: WorkerActivity::default(),
                });
                inner.workspace_owners.insert(session.clone(), WorkspaceOwner::Draft { event_id: "active".into() });
            }
            for job in [json!({"type":"flight-dji-list", "mediaKey":"a"}),
                json!({"type":"flight-dji-image", "mediaKey":"a"}), json!({"type":"dji-tasks"}),
                json!({"type":"dji-status","eventId":"old","reconcile":true,"submit":false})] {
                let request = bridge.request_inner(session.clone(), -1, job,
                    Uuid::new_v4().to_string(), Duration::from_millis(10));
                let err = tokio::time::timeout(Duration::from_secs(1), request).await.unwrap().unwrap_err();
                assert!(err.contains("排队超时"));
                let inner = bridge.0.lock().unwrap();
                assert!(inner.pending.is_empty());
                assert_eq!(inner.workspace_owners[&session], WorkspaceOwner::Draft { event_id: "active".into() });
            }
        });
    }

    #[test]
    fn next_photo_is_ready_before_completion_wakes_the_worker() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            let _lease = bridge.begin_media_collection(&session, "a".into()).await;
            let mut headers = HeaderMap::new();
            for (key, value) in [("origin", ORIGIN), ("host", ADDRESS), ("x-taizhou-bridge", "1")] {
                headers.insert(key, value.parse().unwrap());
            }
            let receipt = {
                let mut inner = bridge.0.lock().unwrap();
                inner.clients.insert(session.clone(), Client {
                    version: crate::readiness::MIN_VERSION.into(), tabs: vec![],
                    last_seen: Instant::now(), activity: WorkerActivity::default(),
                });
                let receipt = queue_fixture(&mut inner, &session, "list", json!({"type":"flight-dji-list","mediaKey":"a"}));
                dispatch(&mut inner, "list".into()).unwrap();
                receipt
            };
            let mut response = Box::pin(complete(State(bridge.clone()), headers, Json(Completion {
                photo_steps: Value::Null,
                session: session.clone(), id: "list".into(), data: Some(json!({"files":["one"]})), error: None,
            })));
            assert!(tokio::time::timeout(Duration::from_millis(5), &mut response).await.is_err());
            assert!(receipt.await.unwrap().is_ok());
            let mut image = Box::pin(bridge.request(session.clone(), 1, json!({"type":"flight-dji-image","mediaKey":"a"})));
            assert!(tokio::time::timeout(Duration::from_millis(5), &mut image).await.is_err());
            let _ = tokio::time::timeout(Duration::from_millis(100), response).await.unwrap().unwrap();
            let next = claim_parallel_reads(&mut bridge.0.lock().unwrap(), &session, false);
            assert_eq!(next[0]["type"], "flight-dji-image");
        });
    }

    #[test]
    fn abandoned_workspace_request_is_never_dispatched_later() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = "fixture".to_string();
            bridge.0.lock().unwrap().clients.insert(session.clone(), Client {
                version: crate::readiness::MIN_VERSION.into(), tabs: vec![], last_seen: Instant::now(), activity: WorkerActivity::default(),
            });
            let mut request = Box::pin(bridge.request(session.clone(), -1, json!({"type":"dji-health-open"})));
            assert!(tokio::time::timeout(Duration::from_millis(5), &mut request).await.is_err());
            assert!(bridge.health_checks()[0]["remainingSeconds"].is_null());
            drop(request);
            assert!(bridge.health_checks().is_empty());
            assert!(claim_parallel_reads(&mut bridge.0.lock().unwrap(), &session, false).is_empty());
        });
    }

    #[test]
    fn cancel_releases_only_undelivered_work_for_the_same_flight() {
        let bridge = Bridge::default();
        let mut outcomes = Vec::new();
        for (key, job) in [
            ("prepare",json!({"type":"dji-prepare","eventId":"same"})),
            ("weather",json!({"type":"dji-weather","preflightEventId":"same"})),
            ("submit",json!({"type":"dji-submit","eventId":"same"})),
            ("other",json!({"type":"dji-prepare","eventId":"other"})),
            ("active",json!({"type":"dji-prepare","eventId":"same"})),
        ] { outcomes.push(queue_fixture(&mut bridge.0.lock().unwrap(), "s", key, job)); }
        bridge.0.lock().unwrap().pending.get_mut("active").unwrap().sent = true;
        bridge.cancel_queued_flight("same");
        assert_eq!(bridge.0.lock().unwrap().pending.len(), 3);
        for receipt in &mut outcomes[..2] {
            assert_eq!(receipt.try_recv().unwrap().unwrap_err(), "用户已取消本次作业");
        }
    }

    #[test]
    fn queued_preparations_only_reserve_the_original_draft_on_delivery() {
        tauri::async_runtime::block_on(async {
            use crate::flight::DraftPhase;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("monitoring.sqlite3");
            let db = crate::monitoring::connect(&path).unwrap();
            let bridge = Bridge::default();
            {
                let mut inner = bridge.0.lock().unwrap();
                inner.flight_db_path = Some(path);
                inner.clients.insert("local-fixture".into(), Client {
                    version: crate::readiness::MIN_VERSION.into(), tabs: vec![], last_seen: Instant::now(), activity: WorkerActivity::default(),
                });
            }
            let settings = crate::settings::Settings { no_fly_periods: vec![], ..Default::default() };
            crate::monitoring::put(&db, "workspace_settings", &serde_json::to_string(&settings).unwrap()).unwrap();
            for (origin, status) in [
                (DraftPhase::New, "preparing"), (DraftPhase::LegacyEntryUnopened, "preparing"),
                (DraftPhase::Requested, "preparing"), (DraftPhase::New, "canceled"),
            ] {
                let saved = json!({"id":"fixture","status":status,"draftPhase":origin,"source":"preview",
                    "name":"演练", "preview":true, "observedAt":"2026-12-28 09:00:00"});
                crate::monitoring::put(&db, "flight_event", &saved.to_string()).unwrap();
                let worker = bridge.clone();
                let result = tauri::async_runtime::spawn(async move {
                    worker.prepare_flight("fixture", "演练", &crate::flight::FlightRoute::default(), false, origin).await
                });
                for _ in 0..100 {
                    if bridge.busy() { break; }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let event = || serde_json::from_str::<Value>(&crate::monitoring::setting(&db, "flight_event").unwrap().unwrap()).unwrap();
                assert_eq!(event(), saved);
                let jobs = claim_jobs(&mut bridge.0.lock().unwrap(), "local-fixture", true, false);
                if status == "canceled" {
                    assert!(jobs.is_empty());
                    assert!(result.await.unwrap().is_err());
                    assert_eq!(event(), saved);
                } else {
                    assert_eq!(jobs.len(), 1);
                    assert_eq!(jobs[0]["resumingPreparation"], origin != DraftPhase::New);
                    assert_eq!(jobs[0].get("legacyEntryUnopened"), (origin == DraftPhase::LegacyEntryUnopened).then_some(&Value::Bool(true)));
                    assert_eq!(event()["draftPhase"], "requested");
                    let pending = bridge.0.lock().unwrap().pending.remove(jobs[0]["id"].as_str().unwrap()).unwrap();
                    pending.result.send(Ok(json!({"submitted":false}))).unwrap();
                    assert!(result.await.unwrap().is_ok());
                }
            }
        });
    }

    #[test]
    fn photo_completion_requires_all_chunks_and_exact_padding() {
        let metadata = json!({"mime":"image/jpeg","byteLength":5});
        let encoded = ["/9j/", "AQI="].concat();
        assert_eq!(assemble_photo(metadata.clone(), encoded.clone()).unwrap()["dataUrl"],
            "data:image/jpeg;base64,/9j/AQI=");
        assert!(assemble_photo(metadata.clone(), "/9j/".into()).is_err());
        assert!(assemble_photo(json!({"mime":"image/jpeg","byteLength":6}), encoded).is_err());
    }

    #[test]
    fn map_chunks_are_bound_to_a_delivered_capture_and_completed_once() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let (tx, rx) = oneshot::channel();
            bridge.0.lock().unwrap().pending.insert("map".into(), Pending {
                image_base64: String::new(), session: "s".into(), tab_id: 1, sent: false,
                queued_at: Instant::now(), dispatched: None, execution_timeout: 100,
                job: json!({"type":"flight-airins","captureChart":true,"chunkMapOriginal":true}), result: tx,
            });
            let mut headers = HeaderMap::new();
            headers.insert("origin", ORIGIN.parse().unwrap());
            headers.insert("host", ADDRESS.parse().unwrap());
            headers.insert("x-taizhou-bridge", "1".parse().unwrap());
            let chunk = |session: &str, offset, text: &str| image_chunk(State(bridge.clone()), headers.clone(),
                Json(ImageChunk { session: session.into(), id: "map".into(), offset, chunk: text.into() }));
            assert_eq!(chunk("s", 0, "iVBO").await.unwrap_err(), StatusCode::NOT_FOUND);
            dispatch(&mut bridge.0.lock().unwrap(), "map".into());
            assert_eq!(chunk("other", 0, "iVBO").await.unwrap_err(), StatusCode::NOT_FOUND);
            assert!(chunk("s", 0, "iVBO").await.is_ok());
            assert_eq!(chunk("s", 0, "iVBO").await.unwrap_err(), StatusCode::CONFLICT);
            assert!(chunk("s", 4, "Rw==").await.is_ok());
            let metadata = json!({"chart":{"map":{"byteLength":4}}});
            assert!(assemble_map(metadata.clone(), "iVBO".into()).is_err());
            assert!(assemble_map(metadata.clone(), "iVBORw=A".into()).is_err());
            assert!(complete(State(bridge.clone()), headers.clone(), Json(Completion {
                photo_steps: Value::Null,
                id: "map".into(), session: "s".into(), error: None, data: Some(metadata),
            })).await.is_ok());
            let result = rx.await.unwrap().unwrap();
            assert_eq!(result["chart"]["map"], json!({"originalDataUrl":"data:image/png;base64,iVBORw=="}));
            assert_eq!(chunk("s", 0, "iVBO").await.unwrap_err(), StatusCode::NOT_FOUND);
        });
    }

    #[test]
    fn health_progress_tracks_delivery_and_rejects_unrelated_receipts() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let (tx, _rx) = oneshot::channel();
            bridge.0.lock().unwrap().pending.insert("check".into(), Pending {
                image_base64: String::new(),
                session:"session".into(), tab_id:-1, sent:false,
                queued_at:Instant::now() - Duration::from_secs(16), dispatched:None,
                execution_timeout:120,
                job:json!({"type":"airins-health-open","expiresAt":chrono::Utc::now().timestamp_millis()+120_000}), result:tx,
            });
            let checks = bridge.health_checks();
            assert_eq!(checks[0]["id"], "sniff");
            assert_eq!(checks[0]["dispatched"], false);
            assert_eq!(checks[0]["elapsedSeconds"], 16);
            let mut headers = HeaderMap::new();
            headers.insert("origin", ORIGIN.parse().unwrap());
            headers.insert("host", ADDRESS.parse().unwrap());
            headers.insert("x-taizhou-bridge", "1".parse().unwrap());
            let input = |session:&str, stage:&str| Json(HealthProgressInput {session:session.into(), id:"check".into(), stage:stage.into()});
            assert!(matches!(health_progress(State(bridge.clone()), headers.clone(), input("session","reading")).await, Err(StatusCode::NOT_FOUND)));
            dispatch(&mut bridge.0.lock().unwrap(), "check".into());
            assert!(matches!(health_progress(State(bridge.clone()), headers.clone(), input("wrong","reading")).await, Err(StatusCode::NOT_FOUND)));
            assert!(matches!(health_progress(State(bridge.clone()), headers.clone(), input("session","arbitrary text")).await, Err(StatusCode::BAD_REQUEST)));
            assert!(health_progress(State(bridge.clone()), headers, input("session","activating")).await.is_ok());
            let checks = bridge.health_checks();
            assert_eq!(checks[0]["dispatched"], true);
            assert_eq!(checks[0]["message"], "正在短暂激活页面，恢复后台渲染");
            assert!(checks[0]["remainingSeconds"].as_i64().unwrap() <= 120);
            bridge.0.lock().unwrap().pending.clear();
            assert!(bridge.health_checks().is_empty());
        });
    }

    #[test]
    fn reads_bypass_busy_serial_work_with_a_small_batch_and_get_fresh_deadlines() {
        let mut inner = Inner::default();
        let mut receivers = Vec::new();
        let (_dir, submit) = submission_fixture(&mut inner, "event");
        for i in 0..42 {
            let (tx, _rx) = oneshot::channel();
            let (started, receiver) = oneshot::channel();
            receivers.push(receiver);
            inner.pending.insert(i.to_string(), Pending {
                image_base64: String::new(),
                session: "a".into(), tab_id: i, sent: i == 0,
                queued_at: Instant::now(), dispatched: Some(started), execution_timeout: 35,
                job: if i < 2 { submit.clone() } else { json!({"type":"site-health", "expiresAt":chrono::Utc::now().timestamp_millis()+1_000}) }, result: tx,
            });
        }
        let reads = claim_parallel_reads(&mut inner, "a", true);
        assert_eq!(reads.len(), MAX_PARALLEL_READS);
        assert!(reads.iter().all(|job| read_job(job) && job["expiresAt"].as_i64().unwrap() > chrono::Utc::now().timestamp_millis() + 30_000));
        assert!(!inner.pending["1"].sent, "a second submit must wait");
        assert_eq!(receivers[2].try_recv().unwrap(), Ok(()), "execution timer starts on delivery");
        assert!(claim_parallel_reads(&mut inner, "a", false).is_empty());
        inner.pending.remove("0");
        let next = claim_parallel_reads(&mut inner, "a", false);
        assert!(next.iter().any(|job| job["type"] == "dji-submit"));
    }

    #[test]
    fn automatic_report_read_that_aged_in_the_queue_never_reaches_the_plugin() {
        let mut inner = Inner::default();
        let (result, _receipt) = oneshot::channel();
        let (started, mut waiter) = oneshot::channel();
        let old_start = (chrono::Utc::now() - chrono::Duration::days(2)).timestamp_millis();
        inner.pending.insert("photo".into(), Pending {
            image_base64: String::new(), session: "a".into(), tab_id: 8, sent: false,
            queued_at: Instant::now(), dispatched: Some(started), execution_timeout: 100,
            job: json!({"type":"flight-dji-image","automaticReportStart":old_start}), result,
        });
        assert!(claim_jobs(&mut inner, "a", true, false).is_empty());
        assert!(waiter.try_recv().unwrap().unwrap_err().contains("跨日"));
        assert!(inner.pending.is_empty());
    }

    #[test]
    fn single_job_dispatch_prioritizes_new_weather_between_background_jobs() {
        let mut inner = Inner::default();
        let mut insert = |id: &str, kind: &str, session: &str, expires: i64| {
            let (tx, _) = oneshot::channel();
            inner.pending.insert(
                id.into(),
                Pending {
                    image_base64: String::new(),
                    session: session.into(),
                    tab_id: -1,
                    sent: false,
                    queued_at: Instant::now(), dispatched: None, execution_timeout: 35,
                    job: json!({"type":kind,"expiresAt":expires}),
                    result: tx,
                },
            );
        };
        let future = chrono::Utc::now().timestamp_millis() + 100000;
        insert("history", "dji-tasks", "a", future);
        insert("media", "flight-dji-image", "a", future);
        insert("other-weather", "dji-weather", "b", future);
        insert("expired-weather", "dji-weather", "a", 1);
        let first = claim_jobs(&mut inner, "a", true, false);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["id"], "media");
        assert!(claim_jobs(&mut inner, "a", true, false).is_empty());
        inner.pending.remove("media");
        let (tx, _) = oneshot::channel();
        inner.pending.insert(
            "new-weather".into(),
            Pending {
                image_base64: String::new(),
                session: "a".into(),
                tab_id: -1,
                sent: false,
                queued_at: Instant::now(), dispatched: None, execution_timeout: 35,
                job: json!({"type":"dji-weather","expiresAt":future}),
                result: tx,
            },
        );
        assert_eq!(claim_jobs(&mut inner, "a", true, false)[0]["id"], "new-weather");
        inner.pending.remove("new-weather");
        assert_eq!(claim_jobs(&mut inner, "a", true, false)[0]["id"], "history");
        assert!(!inner.pending["other-weather"].sent);
        assert!(!inner.pending["expired-weather"].sent);
    }
    #[test]
    fn report_dispatch_claims_one_media_job_only_after_serial_work() {
        let mut inner = Inner::default();
        let future = chrono::Utc::now().timestamp_millis() + 100000;
        for (id, kind) in [("one", "flight-dji-list"), ("two", "flight-dji-image"), ("three", "flight-dji-image"), ("four", "flight-dji-image"), ("history", "dji-tasks")] {
            let (tx, _) = oneshot::channel();
            inner.pending.insert(id.into(), Pending {
                image_base64: String::new(),
                session: "a".into(), tab_id: 2, sent: false, queued_at: Instant::now(), dispatched: None, execution_timeout: 35,
                job: json!({"type": kind, "expiresAt": future}), result: tx,
            });
        }
        let serial = claim_jobs(&mut inner, "a", true, true);
        assert_eq!(serial.len(), 1);
        assert_eq!(serial[0]["type"], "dji-tasks");
        inner.pending.remove("history");
        let batch = claim_jobs(&mut inner, "a", true, true);
        assert_eq!(batch.len(), 1);
        assert!(batch.iter().all(|job| report_job(job)));
        assert!(claim_jobs(&mut inner, "a", true, true).is_empty());
    }

    #[test]
    fn parallel_read_dispatch_is_bounded_for_low_spec_browsers() {
        let mut inner = Inner::default();
        let future = chrono::Utc::now().timestamp_millis() + 100000;
        for id in 0..12 {
            let (tx, _) = oneshot::channel();
            inner.pending.insert(id.to_string(), Pending {
                image_base64: String::new(),
                session: "a".into(), tab_id: id, sent: false, queued_at: Instant::now(),
                dispatched: None, execution_timeout: 35,
                job: json!({"type":"capture", "expiresAt": future}), result: tx,
            });
        }
        let batch = claim_parallel_reads(&mut inner, "a", false);
        assert_eq!(batch.len(), MAX_PARALLEL_READS);
        assert!(batch.iter().all(|job| read_job(job)));
        assert_eq!(inner.pending.values().filter(|pending| pending.sent).count(), MAX_PARALLEL_READS);
    }

    #[test]
    fn diagnostic_receipt_requires_authorization_and_never_creates_a_session() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            assert_ne!(bridge.instance_id(), Bridge::default().instance_id());
            let mut headers = HeaderMap::new();
            assert_eq!(
                diagnose(State(bridge.clone()), headers.clone())
                    .await
                    .unwrap_err(),
                StatusCode::FORBIDDEN
            );
            headers.insert("origin", ORIGIN.parse().unwrap());
            headers.insert("host", ADDRESS.parse().unwrap());
            headers.insert("x-taizhou-bridge", "1".parse().unwrap());
            let result = diagnose(State(bridge.clone()), headers).await.unwrap();
            assert_eq!(result.0["instanceId"], bridge.instance_id());
            assert!(!bridge.status().connected);
            assert!(!bridge.busy());
        });
    }
    #[test]
    fn hourly_target_uses_the_api_verified_tab_and_rejects_navigation() {
        let bridge = Bridge::default();
        let url = "http://61.155.4.60:18080/#/home/map";
        bridge.0.lock().unwrap().clients.insert("session".into(), Client {
            version: crate::readiness::MIN_VERSION.into(),
            last_seen: Instant::now(), activity: WorkerActivity::default(),
            tabs: [1, 2].into_iter().map(|id| BrowserTab {
                purpose: None,
                id, title: "fixture".into(), url: url.into(), status: "complete".into(),
            }).collect(),
        });
        let mut verified = crate::readiness::SiteHealth {
            id: "map".into(), state: "ready".into(), message: "fixture".into(),
            reason: None,
            checked_at: None, session: Some("session".into()), tab_id: Some(2), url: Some(url.into()),
        };
        assert_eq!(bridge.hourly_target(&verified).unwrap(), ("session".into(), 2));
        verified.url = Some("http://61.155.4.60:18080/#/login".into());
        assert!(bridge.hourly_target(&verified).is_err());
        verified.url = Some(url.into());
        verified.state = "login_required".into();
        assert!(bridge.hourly_target(&verified).is_err());
    }
    #[test]
    fn rejects_untrusted_urls() {
        assert!(allowed_url("https://fh.dji.com/project"));
        assert!(allowed_url("http://61.155.4.60:18080/#/home/map"));
        for url in [
            "https://fh.dji.com.evil.test/",
            "http://fh.dji.com/",
            "https://fh.dji.com:444/",
            "https://user@fh.dji.com/",
            "file:///etc/passwd",
        ] {
            assert!(!allowed_url(url), "{url}");
        }
    }
    #[test]
    fn requires_exact_extension_origin_and_local_host() {
        let mut headers = HeaderMap::new();
        headers.insert("origin", ORIGIN.parse().unwrap());
        headers.insert("host", ADDRESS.parse().unwrap());
        headers.insert("x-taizhou-bridge", "1".parse().unwrap());
        assert!(authorized(&headers));
        headers.insert(
            "origin",
            if crate::environment::IS_TEST {
                env!("BRIDGE_PROD_ORIGIN")
            } else {
                env!("BRIDGE_DEV_ORIGIN")
            }
            .parse()
            .unwrap(),
        );
        assert!(!authorized(&headers));
        headers.insert("origin", ORIGIN.parse().unwrap());
        headers.insert(
            "host",
            if crate::environment::IS_TEST {
                env!("BRIDGE_PROD_ADDRESS")
            } else {
                env!("BRIDGE_DEV_ADDRESS")
            }
            .parse()
            .unwrap(),
        );
        assert!(!authorized(&headers));
        headers.insert("host", ADDRESS.parse().unwrap());
        headers.insert("origin", "https://evil.test".parse().unwrap());
        assert!(!authorized(&headers));
        headers.insert("origin", ORIGIN.parse().unwrap());
        headers.insert("host", "evil.test:14520".parse().unwrap());
        assert!(!authorized(&headers));
    }
    #[test]
    fn stale_clients_are_removed() {
        let mut inner = Inner::default();
        inner.clients.insert(
            "old".into(),
            Client {
                version: crate::readiness::MIN_VERSION.into(),
                tabs: vec![],
                last_seen: Instant::now() - TTL, activity: WorkerActivity::default(),
            },
        );
        prune(&mut inner);
        assert!(inner.clients.is_empty());
    }
    #[test]
    fn managed_site_open_validates_url_and_does_not_require_existing_tabs() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            bridge.0.lock().unwrap().clients.insert(session.clone(), Client {
                version: crate::readiness::MIN_VERSION.into(),
                tabs: vec![], last_seen: Instant::now(), activity: WorkerActivity::default(),
            });
            for (tab, job) in [
                (-1, json!({"type":"open-business-site","url":"https://example.test"})),
                (1, json!({"type":"open-business-site","url":"https://fh.dji.com/"})),
                (-1, json!({"type":"open-business-site","url":"https://fh.dji.com/","submit":true})),
            ] {
                assert!(bridge.request(session.clone(), tab, job).await.is_err());
            }
            let worker = bridge.clone();
            let task = tauri::async_runtime::spawn(async move {
                worker.request(session, -1, json!({"type":"open-business-site","url":"https://fh.dji.com/"})).await
            });
            for _ in 0..100 {
                if bridge.busy() { break; }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let pending = bridge.0.lock().unwrap().pending.drain().next().unwrap().1;
            assert_eq!(pending.tab_id, -1);
            pending.dispatched.unwrap().send(Ok(())).unwrap();
            pending.result.send(Ok(json!({"opened":true}))).unwrap();
            assert_eq!(task.await.unwrap().unwrap()["opened"], true);
        });
    }
    #[test]
    fn background_read_only_jobs_require_fixed_parameters_and_allow_missing_tabs() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            bridge.0.lock().unwrap().clients.insert(
                session.clone(),
                Client {
                    version: crate::readiness::MIN_VERSION.into(),
                    tabs: vec![],
                    last_seen: Instant::now(), activity: WorkerActivity::default(),
                },
            );
            for kind in [
                "airins-health-open",
                "dji-health-open",
                "jiangsu-health",
                "dji-weather",
                "dji-tasks",
                "dji-routes",
            ] {
                let invalid_tab = if kind == "jiangsu-health" { -2 } else { 1 };
                for (tab_id, job) in [
                    (invalid_tab, json!({"type":kind})),
                    (-1, json!({"type":kind,"url":"https://example.test"})),
                    (-1, json!({"type":kind,"submit":true})),
                ] {
                    assert!(bridge.request(session.clone(), tab_id, job).await.is_err());
                }
                let pending_bridge = bridge.clone();
                let pending_session = session.clone();
                let task = tauri::async_runtime::spawn(async move {
                    pending_bridge
                        .request(pending_session, -1, json!({"type":kind}))
                        .await
                });
                for _ in 0..100 {
                    if bridge.busy() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let pending = bridge.0.lock().unwrap().pending.drain().next().unwrap().1;
                assert_eq!(pending.tab_id, -1);
                assert_eq!(pending.job["type"], kind);
                pending.dispatched.unwrap().send(Ok(())).unwrap();
                pending.result.send(Ok(json!({"state":"ready"}))).unwrap();
                assert_eq!(task.await.unwrap().unwrap()["state"], "ready");
            }
        });
    }
    #[test]
    fn dji_task_sync_accepts_history_options_and_rejects_invalid_parameters() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let session = Uuid::new_v4().to_string();
            bridge.0.lock().unwrap().clients.insert(session.clone(), Client {
                version: crate::readiness::MIN_VERSION.into(),
                tabs: vec![],
                last_seen: Instant::now(), activity: WorkerActivity::default(),
            });
            for job in [
                json!({"type":"dji-tasks", "cursor":null, "includeHistory":true}),
                json!({"type":"dji-tasks", "cursor":null, "includeHistory":false}),
                json!({"type":"dji-tasks", "cursor":{"after":"committed-page"}, "includeHistory":true}),
            ] {
                let request = bridge.request(session.clone(), -1, job.clone());
                // Poll once to register the request, without waiting for a browser.
                let mut request = Box::pin(request);
                assert!(
                    tokio::time::timeout(Duration::from_millis(10), &mut request)
                        .await
                        .is_err(),
                    "valid sync parameters must be queued instead of rejected: {job}"
                );
                let pending = bridge.0.lock().unwrap().pending.drain().next().unwrap().1;
                assert_eq!(pending.tab_id, -1);
                assert_eq!(pending.job["cursor"], job["cursor"]);
                assert_eq!(pending.job["includeHistory"], job["includeHistory"]);
                pending.dispatched.unwrap().send(Ok(())).unwrap();
                pending.result.send(Ok(json!({"tasks":[]}))).unwrap();
                assert_eq!(request.await.unwrap(), json!({"tasks":[]}));
            }
            for job in [
                json!({"type":"dji-tasks", "includeHistory":"false"}),
                json!({"type":"dji-tasks", "includeHistory":null}),
                json!({"type":"dji-tasks", "includeHistory":true, "submit":true}),
                json!({"type":"dji-tasks", "includeHistory":true, "url":"https://example.test"}),
                json!({"type":"dji-routes", "cursor":null}),
            ] {
                let expected = if job["type"] == "dji-routes" { "司空航线同步参数无效。" } else { "司空任务同步参数无效。" };
                assert_eq!(
                    bridge.request(session.clone(), -1, job).await.unwrap_err(),
                    expected
                );
                assert!(!bridge.busy());
            }
        });
    }
    #[test]
    fn old_plugin_is_visible_but_cannot_receive_work_and_recovers_after_reload() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let mut headers = HeaderMap::new();
            headers.insert("origin", ORIGIN.parse().unwrap());
            headers.insert("host", ADDRESS.parse().unwrap());
            headers.insert("x-taizhou-bridge", "1".parse().unwrap());
            let session = Uuid::new_v4().to_string();
            let input = |version: &str| Heartbeat {
                busy: false,
                single_job: false,
                parallel_reports: false, parallel_reads: false, workspace_owner: None, activity: WorkerActivity::default(),
                session: session.clone(),
                version: version.into(),
                tabs: vec![BrowserTab {
                    purpose: None,
                    id: 1,
                    title: "fixture".into(),
                    url: "https://fh.dji.com/".into(),
                    status: "complete".into(),
                }],
            };
            let response = heartbeat(State(bridge.clone()), headers.clone(), Json(input("0.1.0")))
                .await
                .unwrap();
            assert_eq!(response.0["updateRequired"], true);
            assert_eq!(response.0["jobs"], json!([]));
            assert!(bridge.status().connected);
            for kind in [
                "capture",
                "site-health",
                "jiangsu-hourly",
                "dji-prepare",
                "flight-missions",
            ] {
                let error = bridge
                    .request(session.clone(), 1, json!({"type":kind}))
                    .await
                    .unwrap_err();
                assert!(error.contains("必须更新"), "{kind}: {error}");
            }
            assert!(!bridge.busy());
            let _ = heartbeat(
                State(bridge.clone()),
                headers.clone(),
                Json(input(crate::readiness::MIN_VERSION)),
            )
            .await
            .unwrap();
            let pending_bridge = bridge.clone();
            let pending_session = session.clone();
            let pending = tauri::async_runtime::spawn(async move {
                pending_bridge.capture(pending_session, 1).await
            });
            for _ in 0..100 {
                if bridge.busy() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert!(bridge.busy());
            // A stale worker appearing while a task is queued must not receive it.
            let response = heartbeat(State(bridge.clone()), headers, Json(input("0.1.0")))
                .await
                .unwrap();
            assert_eq!(response.0["jobs"], json!([]));
            assert!(pending.await.unwrap().is_err());
            assert!(!bridge.busy());
        });
    }
    #[test]
    fn site_checks_share_one_heartbeat_and_keep_individual_results() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            let mut headers = HeaderMap::new();
            headers.insert("origin", ORIGIN.parse().unwrap());
            headers.insert("host", ADDRESS.parse().unwrap());
            headers.insert("x-taizhou-bridge", "1".parse().unwrap());
            let session = Uuid::new_v4().to_string();
            let input = || Heartbeat {
                busy: false,
                single_job: false,
                parallel_reports: false, parallel_reads: false, workspace_owner: None, activity: WorkerActivity::default(),
                session: session.clone(),
                version: crate::readiness::MIN_VERSION.into(),
                tabs: ["http://61.155.4.60:18080/", "https://fh.dji.com/", "https://aai.airins.cn/sniff"]
                    .iter().enumerate().map(|(id, url)| BrowserTab {
                        purpose: None,
                        id: id as i64, title: "fixture".into(), url: (*url).into(), status: "complete".into(),
                    }).collect(),
            };
            let _ = heartbeat(State(bridge.clone()), headers.clone(), Json(input())).await.unwrap();
            let batch_bridge = bridge.clone();
            let batch_session = session.clone();
            let batch = tauri::async_runtime::spawn(async move {
                tokio::join!(
                    batch_bridge.request(batch_session.clone(), 0, json!({"type":"jiangsu-health"})),
                    batch_bridge.request(batch_session.clone(), 1, json!({"type":"site-health"})),
                    batch_bridge.request(batch_session, 2, json!({"type":"site-health"})),
                )
            });
            for _ in 0..100 {
                if bridge.0.lock().unwrap().pending.len() == 3 { break; }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let mut keepalive = input();
            keepalive.busy = true;
            bridge.0.lock().unwrap().clients.get_mut(&session).unwrap().last_seen = Instant::now() - TTL + Duration::from_secs(1);
            let renewed = heartbeat(State(bridge.clone()), headers.clone(), Json(keepalive)).await.unwrap();
            assert_eq!(renewed.0["jobs"], json!([]));
            assert!(bridge.0.lock().unwrap().pending.values().all(|pending| !pending.sent));
            assert!(bridge.0.lock().unwrap().clients[&session].last_seen.elapsed() < Duration::from_secs(1));
            let delivered = heartbeat(State(bridge.clone()), headers.clone(), Json(input())).await.unwrap();
            let jobs = delivered.0["jobs"].as_array().unwrap();
            assert_eq!(jobs.len(), 3, "all sites must be delivered without another heartbeat");
            for job in jobs {
                let failed = job["tabId"] == 1;
                let _ = complete(State(bridge.clone()), headers.clone(), Json(Completion {
                    photo_steps: Value::Null,
                    session: session.clone(), id: job["id"].as_str().unwrap().into(),
                    data: (!failed).then(|| json!({"state":"ready"})),
                    error: failed.then(|| "fixture timeout".into()),
                })).await.unwrap();
            }
            let (map, dji, sniff) = batch.await.unwrap();
            assert_eq!(map.unwrap()["state"], "ready");
            assert_eq!(dji.unwrap_err(), "fixture timeout");
            assert_eq!(sniff.unwrap()["state"], "ready");
            assert!(!bridge.busy());
            let repeated = heartbeat(State(bridge.clone()), headers, Json(input())).await.unwrap();
            assert!(repeated.0["jobs"].as_array().unwrap().is_empty());
        });
    }
    #[test]
    fn capture_requires_live_client_and_matching_completion() {
        tauri::async_runtime::block_on(async {
            let bridge = Bridge::default();
            assert!(bridge.capture(Uuid::new_v4().to_string(), 1).await.is_err());
            let mut headers = HeaderMap::new();
            headers.insert("origin", ORIGIN.parse().unwrap());
            headers.insert("host", ADDRESS.parse().unwrap());
            headers.insert("x-taizhou-bridge", "1".parse().unwrap());
            let session = Uuid::new_v4().to_string();
            let _ = heartbeat(
                State(bridge.clone()),
                headers.clone(),
                Json(Heartbeat {
                    busy: false,
                    single_job: false,
                    parallel_reports: false, parallel_reads: false, workspace_owner: None, activity: WorkerActivity::default(),
                    session: session.clone(),
                    version: crate::readiness::MIN_VERSION.into(),
                    tabs: vec![BrowserTab {
                        purpose: None,
                        id: 1,
                        title: "page".into(),
                        url: "https://fh.dji.com/".into(),
                        status: "complete".into(),
                    }],
                }),
            )
            .await
            .unwrap();
            let captured_bridge = bridge.clone();
            let captured_session = session.clone();
            let task = tauri::async_runtime::spawn(async move {
                captured_bridge.capture(captured_session, 1).await
            });
            for _ in 0..100 {
                if !bridge.0.lock().unwrap().pending.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let id = bridge
                .0
                .lock()
                .unwrap()
                .pending
                .keys()
                .next()
                .unwrap()
                .clone();
            // Results cannot be injected before a job has been delivered.
            assert_eq!(
                complete(
                    State(bridge.clone()),
                    headers.clone(),
                    Json(Completion {
                        photo_steps: Value::Null,
                        session: session.clone(),
                        id: id.clone(),
                        data: Some(json!({})),
                        error: None
                    })
                )
                .await
                .unwrap_err(),
                StatusCode::NOT_FOUND
            );
            let delivered = heartbeat(
                State(bridge.clone()),
                headers.clone(),
                Json(Heartbeat {
                    busy: false,
                    single_job: false,
                    parallel_reports: false, parallel_reads: false, workspace_owner: None, activity: WorkerActivity::default(),
                    session: session.clone(),
                    version: crate::readiness::MIN_VERSION.into(),
                    tabs: vec![],
                }),
            )
            .await
            .unwrap();
            assert_eq!(delivered.0["jobs"][0]["id"], id);
            let repeated = heartbeat(
                State(bridge.clone()),
                headers.clone(),
                Json(Heartbeat {
                    busy: false,
                    single_job: false,
                    parallel_reports: false, parallel_reads: false, workspace_owner: None, activity: WorkerActivity::default(),
                    session: session.clone(),
                    version: crate::readiness::MIN_VERSION.into(),
                    tabs: vec![],
                }),
            )
            .await
            .unwrap();
            assert!(repeated.0["jobs"].as_array().unwrap().is_empty());
            assert_eq!(
                complete(
                    State(bridge.clone()),
                    headers.clone(),
                    Json(Completion {
                        photo_steps: Value::Null,
                        session: Uuid::new_v4().to_string(),
                        id: id.clone(),
                        data: Some(json!({})),
                        error: None
                    })
                )
                .await
                .unwrap_err(),
                StatusCode::NOT_FOUND
            );
            let _ = complete(
                State(bridge.clone()),
                headers,
                Json(Completion {
                    photo_steps: Value::Null,
                    session,
                    id,
                    data: Some(json!({"text":"real result"})),
                    error: None,
                }),
            )
            .await
            .unwrap();
            assert_eq!(task.await.unwrap().unwrap()["text"], "real result");
            assert!(bridge.0.lock().unwrap().pending.is_empty());
        });
    }
}

#[cfg(test)]
mod environment_message_tests {
    #[test]
    fn browser_job_messages_name_the_actual_action() {
        assert_eq!(
            super::browser_job_message("started", "dji-tasks", None),
            "正在请求浏览器插件执行“同步司空任务”"
        );
        assert_eq!(
            super::browser_job_message("delivered", "dji-weather", None),
            "已将“获取司空机场天气”交给浏览器插件，等待插件回执"
        );
        assert_eq!(
            super::browser_job_message("finished", "flight-dji-image", Some(true)),
            "浏览器插件已返回“下载司空媒体”回执，业务结果请查看后续记录"
        );
        assert_eq!(
            super::browser_job_message("finished", "dji-submit", Some(false)),
            "浏览器插件执行“提交司空巡查任务”失败"
        );
    }

    #[test]
    fn disconnected_old_and_duplicate_test_sessions_have_distinct_actions() {
        assert!(super::test_session_error(0, 0).contains("未连接"));
        assert!(super::test_session_error(1, 0).contains("版本过旧"));
        assert!(super::test_session_error(2, 2).contains("只保留一个开发版插件会话"));
    }
}
