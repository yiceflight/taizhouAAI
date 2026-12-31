//! Evidence for a single submission. Polling and SMTP retries never authorize dispatch.
use super::*;
use crate::flight_report::DjiTask;
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Check {
    since: i64,
    claimed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped_before_click: Option<String>,
    attempted_at: Option<i64>,
    clicked_at: Option<i64>,
    dock_online: Option<bool>,
    conflict: bool,
    next_page: u32,
    pub(super) task_id: Option<String>,
    alert: Option<String>,
    alert_attempts: u32,
    next_alert_at: i64,
}
impl Check {
    pub(super) fn stopped(&mut self, receipt: &str) {
        self.stopped_before_click = Some(receipt.into());
    }

    pub(super) fn confirmed_stop(&self) -> bool {
        matches!(self.stopped_before_click.as_deref(), Some("not_dispatched" | "not_clicked"))
            && self.claimed_at.is_some()
            && self.attempted_at.is_none()
            && self.clicked_at.is_none()
            && self.task_id.is_none()
            && !self.conflict
    }

    pub(super) fn claimed(at: i64) -> Self {
        Self {
            since: at,
            claimed_at: Some(at),
            ..Self::default()
        }
    }
}
fn pending(event: &Event) -> bool {
    trackable(event)
        && event.resolved_at.is_none()
        && matches!(event.status.as_str(), "uncertain" | "submitted")
}
pub(super) fn enabled(event: &Event) -> bool {
    pending(event)
        || (event.submission_check.is_some()
            && trackable(event)
            && matches!(event.status.as_str(), "flying" | "paused" | "flight_error"))
}
pub(super) fn lookup_page(event: &Event) -> Option<u32> {
    enabled(event).then(|| {
        event
            .submission_check
            .as_ref()
            .map_or(2, |c| c.next_page.max(2))
    })
}
pub(super) fn initialize(event: &mut Event, at: i64) {
    if pending(event) && event.submission_check.is_none() {
        // Legacy receipts have no reliable submission time. Persist first observation once.
        event.submission_check = Some(Check {
            since: at,
            ..Check::default()
        });
    }
}
pub(super) fn age(event: &Event, at: i64) -> i64 {
    event
        .submission_check
        .as_ref()
        .map_or(0, |c| at.saturating_sub(c.since).max(0))
}
const NORMAL_INTERVAL_MS: i64 = 120_000;
fn interval(event: &Event, at: i64) -> i64 {
    if pending(event) && age(event, at) < 300_000 {
        30_000
    } else {
        NORMAL_INTERVAL_MS
    }
}
#[derive(PartialEq)]
enum PollTarget {
    Background,
    Submission(String),
    Draft(String),
}
#[derive(Default)]
pub(super) struct Cadence {
    last: Option<(PollTarget, i64)>,
}
impl Cadence {
    pub(super) fn next_draft_check(&self, event: &Event, at: i64) -> i64 {
        match &self.last {
            Some((PollTarget::Draft(id), last)) if id == &event.id && *last <= at => {
                last + NORMAL_INTERVAL_MS
            }
            _ => at,
        }
    }
    fn poll(&mut self, event: Option<&Event>, review_draft: bool, at: i64) -> bool {
        // Start a new check immediately when a waiting hour supersedes a draft.
        // A transition to a real submission must also start its own cadence.
        let key = match event {
            Some(e) if pending(e) => PollTarget::Submission(e.id.clone()),
            Some(e) if review_draft => PollTarget::Draft(e.id.clone()),
            _ => PollTarget::Background,
        };
        if let Some((previous, last)) = &self.last {
            let period = event.map_or(NORMAL_INTERVAL_MS, |e| interval(e, *last));
            if *previous == key && (0..period).contains(&at.saturating_sub(*last)) {
                return false;
            }
        }
        self.last = Some((key, at));
        true
    }
    pub(super) fn due(app: &tauri::AppHandle) -> bool {
        let Ok(_access) = crate::data_reset::access(app) else {
            return false;
        };
        let Ok(db) = database(app) else { return false };
        let event = current(&db).ok().flatten();
        let review = event
            .as_ref()
            .is_some_and(|e| draft_recovery::eligible(&db, e, now()).unwrap_or(false));
        app.state::<Flight>().cadence.lock().unwrap().poll(
            event.as_ref(),
            review,
            chrono::Utc::now().timestamp_millis(),
        )
    }
}

pub(super) fn evidence(event: &mut Event, data: &Value, at: i64) {
    let Some(check) = event.submission_check.as_mut() else {
        return;
    };
    let floor = check.claimed_at.unwrap_or(1);
    if let Some(time) = data["attemptedAt"]
        .as_i64()
        .filter(|t| (floor..=at).contains(t))
    {
        check.attempted_at.get_or_insert(time);
        check.since = check.since.min(time);
    }
    if let Some(time) = data["clickedAt"]
        .as_i64()
        .filter(|t| (check.attempted_at.unwrap_or(floor)..=at).contains(t))
    {
        check.clicked_at.get_or_insert(time);
    }
    if let Some(page) = data["nextPage"]
        .as_u64()
        .filter(|p| (2..=1_000_000).contains(p))
    {
        check.next_page = page as u32;
    }
    check.dock_online = data["dockOnline"].as_bool();
}

pub(super) fn matches_task(event: &Event, task: &DjiTask, at: i64) -> bool {
    let Some(check) = &event.submission_check else {
        return false;
    };
    // The API rounds timestamps down to minutes. Never use the observation
    // time of a migrated record as a lower bound for an earlier flight.
    let source = chrono::NaiveDateTime::parse_from_str(&event.observed_at, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|t| (t - Duration::hours(8)).and_utc().timestamp_millis());
    let Some(start) = check
        .clicked_at
        .or(check.attempted_at)
        .or(check.claimed_at)
        .or(source)
    else {
        return false;
    };
    let floor = start / 60_000 * 60_000;
    let m = &task.mission;
    !check.conflict
        && m.mission_name == event.name
        && m.mission_id == 0
        && task
            .task_id
            .as_deref()
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        && (check.task_id.is_none() || check.task_id == task.task_id)
        && (floor..=at).contains(&task.planned_start_time)
        && (m.start_time == 0 || (floor..=at).contains(&m.start_time))
        && (m.end_time == 0 || (floor..=at).contains(&m.end_time))
        && (m.end_time == 0 || m.end_time >= m.start_time)
        && matches!(
            task.status.as_str(),
            "执行成功" | "部分执行" | "执行失败" | "执行终止"
        )
        && if task.actual_time_missing {
            task.status != "执行成功"
                && (m.start_time == 0 || m.end_time == 0 || m.start_time == m.end_time)
        } else {
            m.start_time > 0 && m.end_time > m.start_time && m.end_time - m.start_time < 86_400_000
        }
}

// Called under the flight gate with the latest matching event. The report
// synchronizer also checks the conflict flag before consuming cached receipts.
pub(super) fn verify(db: &Connection, checked: Event, data: &Value) -> Result<(), String> {
    let Some(mut event) = current(db)?.filter(|e| {
        e.id == checked.id && e.name == checked.name && e.status == checked.status && enabled(e)
    }) else {
        return Err("任务已变化，已忽略旧的司空回执".into());
    };
    if data["eventId"] != event.id || data["name"] != event.name {
        return Err("司空状态回执与原事件不匹配".into());
    }
    if is_draft_wait(data, &event) {
        return Err("工作页有待处理的草稿，保留原任务并继续核查".into());
    }
    let on_draft = data["onDraft"] == true;
    if (on_draft && (data["url"] != format!("{PLAN_URL}/create-plan") || !data["status"].is_null()))
        || (!on_draft && data["url"] != PLAN_URL)
    {
        return Err("司空状态核查来源不匹配".into());
    }
    let at = chrono::Utc::now().timestamp_millis();
    initialize(&mut event, at);
    evidence(&mut event, data, at);
    let task = serde_json::from_value::<Option<DjiTask>>(data["endedTask"].clone())
        .map_err(|_| "司空已结束任务回执格式不匹配")?;
    let conflict = data["conflict"] != false
        || task
            .as_ref()
            .is_some_and(|t| !data["status"].is_null() && data["status"] != t.status);
    let check = event.submission_check.as_mut().ok_or("未找到提交记录")?;
    // Keep the platform row identity once a live execution has been seen.
    // A later same-name row cannot close it, even after a restart.
    let row_id = data["taskId"].as_str();
    let wrong_row = row_id.is_some_and(|id| {
        uuid::Uuid::parse_str(id).is_err()
            || check.task_id.as_deref().is_some_and(|known| known != id)
            || task
                .as_ref()
                .is_some_and(|t| t.task_id.as_deref() != Some(id))
    });
    let missing_known_id = check.task_id.is_some()
        && row_id.is_none()
        && task.is_none()
        && matches!(
            data["status"].as_str(),
            Some("执行成功" | "执行失败" | "执行终止" | "已取消")
        );
    check.conflict = conflict
        || wrong_row
        || missing_known_id
        || (check.conflict && data["status"].is_null() && task.is_none());
    if check.conflict {
        save(db, &event)?;
        return Err("司空同名任务或状态存在冲突，将继续核查，禁止重复起飞".into());
    }
    if !data["status"].is_null() && check.task_id.is_none() {
        check.task_id = row_id.map(str::to_owned);
    }
    if let Some(task) = task {
        if !matches_task(&event, &task, at) {
            save(db, &event)?;
            return Err("司空已结束任务的身份或时间未通过核对，继续核查".into());
        }
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        save(&tx, &event)?;
        reconcile_ended_tasks(&tx, &[task])?;
        return tx.commit().map_err(|e| e.to_string());
    }
    save(db, &event)?;
    if data["status"].is_null() {
        return Err(if data["apiUnavailable"] == true {
            "司空已结束任务接口暂不可用，未获得明确结果"
        } else if on_draft {
            "原草稿仍在，已结束任务中暂未核实结果"
        } else {
            "司空未返回可确认的任务状态，继续核查以避免重复起飞"
        }
        .into());
    }
    Ok(())
}

fn alert_due(event: &Event, at: i64) -> bool {
    pending(event)
        && age(event, at) >= 3_600_000
        && event.submission_check.as_ref().is_some_and(|check| {
            check.alert.as_deref() != Some("sent") && at >= check.next_alert_at
        })
}
fn mark_alert(db: &Connection, event: &mut Event, state: &str, at: i64) -> Result<(), String> {
    let check = event.submission_check.as_mut().ok_or("缺少巡查核查记录")?;
    if state == "sending" {
        check.alert_attempts = check.alert_attempts.saturating_add(1);
        // Reserve before SMTP, including if the process dies awaiting a receipt.
        check.next_alert_at = at.saturating_add(match check.alert_attempts {
            1 => 900_000,
            2 => 3_600_000,
            _ => 21_600_000,
        });
    } else if matches!(state, "unconfigured" | "configError")
        && check.alert.as_deref() == Some(state)
    {
        return Ok(());
    }
    check.alert = Some(state.to_owned());
    save(db, event)
}
async fn alert(app: &tauri::AppHandle) -> Result<(), String> {
    let _access = crate::data_reset::access(app)?;
    let flight = app.state::<Flight>();
    let (id, mail) = {
        let _gate = flight.gate.lock().unwrap();
        let db = database(app)?;
        let at = chrono::Utc::now().timestamp_millis();
        let Some(mut event) = current(&db)?.filter(|e| alert_due(e, at)) else {
            return Ok(());
        };
        let mail = match crate::email::prepare_flight_alert(app, &event.id, &event.name) {
            Ok(Some(mail)) => mail,
            Ok(None) => return mark_alert(&db, &mut event, "unconfigured", at),
            Err(_) => return mark_alert(&db, &mut event, "configError", at),
        };
        mark_alert(&db, &mut event, "sending", at)?;
        (event.id, mail)
    };
    let sent = matches!(
        tokio::time::timeout(std::time::Duration::from_secs(90), mail.send()).await,
        Ok(Ok(()))
    );
    crate::runtime_log::record(
        app,
        if sent { "info" } else { "warning" },
        "flight",
        "flight.alert",
        if sent {
            "起飞结果核查告警已发出"
        } else {
            "起飞结果核查告警未确认，稍后重试"
        },
        serde_json::json!({"eventId":id}),
    );
    let _gate = flight.gate.lock().unwrap();
    let db = database(app)?;
    if let Some(mut event) = current(&db)?.filter(|e| e.id == id && pending(e)) {
        mark_alert(
            &db,
            &mut event,
            if sent { "sent" } else { "failed" },
            chrono::Utc::now().timestamp_millis(),
        )?;
    }
    Ok(())
}
pub(super) fn start_alerts(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            if let Err(error) = alert(&app).await {
                crate::runtime_log::record(
                    &app,
                    "warning",
                    "flight",
                    "flight.alert_check",
                    "巡查告警检查失败",
                    serde_json::json!({"error":error}),
                );
            }
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (Connection, Event, i64) {
        let db = crate::monitoring::connect(std::path::Path::new(":memory:")).unwrap();
        let at = chrono::Utc::now().timestamp_millis() / 60_000 * 60_000 - 7_200_000;
        let mut event = new_event("2025-09-01 11:00:00".into(), Some(2.), false);
        event.status = "uncertain".into();
        event.submission_check = Some(Check::claimed(at));
        save(&db, &event).unwrap();
        (db, event, at)
    }
    fn receipt(event: &Event, at: i64) -> Value {
        json!({"eventId":event.id,"url":PLAN_URL,"name":event.name,"status":null,"conflict":false,
            "attemptedAt":at+500,"clickedAt":at+1500,"dockOnline":false,"endedTask":{
            "taskId":uuid::Uuid::new_v4().to_string(),"plannedStartTime":at,
            "mission":{"missionId":0,"missionName":event.name,"startTime":at,"endTime":at+600000},
            "status":"执行成功","mediaReady":false}})
    }
    #[test]
    fn cadence_is_per_submission_and_does_not_speed_up_other_background_reads() {
        let (_, mut e, at) = fixture();
        let mut cadence = Cadence::default();
        assert!(cadence.poll(None, false, at - 1));
        for i in 0..=10 {
            assert!(cadence.poll(Some(&e), false, at + i * 30000));
            assert!(!cadence.poll(Some(&e), false, at + i * 30000 + 29999));
        }
        assert!(!cadence.poll(Some(&e), false, at + 419999));
        assert!(cadence.poll(Some(&e), false, at + 420000));
        e.status = "flying".into();
        assert!(!alert_due(&e, at + 3600000));
        assert!(cadence.poll(Some(&e), false, at + 421000));
        assert!(!cadence.poll(None, false, at + 451000));
        assert!(cadence.poll(None, false, at + 541000));
    }
    #[test]
    fn draft_review_starts_on_transition_and_reports_the_next_real_poll() {
        let (_, mut e, at) = fixture();
        e.status = "review_pending".into();
        let mut cadence = Cadence::default();
        assert!(cadence.poll(Some(&e), false, at - 5000));
        assert_eq!(cadence.next_draft_check(&e, at), at);
        assert!(cadence.poll(Some(&e), true, at));
        assert_eq!(cadence.next_draft_check(&e, at + 5000), at + 120000);
        assert!(!cadence.poll(Some(&e), true, at + 119999));
        assert!(cadence.poll(Some(&e), true, at + 120000));
        e.status = "submitted".into();
        assert!(cadence.poll(Some(&e), false, at + 125000));
    }
    #[test]
    fn month_of_misses_and_restarts_never_frees_or_replays_an_uncertain_submission() {
        let (db, mut e, at) = fixture();
        e.submission_check = None;
        save(&db, &e).unwrap();
        recover(&db).unwrap();
        let first = current(&db)
            .unwrap()
            .unwrap()
            .submission_check
            .unwrap()
            .since;
        assert!(first > at);
        for day in 0..31 {
            recover(&db).unwrap();
            let mut event = current(&db).unwrap().unwrap();
            assert_eq!(event.id, e.id);
            assert_eq!(event.status, "uncertain");
            assert_eq!(
                event.submission_check.as_ref().unwrap().since,
                if day == 0 { first } else { at }
            );
            let mut data = receipt(&event, at);
            data["endedTask"] = Value::Null;
            data["clickedAt"] = Value::Null;
            data["attemptedAt"] = json!(at);
            data["dockOnline"] = json!(day % 2 == 0);
            data["planAbsent"] = json!(true);
            data["nextPage"] = json!(day + 3);
            assert!(verify(&db, event.clone(), &data).is_err());
            event = current(&db).unwrap().unwrap();
            assert_eq!(lookup_page(&event), Some(day + 3));
            assert!(event
                .submission_check
                .as_ref()
                .unwrap()
                .clicked_at
                .is_none());
            assert!(submitted_for_hour(&db, &e.observed_at).unwrap());
            assert!(!draft_recovery::eligible(&db, &event, now()).unwrap());
            assert!(claim_due(&db, at + i64::from(day) * 86400000, 0)
                .unwrap()
                .is_none());
            assert!(claim_submission(&db, &mut event, now()).unwrap().is_none());
        }
    }
    #[test]
    fn failed_alert_backoff_and_success_survive_restarts() {
        let (db, mut e, at) = fixture();
        let due = at + 3600000;
        assert!(!alert_due(&e, due - 1));
        assert!(alert_due(&e, due));
        mark_alert(&db, &mut e, "unconfigured", due).unwrap();
        assert!(alert_due(&e, due));
        let mut next = due;
        for delay in [900000, 3600000, 21600000, 21600000] {
            mark_alert(&db, &mut e, "sending", next).unwrap();
            recover(&db).unwrap();
            e = current(&db).unwrap().unwrap();
            assert!(!alert_due(&e, next + delay - 1));
            mark_alert(&db, &mut e, "failed", next).unwrap();
            next += delay;
            assert!(alert_due(&e, next));
        }
        mark_alert(&db, &mut e, "sent", next).unwrap();
        recover(&db).unwrap();
        assert!(!alert_due(
            &current(&db).unwrap().unwrap(),
            next + 31 * 86400000
        ));
    }
    #[test]
    fn delayed_receipt_cannot_restore_a_replaced_event_or_overwrite_newer_alerts() {
        let (db, e, at) = fixture();
        let mut newer = e.clone();
        mark_alert(&db, &mut newer, "sent", at).unwrap();
        let mut missing = receipt(&e, at);
        missing["endedTask"] = Value::Null;
        assert!(verify(&db, e.clone(), &missing).is_err());
        assert!(!alert_due(&current(&db).unwrap().unwrap(), at + 3600000));
        newer.id = uuid::Uuid::new_v4().to_string();
        save(&db, &newer).unwrap();
        assert!(verify(&db, e.clone(), &receipt(&e, at)).is_err());
        assert_eq!(current(&db).unwrap().unwrap().id, newer.id);
        assert!(setting(&db, &format!("flight_history:{}", e.id))
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_different_execution_cannot_close_a_pending_plan_after_restart() {
        let (db, e, at) = fixture();
        let data = receipt(&e, at);
        let mut active = data.clone();
        active["taskId"] = data["endedTask"]["taskId"].clone();
        active["endedTask"] = Value::Null;
        active["status"] = json!("待执行");
        verify(&db, e.clone(), &active).unwrap();
        apply_observation(&db, &e.id, &e.name, "待执行").unwrap();
        recover(&db).unwrap();
        let mut no_key = active.clone();
        no_key["taskId"] = Value::Null;
        no_key["status"] = json!("执行成功");
        assert!(verify(&db, current(&db).unwrap().unwrap(), &no_key).is_err());
        assert!(verify(&db, current(&db).unwrap().unwrap(), &receipt(&e, at)).is_err());
        assert_eq!(current(&db).unwrap().unwrap().status, "submitted");
        verify(&db, current(&db).unwrap().unwrap(), &data).unwrap();
        assert!(current(&db).unwrap().is_none());
    }

    #[test]
    fn stale_conflicting_foreign_or_invalid_receipts_cannot_archive() {
        for kind in [
            "status",
            "eventId",
            "name",
            "url",
            "conflict",
            "taskId",
            "missionName",
            "stale",
            "future",
            "incomplete",
        ] {
            let (db, e, at) = fixture();
            let mut data = receipt(&e, at);
            match kind {
                "status" => data[kind] = json!("执行中"),
                "conflict" => data[kind] = json!(true),
                "taskId" => data["endedTask"][kind] = json!("invalid"),
                "missionName" => data["endedTask"]["mission"][kind] = json!("other"),
                "stale" => data["endedTask"]["plannedStartTime"] = json!(at - 60000),
                "future" => data["endedTask"]["mission"]["endTime"] = json!(at + 86400000),
                "incomplete" => data["endedTask"]["actualTimeMissing"] = json!(true),
                _ => data[kind] = json!("wrong"),
            }
            assert!(verify(&db, e.clone(), &data).is_err(), "{kind}");
            if matches!(kind, "status" | "conflict") {
                reconcile_ended_tasks(
                    &db,
                    &[serde_json::from_value(data["endedTask"].clone()).unwrap()],
                )
                .unwrap();
            }
            assert_eq!(current(&db).unwrap().unwrap().id, e.id);
        }
    }
    #[test]
    fn successful_api_recovery_on_list_or_original_draft_archives_actual_times_and_claim() {
        for draft in [true, false] {
            let (db, e, at) = fixture();
            let mut data = receipt(&e, at);
            if draft {
                data["onDraft"] = json!(true);
                data["url"] = json!(format!("{PLAN_URL}/create-plan"));
            }
            verify(&db, e.clone(), &data).unwrap();
            assert!(current(&db).unwrap().is_none());
            assert!(submitted_for_hour(&db, &e.observed_at).unwrap());
            let archived: Event = serde_json::from_str(
                &setting(&db, &format!("flight_history:{}", e.id))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(archived.status, "completed");
            assert_eq!(archived.flight_time.unwrap().duration_ms, 600000);
            let check = archived.submission_check.unwrap();
            assert_eq!(check.clicked_at, Some(at + 1500));
            assert_eq!(
                check.task_id.as_deref(),
                data["endedTask"]["taskId"].as_str()
            );
        }
    }
}
