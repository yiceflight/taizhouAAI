//! A missing plan never resolves a submission. Only a local automatic draft
//! which never acquired the durable submission claim can be retired here.
use super::*;
use chrono::NaiveDateTime;

pub(super) fn eligible(db: &Connection, event: &Event, at: NaiveDateTime) -> Result<bool, String> {
    if event.source != "auto"
        || event.preview
        || event.manual_confirmation != Some(false)
        || event.status != "review_pending"
        || event.draft_phase != DraftPhase::ReviewRequired
        || event.resolved_at.is_some()
        || event.flight_time.is_some()
    {
        return Ok(false);
    }
    let Some(hour) = event
        .source_hour
        .as_deref()
        .filter(|h| *h == event.observed_at)
    else {
        return Ok(false);
    };
    let Ok(source) = parse(hour) else {
        return Ok(false);
    };
    Ok(at - source >= dispatch::MAX_AGE
        && setting(db, &format!("flight_handled:{hour}"))?.as_deref() == Some(&event.id)
        && !submitted_for_hour(db, hour)?)
}

pub(super) fn verified_absence(result: &serde_json::Value, event: &Event) -> bool {
    result["eventId"] == event.id
        && result["name"] == event.name
        && result["url"] == PLAN_URL
        && result.get("status").is_some_and(serde_json::Value::is_null)
        && result["checkedBothLists"] == true
        && result["noSubmissionClaim"] == true
        && result["planAbsent"] == true
        && result["submitted"].as_bool() != Some(true)
        && result["flightTime"].is_null()
}

// A normal poll runs every two minutes. Rapid refresh clicks cannot stand in
// for independent polls, and an old sample cannot survive a long outage.
pub(super) fn record_absence(
    db: &Connection,
    checked: &Event,
    at: NaiveDateTime,
) -> Result<bool, String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let Some(mut event) = current(&tx)?.filter(|e| {
        e.id == checked.id && e.name == checked.name && e.source_hour == checked.source_hour
    }) else {
        return Ok(false);
    };
    if !eligible(&tx, &event, at)? {
        return Ok(false);
    }
    let ms = (at - Duration::hours(8)).and_utc().timestamp_millis();
    let elapsed = event
        .draft_absent_at
        .and_then(|first| ms.checked_sub(first));
    event.status_checked_at = Some(ms);
    event.status_check_error = None;
    let confirmed = matches!(elapsed, Some(60_000..=600_000));
    if confirmed {
        let reason = "自动草稿已过期，客户端和插件均无提交记录，司空连续两次完整核查均未找到原计划，已自动结束本地处理";
        let hour = event.observed_at.clone();
        event.resolved_at = Some(ms);
        event.draft_absent_at = None;
        event.retry_at = None;
        event.launch_at = None;
        event.error = Some(match event.error {
            Some(original) => format!("{original}\n{reason}"),
            None => reason.into(),
        });
        archive(&tx, &event)?;
        skip_superseded_hour(&tx, &hour, reason)?;
        // Keep the waiting hour. The scheduler rechecks the latest signal,
        // age, readiness and no-fly periods before creating a new countdown.
        tx.execute("DELETE FROM monitor_settings WHERE key='flight_event'", [])
            .map_err(|e| e.to_string())?;
    } else {
        if !matches!(elapsed, Some(0..60_000)) {
            event.draft_absent_at = Some(ms);
        }
        save(&tx, &event)?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(confirmed)
}
