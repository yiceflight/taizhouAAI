use crate::bridge::Bridge;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tauri::Manager;

pub const MIN_VERSION: &str = env!("BRIDGE_MIN_EXTENSION_VERSION");
const FAILURE_RETRY_INTERVAL: Duration = Duration::from_secs(60);
const SITES: [(&str, &str); 3] = [
    ("map", "http://61.155.4.60:18080"),
    ("dji", "https://fh.dji.com"),
    ("sniff", "https://aai.airins.cn"),
];
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteHealth {
    pub id: String,
    pub state: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub checked_at: Option<String>,
    pub session: Option<String>,
    pub tab_id: Option<i64>,
    pub url: Option<String>,
}
struct Cached {
    health: SiteHealth,
    at: Instant,
    recheck: bool,
    request_started: Instant,
}
pub type Readiness = Arc<SiteReadiness>;
#[derive(Default)]
pub struct SiteReadiness {
    sites: Mutex<Vec<Cached>>,
    checking: AtomicBool,
    site_locks: [tokio::sync::Mutex<()>; 3],
    last_open: [Mutex<Option<Instant>>; 3],
    pub started: AtomicBool,
}
impl SiteReadiness {
    pub(crate) fn reset_workspace(&self) {
        self.started.store(false, Ordering::SeqCst);
        for last in &self.last_open { *last.lock().unwrap() = None; }
    }

    pub(crate) fn business_receipt(
        &self,
        index: usize,
        session: &str,
        started: Instant,
        result: &Result<serde_json::Value, String>,
    ) {
        let (id, origin) = SITES[index];
        let mut sites = self.sites.lock().unwrap();
        let Some(entry) = sites.iter_mut().find(|entry| {
            entry.health.id == id && entry.health.session.as_deref() == Some(session)
        }) else { return };
        if started < entry.request_started {
            return;
        }
        let verified_url = result.as_ref().ok().filter(|data| data["historyError"].is_null())
            .and_then(|data| data["url"].as_str()).filter(|url| same_origin(url, origin));
        // Report tabs can be temporary. Only restore a failed routing target
        // directly when the successful read verified its exact business URL.
        let usable = verified_url.is_some() && (entry.health.state == "ready"
            || (entry.health.tab_id.is_some() && entry.health.url.as_deref() == verified_url));
        entry.request_started = started;
        entry.recheck = !usable;
        entry.at = Instant::now();
        if usable {
            entry.health.state = "ready".into();
            entry.health.reason = None;
            entry.health.checked_at = Some(crate::monitoring::now().format("%Y-%m-%d %H:%M:%S").to_string());
            entry.health.message = "业务数据读取成功".into();
        }
    }

    fn reserve_site_open(&self, id: &str, missing: bool) -> bool {
        SITES
            .iter()
            .position(|(site, _)| *site == id)
            .is_some_and(|index| {
                if !missing { return false; }
                let mut last = self.last_open[index].lock().unwrap();
                if last.is_some_and(|at| at.elapsed() < Duration::from_secs(300)) { return false; }
                *last = Some(Instant::now());
                true
            })
    }
    fn retry_missing_sites(&self, snapshot: &crate::bridge::BridgeStatus) {
        for (index, (_, origin)) in SITES.iter().enumerate() {
            if !snapshot
                .tabs
                .iter()
                .any(|t| same_origin(&t.tab.url, origin))
            {
                *self.last_open[index].lock().unwrap() = None;
            }
        }
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub plugin_ready: bool,
    pub plugin_message: String,
    pub plugin_update_required: bool,
    pub minimum_extension_version: &'static str,
    pub checking: bool,
    pub checks: Vec<serde_json::Value>,
    pub sites: Vec<SiteHealth>,
    pub ready: bool,
    pub monitoring_ready: bool,
    pub flight_ready: bool,
    pub report_ready: bool,
    pub started: bool,
}
pub(crate) fn business_site(job: &serde_json::Value) -> Option<usize> {
    match job["type"].as_str()? {
        "jiangsu-hourly" => Some(0),
        "dji-tasks" | "dji-routes" | "dji-weather" | "flight-dji-image" | "dji-status" => Some(1),
        "flight-dji-list" if job["closeOnly"] != true => Some(1),
        "flight-missions" | "flight-airins" => Some(2),
        _ => None,
    }
}
pub fn compatible(version: &str) -> bool {
    fn parse(value: &str) -> Option<[u16; 4]> {
        let parts: Vec<_> = value.split('.').collect();
        if !(1..=4).contains(&parts.len()) {
            return None;
        }
        let mut result = [0; 4];
        for (i, part) in parts.iter().enumerate() {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            result[i] = part.parse().ok()?;
        }
        Some(result)
    }
    matches!((parse(version), parse(MIN_VERSION)), (Some(actual), Some(required)) if actual >= required)
}
fn plugin(bridge: &crate::bridge::BridgeStatus) -> (bool, String) {
    if let Some(error) = &bridge.error {
        return (false, error.clone());
    }
    if !bridge.connected {
        return (
            false,
            "未收到插件连接，请保持 Chrome 运行，并查看本机连接诊断；此状态不代表插件未安装。"
                .into(),
        );
    }
    if bridge.versions.iter().any(|v| !compatible(v)) {
        return (false, format!("浏览器插件必须更新：当前 v{}，需要 v{MIN_VERSION} 或以上。请在 Chrome 扩展管理页重新加载插件，完成前无法采集或监测。", bridge.versions.join("、v")));
    }
    if bridge.clients != 1 {
        return (
            false,
            "检测到多个 Chrome 插件会话，请只保留一个工作浏览器配置。".into(),
        );
    }
    (true, "插件已连接，版本兼容".into())
}
fn empty(id: &str, state: &str, message: &str) -> SiteHealth {
    SiteHealth {
        id: id.into(),
        state: state.into(),
        message: message.into(),
        reason: None,
        checked_at: None,
        session: None,
        tab_id: None,
        url: None,
    }
}
fn same_origin(url: &str, origin: &str) -> bool {
    tauri::Url::parse(url).is_ok_and(|u| u.origin().ascii_serialization() == origin)
}
fn dji_project_route(url: &str) -> Option<&str> {
    let project = crate::flight::PLAN_URL.strip_suffix("#/plan")?;
    let (path, fragment) = url.split_once('#').unwrap_or((url, ""));
    (path.trim_end_matches('/') == project).then(|| fragment.split('?').next().unwrap_or(""))
}

fn dji_workspace_route(url: &str) -> bool {
    matches!(dji_project_route(url), Some("/plan" | "/plan/create-plan" | "/media" | "/team"))
}
fn valid_jiangsu_health(raw: &serde_json::Value) -> bool {
    raw["tabId"].as_i64().is_some_and(|id| id >= 0)
        && raw["url"].as_str().is_some_and(|url| {
            same_origin(url, SITES[0].1)
                && (raw["state"] != "ready" || crate::monitoring::source_page(url))
        })
}

pub fn view(app: &tauri::AppHandle) -> View {
    let state = app.state::<Readiness>();
    let bridge = app.state::<Bridge>().status();
    let mut result = evaluate(
        &bridge,
        &state.sites.lock().unwrap(),
        state.started.load(Ordering::SeqCst),
        state.checking.load(Ordering::SeqCst),
    );
    result.checks = app.state::<Bridge>().health_checks();
    result
}
fn evaluate(
    bridge: &crate::bridge::BridgeStatus,
    cache: &[Cached],
    started: bool,
    checking: bool,
) -> View {
    let (plugin_ready, plugin_message) = plugin(bridge);
    let sites: Vec<_> = SITES
        .iter()
        .map(|(id, origin)| {
            let cached = cache.iter().find(|c| c.health.id == *id);
            if !plugin_ready {
                if !bridge.connected {
                    if let Some(entry) = cached {
                        return entry.health.clone();
                    }
                }
                return empty(id, "blocked", "等待插件连接后检测");
            }
            if let Some(entry) = cached.filter(|entry| binding_matches(entry, bridge, origin)) {
                return entry.health.clone();
            }
            if bridge.tabs.iter().any(|t| same_origin(&t.tab.url, origin)) {
                empty(id, "unchecked", "等待验证登录与业务访问")
            } else {
                empty(id, "not_open", "请打开网站以验证业务访问")
            }
        })
        .collect();
    View {
        ready: plugin_ready && sites.iter().all(|s| s.state == "ready"),
        monitoring_ready: plugin_ready && sites.iter().any(|s| s.id == "map" && s.state == "ready"),
        flight_ready: plugin_ready && sites.iter().any(|s| s.id == "dji" && s.state == "ready"),
        report_ready: plugin_ready
            && ["dji", "sniff"]
                .iter()
                .all(|id| sites.iter().any(|s| s.id == *id && s.state == "ready")),
        plugin_ready,
        plugin_update_required: bridge.connected && bridge.versions.iter().any(|v| !compatible(v)),
        minimum_extension_version: MIN_VERSION,
        plugin_message,
        checking,
        checks: vec![],
        started,
        sites,
    }
}
pub async fn verify_flight(app: &tauri::AppHandle) -> Result<(), String> {
    check_if_due(app, 1, false).await;
    require_flight(app)
}
pub fn require_ready(app: &tauri::AppHandle) -> Result<(), String> {
    let state = view(app);
    if !state.plugin_ready {
        return Err(state.plugin_message);
    }
    if !state.ready {
        return Err("请先完成三个网站的登录和可用性验证，再继续操作。".into());
    }
    Ok(())
}
pub fn require_started(app: &tauri::AppHandle) -> Result<(), String> {
    require_ready(app)?;
    if !app.state::<Readiness>().started.load(Ordering::SeqCst) {
        return Err("请先完成首批数据读取并开始监测。".into());
    }
    Ok(())
}
fn check_capability(
    state: &View,
    available: bool,
    started: bool,
    message: &str,
) -> Result<(), String> {
    if !state.plugin_ready {
        return Err(state.plugin_message.clone());
    }
    if !available {
        return Err(message.into());
    }
    if started && !state.started {
        return Err("请先完成首批数据读取并开始监测。".into());
    }
    Ok(())
}
pub fn require_monitoring(app: &tauri::AppHandle, started: bool) -> Result<(), String> {
    let state = view(app);
    check_capability(
        &state,
        state.monitoring_ready,
        started,
        "请先完成江苏大气站的登录和可用性验证。",
    )
}
pub fn require_flight(app: &tauri::AppHandle) -> Result<(), String> {
    let state = view(app);
    check_capability(
        &state,
        state.flight_ready,
        true,
        "请先完成司空的登录和可用性验证。",
    )
}
pub fn require_report(app: &tauri::AppHandle) -> Result<(), String> {
    let state = view(app);
    check_capability(
        &state,
        state.report_ready,
        false,
        "请先完成司空和可飞的登录和可用性验证。",
    )
}
// Photo-only reports depend on FlightHub and the bridge, not monitoring or Airins.
pub fn require_report_media(app: &tauri::AppHandle) -> Result<(), String> {
    check_report_media(view(app))
}
fn check_report_media(state: View) -> Result<(), String> {
    if !state.plugin_ready {
        return Err(state.plugin_message);
    }
    if !state
        .sites
        .iter()
        .any(|site| site.id == "dji" && site.state == "ready")
    {
        return Err("请先登录司空媒体库并完成可用性验证。".into());
    }
    Ok(())
}
pub async fn refresh(app: &tauri::AppHandle) -> Result<(), String> {
    refresh_sites(app, false).await
}
async fn refresh_sites(app: &tauri::AppHandle, force: bool) -> Result<(), String> {
    let state = app.state::<Readiness>();
    if state.checking.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    struct Guard<'a>(&'a AtomicBool);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _guard = Guard(&state.checking);
    let bridge = app.state::<Bridge>();
    let snapshot = bridge.status();
    if !plugin(&snapshot).0 {
        return Ok(());
    }
    // Each site has its own lock. A slow FlightHub page can wait while the
    // monitoring and Airins sessions complete their checks.
    tokio::join!(check_if_due(app, 0, force), check_if_due(app, 1, force), check_if_due(app, 2, force));
    Ok(())
}
fn binding_matches(entry: &Cached, bridge: &crate::bridge::BridgeStatus, origin: &str) -> bool {
    if entry.health.session != bridge.session {
        return false;
    }
    match entry.health.tab_id {
        Some(id) => bridge.tabs.iter().any(|tab| {
            tab.tab.id == id && Some(&tab.session) == entry.health.session.as_ref()
                && entry.health.url.as_deref().is_some_and(|verified| {
                    verified == tab.tab.url || (entry.health.id == "dji" && entry.health.state == "ready"
                        && dji_workspace_route(verified) && dji_workspace_route(&tab.tab.url))
                })
        }),
        None => !bridge.tabs.iter().any(|tab| same_origin(&tab.tab.url, origin)),
    }
}

fn due(cache: &[Cached], index: usize, bridge: &crate::bridge::BridgeStatus) -> bool {
    let (id, origin) = SITES[index];
    let Some(entry) = cache.iter().find(|entry| entry.health.id == id) else { return true };
    entry.recheck || !binding_matches(entry, bridge, origin)
        || entry.health.state == "unchecked"
        || (entry.health.state != "ready" && entry.at.elapsed() >= FAILURE_RETRY_INTERVAL)
}

async fn check_if_due(app: &tauri::AppHandle, index: usize, force: bool) {
    let state = app.state::<Readiness>();
    let _guard = state.site_locks[index].lock().await;
    let bridge = app.state::<Bridge>();
    let snapshot = bridge.status();
    if !plugin(&snapshot).0 {
        return;
    }
    let Some(session) = snapshot.session.as_deref() else { return };
    if force || due(&state.sites.lock().unwrap(), index, &snapshot) {
        check_site(app, &snapshot, SITES[index], session).await;
    }
}
async fn check_site(
    app: &tauri::AppHandle,
    snapshot: &crate::bridge::BridgeStatus,
    (id, origin): (&str, &str),
    session: &str,
) {
    let state = app.state::<Readiness>();
    let bridge = app.state::<Bridge>();
    // Prefer the required business page over an unrelated/login tab.
    let mut tabs: Vec<_> = snapshot
        .tabs
        .iter()
        .filter(|t| same_origin(&t.tab.url, origin) && (t.tab.status == "complete" || t.tab.status == "unloaded"))
        .collect();
    tabs.sort_by_key(|t| {
        (
            !t.tab.url.contains(match id {
                "map" => "time-series",
                "dji" => "c7ea6bbc-110d-4dc9-ac75-4653ebbbca49",
                _ => "/sniff",
            }),
            t.tab.id,
        )
    });
    let has_tab = snapshot
        .tabs
        .iter()
        .any(|t| same_origin(&t.tab.url, origin));
    let open_missing = state.reserve_site_open(id, !has_tab);
    let target = if id == "dji" && (open_missing || has_tab) {
        Some((session.to_owned(), -1, None))
    } else if let Some(tab) = tabs.first() {
        Some((tab.session.clone(), tab.tab.id, Some(tab.tab.url.clone())))
    } else if open_missing {
        bridge
            .single_session()
            .ok()
            .map(|session| (session, -1, None))
    } else {
        None
    };
    let started_at = Instant::now();
    let mut health = if let Some((session, tab_id, expected_url)) = target {
        let result = bridge
            .request(
                session.clone(),
                tab_id,
                json!({"type": match id {
                    "map" => "jiangsu-health",
                    "sniff" if open_missing => "airins-health-open",
                    "dji" => "dji-health-open",
                    _ => "site-health",
                }}),
            )
            .await;
        let mut health = empty(
            id,
            "error",
            if open_missing {
                "无法在后台打开或验证网站，请检查网络后重新验证，或手动打开网站"
            } else {
                "检测失败，请检查网站登录或网络后重新验证"
            },
        );
        health.url = expected_url.clone();
        health.tab_id = (tab_id >= 0).then_some(tab_id);
        if let Err(error) = &result {
            health.message = error.chars().take(300).collect();
        }
        if let Ok(raw) = result {
            let actual_url = raw["url"].as_str();
            let valid_url = if id == "map" {
                valid_jiangsu_health(&raw)
            } else if let Some(expected) = &expected_url {
                actual_url == Some(expected.as_str())
            } else {
                actual_url.is_some_and(|url| same_origin(url, origin))
                    && (id != "dji" || raw["state"] != "ready" || actual_url.and_then(dji_project_route).is_some())
                    && raw["tabId"].as_i64().is_some_and(|id| id >= 0)
            };
            if valid_url {
                if let (Some(status), Some(message)) =
                    (raw["state"].as_str(), raw["message"].as_str())
                {
                    if [
                        "ready",
                        "login_required",
                        "forbidden",
                        "page_required",
                        "error",
                    ]
                    .contains(&status)
                    {
                        health.state = status.into();
                        health.message = message.chars().take(180).collect();
                        health.reason = raw["reason"].as_str().map(str::to_owned);
                    }
                }
                health.url = actual_url.map(str::to_owned);
                health.tab_id = if open_missing || id == "map" || id == "dji" {
                    raw["tabId"].as_i64()
                } else {
                    Some(tab_id)
                };
            }
        }
        health.checked_at = Some(
            crate::monitoring::now()
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
        );
        health.session = Some(session);
        health
    } else if has_tab {
        empty(id, "unchecked", "网站正在加载，完成后自动验证")
    } else {
        // Preserve the actionable failure during the automatic reopen cooldown.
        state
            .sites
            .lock()
            .unwrap()
            .iter()
            .find(|cached| {
                cached.health.id == id
                    && cached.health.session.as_deref() == Some(session)
                    && cached.health.state == "error"
                    && cached.health.tab_id.is_none()
            })
            .map(|cached| cached.health.clone())
            .unwrap_or_else(|| empty(id, "not_open", "请打开网站，等待页面加载完成"))
    };
    health.session.get_or_insert_with(|| session.to_owned());
    if bridge.single_session().as_deref() != Ok(session) {
        return;
    }
    let mut cache = state.sites.lock().unwrap();
    // A newer business receipt may have arrived while this check was in flight.
    if cache.iter().any(|entry| entry.health.id == id && entry.health.session.as_deref() == Some(session)
        && entry.request_started > started_at) {
        return;
    }
    cache.retain(|c| c.health.id != id);
    cache.push(Cached {
        health,
        request_started: started_at,
        recheck: false,
        at: Instant::now(),
    });
}
pub fn start(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            let state = app.state::<Readiness>();
            let snapshot = app.state::<Bridge>().status();
            if plugin(&snapshot).0 {
                let needs_check = {
                    let cache = state.sites.lock().unwrap();
                    (0..SITES.len()).any(|index| due(&cache, index, &snapshot))
                };
                if needs_check {
                    let _ = refresh(&app).await;
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}
#[tauri::command]
pub fn get_readiness(app: tauri::AppHandle) -> View {
    view(&app)
}
#[tauri::command]
pub async fn check_readiness(app: tauri::AppHandle) -> Result<View, String> {
    let state = app.state::<Readiness>();
    if !state.checking.load(Ordering::SeqCst) {
        state.retry_missing_sites(&app.state::<Bridge>().status());
    }
    refresh_sites(&app, true).await?;
    Ok(view(&app))
}
#[tauri::command]
pub async fn start_workspace(app: tauri::AppHandle, automatic: Option<bool>) -> Result<(), String> {
    crate::runtime_log::record(
        &app,
        "info",
        "app",
        "workspace.start_requested",
        "开始启动监测工作台",
        serde_json::json!({}),
    );
    let result = start_workspace_inner(&app, automatic.unwrap_or(false)).await;
    crate::runtime_log::record(
        &app,
        if result.is_ok() { "info" } else { "error" },
        "app",
        "workspace.start_finished",
        if result.is_ok() {
            "监测工作台已启动"
        } else {
            "监测工作台启动失败"
        },
        serde_json::json!({"error":result.as_ref().err()}),
    );
    result
}
async fn start_workspace_inner(app: &tauri::AppHandle, automatic: bool) -> Result<(), String> {
    let _access = crate::data_reset::access(&app)?;
    require_monitoring(app, false)?;
    let check_pause = || -> Result<(), String> {
        let db = crate::monitoring::database(app)?;
        if crate::monitoring::setting(&db, "enabled")?.as_deref() == Some("false") {
            return Err("监测已暂停。".into());
        }
        Ok(())
    };
    if automatic { check_pause()?; }
    // First read cannot trigger an automatic flight preparation.
    crate::monitoring::verify_first_sync(app).await?;
    require_monitoring(app, false)?;
    if automatic {
        check_pause()?;
    } else {
        crate::monitoring::set_monitoring_enabled(app.clone(), true)?;
    }
    app.state::<Readiness>()
        .started
        .store(true, Ordering::SeqCst);
    crate::flight::after_sync(app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dji_verified_workspace_follows_business_routes_only_on_the_original_tab() {
        let (mut bridge, mut cache) = fixture();
        let entry = &mut cache[1];
        entry.health.url = Some(crate::flight::PLAN_URL.into());
        let project = crate::flight::PLAN_URL.split('#').next().unwrap();
        for route in ["/team", "/plan/create-plan", "/media?page=1&pid=folder"] {
            bridge.tabs[1].tab.url = format!("{project}#{route}");
            assert!(binding_matches(entry, &bridge, SITES[1].1));
        }
        entry.health.state = "login_required".into();
        assert!(!binding_matches(entry, &bridge, SITES[1].1));
        entry.health.state = "ready".into();
        for url in [format!("{project}#/login"), format!("{project}-other#/media")] {
            bridge.tabs[1].tab.url = url;
            assert!(!binding_matches(entry, &bridge, SITES[1].1));
        }
        bridge.tabs[1].tab.url = format!("{project}#/team");
        bridge.tabs[1].tab.id += 100;
        assert!(!binding_matches(entry, &bridge, SITES[1].1));
    }
    #[test]
    fn jiangsu_health_accepts_authenticated_routes_and_tracks_the_verified_tab() {
        let mut raw = json!({"url": crate::monitoring::SOURCE_URL, "tabId": 17, "state": "ready"});
        assert!(valid_jiangsu_health(&raw));
        raw["url"] = json!("http://61.155.4.60:18080/#/home/map");
        assert!(valid_jiangsu_health(&raw));
        raw["url"] = json!("http://61.155.4.60:18080/#/login");
        assert!(!valid_jiangsu_health(&raw));
        raw["state"] = json!("login_required");
        raw["url"] = json!("http://61.155.4.60:18080/#/login");
        assert!(valid_jiangsu_health(&raw));
        raw["url"] = json!("http://61.155.4.60.evil.test:18080/#/login");
        assert!(!valid_jiangsu_health(&raw));
        raw["url"] = json!(crate::monitoring::SOURCE_URL);
        raw["tabId"] = json!(-1);
        assert!(!valid_jiangsu_health(&raw));
        let (mut bridge, mut cache) = fixture();
        cache[0].health.url = Some(crate::monitoring::SOURCE_URL.into());
        cache[0].health.tab_id = Some(17);
        assert!(!evaluate(&bridge, &cache, false, false).ready);
        bridge.tabs[0].tab.id = 17;
        bridge.tabs[0].tab.url = crate::monitoring::SOURCE_URL.into();
        assert!(evaluate(&bridge, &cache, false, false).ready);
    }
    #[test]
    fn version_and_origin_are_exact() {
        assert!(compatible(MIN_VERSION));
        assert!(compatible("0.10.0"));
        for v in [
            "0.6.0",
            "0.5.9",
            "invalid",
            "0.6.0-beta",
            "0.6.0.0.1",
            "0.70000.0",
        ] {
            assert!(!compatible(v));
        }
        assert!(same_origin("https://fh.dji.com/path", "https://fh.dji.com"));
        assert!(!same_origin(
            "https://fh.dji.com.evil.test/path",
            "https://fh.dji.com"
        ));
    }
    #[test]
    fn missing_sites_are_opened_once_each_and_loading_tabs_do_not_consume_attempts() {
        let state = Readiness::default();
        for (id, _) in SITES {
            assert!(!state.reserve_site_open(id, false));
            assert!(state.reserve_site_open(id, true));
            assert!(!state.reserve_site_open(id, true));
        }
        assert!(!state.reserve_site_open("unknown", true));
    }
    #[test]
    fn missing_tab_can_reopen_after_cooldown_but_never_replaces_an_existing_page() {
        let state = Readiness::default();
        assert!(state.reserve_site_open("map", true));
        assert!(!state.reserve_site_open("map", true));
        *state.last_open[0].lock().unwrap() = Some(Instant::now() - Duration::from_secs(301));
        assert!(!state.reserve_site_open("map", false));
        assert!(state.reserve_site_open("map", true));
    }
    #[test]
    fn manual_retry_only_resets_attempts_for_missing_sites() {
        let state = Readiness::default();
        for (id, _) in SITES {
            assert!(state.reserve_site_open(id, true));
        }
        let (mut bridge, _) = fixture();
        bridge.tabs.remove(0);
        state.retry_missing_sites(&bridge);
        assert!(state.reserve_site_open("map", true));
        assert!(!state.reserve_site_open("dji", true));
        assert!(!state.reserve_site_open("sniff", true));
    }
    #[test]
    fn background_open_failure_remains_visible_until_a_tab_appears() {
        let (mut bridge, mut cache) = fixture();
        bridge.tabs.remove(2);
        cache[2].health.state = "error".into();
        cache[2].health.message = "后台打开失败".into();
        cache[2].health.tab_id = None;
        cache[2].health.url = None;
        assert_eq!(
            evaluate(&bridge, &cache, false, false).sites[2].state,
            "error"
        );
        bridge.tabs.push(crate::bridge::TabStatus {
            session: "session".into(),
            tab: crate::bridge::BrowserTab {
                purpose: None,
                id: 3,
                title: "Airins".into(),
                url: "https://aai.airins.cn/sniff/HistoryCloud".into(),
                status: "complete".into(),
            },
        });
        assert_eq!(
            evaluate(&bridge, &cache, false, false).sites[2].state,
            "unchecked"
        );
    }
    fn fixture() -> (crate::bridge::BridgeStatus, Vec<Cached>) {
        let tabs: Vec<_> = SITES
            .iter()
            .enumerate()
            .map(|(i, (_, origin))| crate::bridge::TabStatus {
                session: "session".into(),
                tab: crate::bridge::BrowserTab {
                    purpose: None,
                    id: i as i64,
                    title: "page".into(),
                    url: format!("{origin}/business"),
                    status: "complete".into(),
                },
            })
            .collect();
        let cache = SITES
            .iter()
            .zip(tabs.iter())
            .map(|((id, _), tab)| {
                let mut health = empty(id, "ready", "verified");
                health.session = Some(tab.session.clone());
                health.tab_id = Some(tab.tab.id);
                health.url = Some(tab.tab.url.clone());
                Cached {
                    health,
                    request_started: Instant::now(),
                    recheck: false,
                    at: Instant::now(),
                }
            })
            .collect();
        (
            crate::bridge::BridgeStatus {
                session: Some("session".into()),
                connected: true,
                clients: 1,
                versions: vec![MIN_VERSION.into()],
                tabs,
                error: None,
            },
            cache,
        )
    }
    #[test]
    fn photo_only_report_requires_only_verified_flight_hub_and_compatible_plugin() {
        let (mut bridge, mut cache) = fixture();
        bridge
            .tabs
            .retain(|tab| tab.tab.url.starts_with("https://fh.dji.com"));
        cache.retain(|entry| entry.health.id == "dji");
        assert!(!evaluate(&bridge, &cache, false, false).ready);
        assert!(check_report_media(evaluate(&bridge, &cache, false, false)).is_ok());
        cache[0].health.state = "login_required".into();
        assert!(check_report_media(evaluate(&bridge, &cache, false, false)).is_err());
        cache[0].health.state = "ready".into();
        bridge.versions = vec!["0.5.0".into()];
        assert!(check_report_media(evaluate(&bridge, &cache, false, false)).is_err());
    }
    #[test]
    fn site_outages_only_block_dependent_capabilities_and_recover() {
        let (bridge, mut cache) = fixture();
        for missing in ["sniff", "dji", "map"] {
            for cached in &mut cache {
                cached.health.state = if cached.health.id == missing {
                    "login_required"
                } else {
                    "ready"
                }
                .into();
            }
            let state = evaluate(&bridge, &cache, true, false);
            assert!(!state.ready);
            assert_eq!(state.monitoring_ready, missing != "map");
            assert_eq!(state.flight_ready, missing != "dji");
            assert_eq!(state.report_ready, missing == "map");
            assert_eq!(
                check_capability(&state, state.monitoring_ready, true, "map").is_ok(),
                missing != "map"
            );
            assert_eq!(
                check_capability(&state, state.flight_ready, true, "dji").is_ok(),
                missing != "dji"
            );
            assert!(state.started);
        }
        for cached in &mut cache {
            cached.health.state = "ready".into();
        }
        let state = evaluate(&bridge, &cache, false, false);
        assert!(check_capability(&state, state.monitoring_ready, false, "map").is_ok());
        assert!(check_capability(&state, state.flight_ready, true, "dji").is_err());
        let state = evaluate(&bridge, &cache, true, false);
        assert!(state.ready && state.monitoring_ready && state.flight_ready && state.report_ready);
    }
    #[test]
    fn gates_all_sites_and_preserves_started_on_loss_for_recovery() {
        let (mut bridge, mut cache) = fixture();
        assert!(evaluate(&bridge, &cache, true, false).ready);
        cache[1].health.state = "login_required".into();
        let view = evaluate(&bridge, &cache, true, false);
        assert!(!view.ready);
        assert!(view.started);
        cache[1].health.state = "ready".into();
        bridge.tabs[1].tab.url.push_str("#/login");
        assert!(!evaluate(&bridge, &cache, true, false).ready);
        bridge.tabs.remove(1);
        assert_eq!(
            evaluate(&bridge, &cache, true, false).sites[1].state,
            "not_open"
        );
    }
    #[test]
    fn business_results_drive_checks_for_the_matching_session_and_site() {
        let (mut bridge, mut cache) = fixture();
        cache[0].at = Instant::now() - Duration::from_secs(24 * 3600);
        bridge.tabs[0].tab.status = "loading".into();
        assert!(evaluate(&bridge, &cache, true, false).ready);
        assert!(!due(&cache, 0, &bridge));
        let state = Readiness::default();
        *state.sites.lock().unwrap() = cache;
        let site = business_site(&json!({"type":"jiangsu-hourly"})).unwrap();
        let failure = Err("网络错误".to_string());
        state.business_receipt(site, "old-profile", Instant::now(), &failure);
        assert!(!due(&state.sites.lock().unwrap(), 0, &bridge));
        state.business_receipt(site, "session", Instant::now(), &failure);
        assert!(due(&state.sites.lock().unwrap(), 0, &bridge));
        assert!(!due(&state.sites.lock().unwrap(), 1, &bridge));
        state.business_receipt(site, "session", Instant::now(), &Ok(json!({"url":crate::monitoring::SOURCE_URL})));
        assert!(!due(&state.sites.lock().unwrap(), 0, &bridge));
        bridge.tabs[0].tab.id = 40;
        assert!(due(&state.sites.lock().unwrap(), 0, &bridge));
        bridge.session = Some("new-profile".into());
        assert!(due(&state.sites.lock().unwrap(), 1, &bridge));
    }
    #[test]
    fn recent_verified_read_recovers_its_site_and_old_receipts_cannot_reverse_it() {
        let (bridge, mut cache) = fixture();
        let url = cache[1].health.url.clone().unwrap();
        cache[1].health.state = "login_required".into();
        let state = Readiness::default();
        *state.sites.lock().unwrap() = cache;
        let old = Instant::now();
        let newer = old + Duration::from_millis(1);
        state.business_receipt(1, "session", newer, &Ok(json!({"url":url})));
        state.business_receipt(1, "session", old, &Err("超时".into()));
        let sites = state.sites.lock().unwrap();
        assert_eq!(evaluate(&bridge, &sites, true, false).sites[1].state, "ready");
        assert!(!due(&sites, 1, &bridge));
        assert_eq!(business_site(&json!({"type":"flight-dji-list","closeOnly":true})), None);
        assert_eq!(business_site(&json!({"type":"site-health"})), None);
    }
    #[test]
    fn plugin_loss_conflict_or_old_version_cannot_reuse_cached_success() {
        let (mut bridge, cache) = fixture();
        bridge.connected = false;
        assert_eq!(evaluate(&bridge, &cache, true, false).sites[0].state, "ready");
        assert!(!evaluate(&bridge, &cache, true, false).ready);
        bridge.connected = true;
        bridge.clients = 2;
        assert!(!evaluate(&bridge, &cache, true, false).ready);
        bridge.clients = 1;
        bridge.versions = vec!["0.5.0".into()];
        let view = evaluate(&bridge, &cache, true, false);
        assert!(!view.ready);
        assert!(view.plugin_update_required);
        assert_eq!(view.minimum_extension_version, MIN_VERSION);
        bridge.versions = vec![MIN_VERSION.into()];
        let view = evaluate(&bridge, &cache, true, false);
        assert!(view.ready);
        assert!(!view.plugin_update_required);
        bridge.error = Some("port in use".into());
        assert!(!evaluate(&bridge, &cache, true, false).ready);
    }
}
