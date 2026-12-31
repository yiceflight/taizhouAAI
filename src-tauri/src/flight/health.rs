//! Persistent, read-only supervision. No health timeout may release a task.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

const KEY: &str = "operation_health_v1";
const MINUTE: i64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Issue {
    Browser,
    Monitoring,
    Startup,
    Sync,
    Data,
    FlightHub,
    Airins,
    Route,
    Preparation,
    Review,
    Paused,
    Partial,
    InFlight,
    Failed,
    Submission,
    Scheduler,
}
impl Issue {
    fn message(self) -> &'static str {
        match self {
            Self::Browser => "浏览器插件未就绪，请检查 Chrome、插件版本和连接",
            Self::Monitoring => "江苏大气站未就绪，请检查登录和网络",
            Self::Startup => "首次监测同步未完成，请检查江苏大气站数据读取权限",
            Self::Sync => "监测同步未成功，请检查网络和大气站数据接口",
            Self::Data => "最近两小时没有有效的已启用指标，请检查大气站数据",
            Self::FlightHub => "司空未就绪，请检查登录和项目权限",
            Self::Airins => "可飞未就绪，完整报告受限，请检查登录",
            Self::Route => "默认航线或风向航线无效，请同步并检查航线配置",
            Self::Preparation => "巡查准备长时间未完成，请检查司空工作页",
            Self::Review => "原草稿或演练仍占用工作页，请在司空核查原计划",
            Self::Paused => "司空任务暂停或挂起，请核查设备和任务状态",
            Self::Partial => "巡查异常，尚未确认任务已结束，请核查司空记录",
            Self::InFlight => "司空长时间未确认飞行结束，请核查设备和任务状态",
            Self::Failed => "巡查准备失败且未安排重试，请核查航线和司空页面",
            Self::Scheduler => "巡查调度长时间未响应，请检查运行日志和司空状态",
            Self::Submission => "起飞提交长时间没有回执，请核查司空原任务",
        }
    }
    fn delay(self) -> i64 {
        (match self {
            Self::InFlight => 60,
            Self::Scheduler => 3,
            Self::Sync => 15,
            _ => 10,
        }) * MINUTE
    }
}

fn blocked(event: &Event) -> Option<Issue> {
    if event.resolved_at.is_some() {
        return None;
    }
    match event.status.as_str() {
        "preparing" => Some(Issue::Preparation),
        "review_pending" | "ready" => Some(Issue::Review),
        "paused" => Some(Issue::Paused),
        "flight_error" => Some(Issue::Partial),
        "flying" => Some(Issue::InFlight),
        "failed" if event.retry_at.is_none() => Some(Issue::Failed),
        "submitting" => Some(Issue::Submission),
        // Submitted and uncertain tasks have their own event-specific notifier.
        _ => None,
    }
}

fn inspect(
    db: &Connection,
    state: &crate::readiness::View,
    scheduler_at: i64,
) -> Result<BTreeMap<Issue, String>, String> {
    let mut issues = BTreeMap::new();
    if let Some(event) = current(db)? {
        if let Some(issue) = blocked(&event) {
            issues.insert(issue, event.id);
        }
    }
    if setting(db, "enabled")?.as_deref() == Some("false") {
        return Ok(issues);
    }
    let mut add = |issue| {
        issues.insert(issue, String::new());
    };
    if chrono::Utc::now()
        .timestamp_millis()
        .saturating_sub(scheduler_at)
        >= 2 * MINUTE
    {
        add(Issue::Scheduler);
    }
    if !state.plugin_ready {
        add(Issue::Browser);
    } else {
        if !state.monitoring_ready {
            add(Issue::Monitoring);
        }
        if !state.flight_ready {
            add(Issue::FlightHub);
        }
        if !state
            .sites
            .iter()
            .any(|s| s.id == "sniff" && s.state == "ready")
        {
            add(Issue::Airins);
        }
    }
    if !state.started {
        if state.monitoring_ready {
            add(Issue::Startup);
        }
    } else {
        let at = now();
        let settings = crate::settings::read(db)?;
        if state.monitoring_ready {
            let last = setting(db, "last_auto_sync")?
                .and_then(|s| chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S").ok());
            if !last.is_some_and(|time| {
                (Duration::zero()..Duration::minutes(15)).contains(&(at - time))
            }) {
                add(Issue::Sync);
            }
            if latest_trigger(db, &settings, at)?.is_none_or(|row| {
                parse(&row.time)
                    .ok()
                    .is_none_or(|time| at - time >= Duration::hours(2))
            }) {
                add(Issue::Data);
            }
        }
        let routes = read_routes(db)?;
        if selected_route(db)?.is_none()
            || settings
                .wind_route_rules
                .iter()
                .any(|rule| !matches!(best_route_match(&routes, &rule.route), Ok(Some(_))))
        {
            add(Issue::Route);
        }
    }
    Ok(issues)
}

#[derive(Default, Serialize, Deserialize)]
struct Health {
    seen: BTreeMap<Issue, (String, i64)>,
    active: BTreeSet<Issue>,
    notified: BTreeSet<Issue>,
    next_send: i64,
    failures: u32,
}
impl Health {
    fn update(&mut self, issues: BTreeMap<Issue, String>, at: i64) {
        self.seen
            .retain(|issue, (id, since)| issues.get(issue) == Some(id) && *since <= at);
        for (issue, id) in issues {
            self.seen.entry(issue).or_insert((id, at));
        }
        self.active = self
            .seen
            .iter()
            .filter_map(|(issue, (_, since))| {
                (at.saturating_sub(*since) >= issue.delay()).then_some(*issue)
            })
            .collect();
        if self.active == self.notified {
            self.failures = 0;
            self.next_send = 0;
        }
    }
    fn due(&self, at: i64) -> bool {
        self.active != self.notified
            && at >= self.next_send
            && (!self.active.is_empty() || self.seen.is_empty())
    }
    fn reserve(&mut self, at: i64) {
        self.next_send = at
            + MINUTE
                * match self.failures {
                    0 => 15,
                    1 => 60,
                    _ => 360,
                };
        self.failures = self.failures.saturating_add(1);
    }
    fn sent(&mut self) {
        self.notified = self.active.clone();
        self.failures = 0;
        self.next_send = 0;
    }
    fn messages(&self) -> Vec<&'static str> {
        self.active.iter().map(|issue| issue.message()).collect()
    }
    fn load(db: &Connection) -> Result<Self, String> {
        setting(db, KEY)?
            .map(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
            .unwrap_or_else(|| Ok(Self::default()))
    }
    fn save(&self, db: &Connection) -> Result<(), String> {
        put(
            db,
            KEY,
            &serde_json::to_string(self).map_err(|e| e.to_string())?,
        )
    }
}

pub(crate) fn messages(db: &Connection) -> Result<Vec<&'static str>, String> {
    Ok(Health::load(db)?.messages())
}

async fn check(app: &tauri::AppHandle) -> Result<(), String> {
    let _access = crate::data_reset::access(app)?;
    let (mut health, mail) = {
        let db = database(app)?;
        let at = chrono::Utc::now().timestamp_millis();
        let mut health = Health::load(&db)?;
        let previous = health.active.clone();
        let previous_seen = health.seen.clone();
        let previous_failures = health.failures;
        let scheduler_at = app.state::<Flight>().scheduler_at.load(Ordering::Relaxed);
        health.update(
            inspect(&db, &crate::readiness::view(app), scheduler_at)?,
            at,
        );
        if previous != health.active {
            crate::runtime_log::record(
                app,
                if health.active.is_empty() {
                    "info"
                } else {
                    "warning"
                },
                "app",
                "app.health_changed",
                "持续异常列表已更新",
                serde_json::json!({"issues":health.messages()}),
            );
        }
        if health.seen != previous_seen
            || health.active != previous
            || health.failures != previous_failures
        {
            health.save(&db)?;
        }
        if !health.due(at) {
            return Ok(());
        }
        let Some(mail) = crate::email::prepare_health_alert(app, &health.messages())? else {
            return Ok(());
        };
        health.reserve(at);
        health.save(&db)?;
        (health, mail)
    };
    if !matches!(
        tokio::time::timeout(std::time::Duration::from_secs(90), mail.send()).await,
        Ok(Ok(()))
    ) {
        return Err("运行状态邮件发送未确认，稍后重试".into());
    }
    health.sent();
    health.save(&database(app)?)?;
    crate::runtime_log::record(
        app,
        "info",
        "app",
        "app.health_mail",
        "运行状态通知已发送",
        serde_json::json!({"issues":health.messages()}),
    );
    Ok(())
}

pub(super) fn start(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            if let Err(error) = check(&app).await {
                crate::runtime_log::record(
                    &app,
                    "warning",
                    "app",
                    "app.health_error",
                    "运行状态检查异常",
                    serde_json::json!({"error":error}),
                );
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alerts_are_delayed_deduplicated_and_recover_once_across_restart() {
        let db = crate::monitoring::connect(std::path::Path::new(":memory:")).unwrap();
        let mut health = Health::default();
        let issue = || BTreeMap::from([(Issue::Review, "event".into())]);
        health.update(issue(), 0);
        health.update(issue(), 9 * MINUTE);
        assert!(!health.due(9 * MINUTE));
        health.update(issue(), 10 * MINUTE);
        assert!(health.due(10 * MINUTE));
        health.reserve(10 * MINUTE);
        health.save(&db).unwrap();
        let mut health = Health::load(&db).unwrap();
        assert!(!health.due(24 * MINUTE));
        assert!(health.due(25 * MINUTE));
        health.sent();
        health.save(&db).unwrap();
        let mut health = Health::load(&db).unwrap();
        health.update(issue(), 51 * MINUTE);
        assert!(!health.due(51 * MINUTE));
        health.update(BTreeMap::new(), 52 * MINUTE);
        assert!(health.due(52 * MINUTE));
        assert!(health.messages().is_empty());
        health.sent();
        assert!(!health.due(60 * MINUTE));
    }

    #[test]
    fn supervision_detects_connection_and_sync_failures_without_changing_a_flight() {
        let db = crate::monitoring::connect(std::path::Path::new(":memory:")).unwrap();
        let mut state = crate::readiness::View {
            plugin_ready: false,
            plugin_message: String::new(),
            plugin_update_required: false,
            minimum_extension_version: crate::readiness::MIN_VERSION,
            checking: false,
            checks: vec![],
            sites: vec![],
            ready: false,
            monitoring_ready: false,
            flight_ready: false,
            report_ready: false,
            started: false,
        };
        let at = chrono::Utc::now().timestamp_millis();
        let issues = inspect(&db, &state, at).unwrap();
        assert_eq!(issues.len(), 1);
        assert!(issues.contains_key(&Issue::Browser));
        state.plugin_ready = true;
        state.monitoring_ready = true;
        assert!(inspect(&db, &state, at)
            .unwrap()
            .contains_key(&Issue::Startup));
        state.started = true;
        let issues = inspect(&db, &state, at - 3 * MINUTE).unwrap();
        for problem in [
            Issue::Sync,
            Issue::Data,
            Issue::Route,
            Issue::Scheduler,
            Issue::FlightHub,
            Issue::Airins,
        ] {
            assert!(issues.contains_key(&problem));
        }
        put(
            &db,
            "last_auto_sync",
            &now().format("%Y-%m-%d %H:%M:%S").to_string(),
        )
        .unwrap();
        assert!(!inspect(&db, &state, at).unwrap().contains_key(&Issue::Sync));
        put(&db, "enabled", "false").unwrap();
        assert!(inspect(&db, &state, at).unwrap().is_empty());
        let mut event = new_event("2026-12-31 18:00:00".into(), Some(2.), false);
        event.status = "paused".into();
        save(&db, &event).unwrap();
        let before = setting(&db, "flight_event").unwrap();
        assert_eq!(
            inspect(&db, &state, at).unwrap().get(&Issue::Paused),
            Some(&event.id)
        );
        assert_eq!(setting(&db, "flight_event").unwrap(), before);
    }

    #[test]
    fn different_tasks_do_not_share_wait_time_and_short_outages_do_not_send_recovery() {
        let mut h = Health::default();
        h.update(BTreeMap::from([(Issue::Review, "one".into())]), 0);
        h.update(BTreeMap::from([(Issue::Review, "two".into())]), 11 * MINUTE);
        assert!(!h.due(11 * MINUTE));
        h.update(BTreeMap::new(), 12 * MINUTE);
        assert!(!h.due(12 * MINUTE));
        let mut event = new_event("2026-12-31 18:00:00".into(), Some(2.), false);
        for status in [
            "uncertain",
            "submitted",
            "completed",
            "restricted",
            "countdown",
        ] {
            event.status = status.into();
            assert_eq!(blocked(&event), None);
        }
        event.status = "paused".into();
        assert_eq!(blocked(&event), Some(Issue::Paused));
        event.resolved_at = Some(1);
        assert_eq!(blocked(&event), None);
    }
}
