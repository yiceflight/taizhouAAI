//! A missing plan never resolves an ambiguous submission. A reserved hour also
//! requires an explicit stop receipt and remains consumed after draft cleanup.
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
    if setting(db, &format!("flight_handled:{hour}"))?.as_deref() != Some(&event.id) {
        return Ok(false);
    }
    let claim = setting(db, &format!("flight_submission:{hour}"))?;
    match (&event.submission_check, claim.as_deref()) {
        (None, None) => {}
        (Some(check), Some(owner))
            if owner == event.id
                && check.confirmed_stop()
                && setting(db, "flight_click_until")?.as_deref() == Some("0") => {}
        _ => return Ok(false),
    }
    if at - source >= dispatch::MAX_AGE {
        return Ok(true);
    }

    // A queued hour can outlive a settings change or a corrected reading.
    // Recompute the same signal used by dispatch before each check and commit.
    let Some(waiting) = setting(db, "flight_waiting_hour")?.filter(|h| h.as_str() > hour) else {
        return Ok(false);
    };
    if setting(db, "enabled")?.as_deref() == Some("false") || auto_handled_for_hour(db, &waiting)? {
        return Ok(false);
    }
    let settings = crate::settings::read(db)?;
    let rows = fresh_readings(db, &settings, at)?;
    Ok(
        dispatch::signal(&rows, &settings).is_some_and(|signal| signal.time == waiting)
            && settings.no_fly_reason(at).is_none()
            && settings.no_fly_reason(parse(&waiting)?).is_none(),
    )
}

pub(super) fn verified_absence(result: &serde_json::Value, event: &Event) -> bool {
    result["eventId"] == event.id
        && result["name"] == event.name
        && result["url"] == PLAN_URL
        && result.get("status").is_some_and(serde_json::Value::is_null)
        && result["checkedBothLists"] == true
        && result["noSubmissionClaim"] == true
        && result["planAbsent"] == true
        && no_click_evidence(result)
}

pub(super) fn no_click_evidence(result: &serde_json::Value) -> bool {
    result["taskId"].is_null()
        && result["endedTask"].is_null()
        && ["submitted", "clicked", "conflict"]
            .iter()
            .all(|key| result.get(*key).is_none_or(|v| v == false))
        && result["attemptedAt"].is_null()
        && result["clickedAt"].is_null()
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
    event.draft_wait_detail = None;
    let confirmed = matches!(elapsed, Some(60_000..=600_000));
    if confirmed {
        let reason = "已确认未提交，司空连续两次完整核查均未找到原计划，已自动归档旧小时草稿";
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
