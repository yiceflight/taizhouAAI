//! Scheduling uses Beijing wall time. The browser receives an exclusive
//! Unix millisecond deadline for the final click.
use super::*;
use crate::settings::Settings;
use chrono::NaiveDateTime;

pub(super) const MAX_AGE: Duration = Duration::hours(3);
const SUBMIT_WINDOW: Duration = Duration::seconds(100);

pub(super) struct TriggerReading {
    pub time: String,
    pub k: Option<f64>,
    pub pm25: Option<f64>,
    pub exceeded: bool,
}

pub(super) fn fresh_readings(
    db: &Connection,
    settings: &Settings,
    at: NaiveDateTime,
) -> Result<Vec<TriggerReading>, String> {
    let mut stmt = db.prepare("SELECT observed_at, CASE WHEN ?3 THEN potassium END, CASE WHEN ?4 THEN pm25 END
        FROM hourly_observations WHERE city_code='321200' AND observed_at BETWEEN ?1 AND ?2
        AND ((?3 AND potassium IS NOT NULL) OR (?4 AND pm25 IS NOT NULL)) ORDER BY observed_at DESC").map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                (at - MAX_AGE).format("%Y-%m-%d %H:%M:%S").to_string(),
                at.format("%Y-%m-%d %H:%M:%S").to_string(),
                settings.potassium_enabled,
                settings.pm25_enabled
            ],
            |r| {
                let k: Option<f64> = r.get(1)?;
                let pm25: Option<f64> = r.get(2)?;
                Ok(TriggerReading {
                    time: r.get(0)?,
                    k,
                    pm25,
                    exceeded: k.is_some_and(|v| v > settings.potassium_threshold)
                        || pm25.is_some_and(|v| v > settings.pm25_threshold),
                })
            },
        )
        .map_err(|e| e.to_string())?;
    let mut result = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    // Stored timestamps are whole hours. SQL truncates the fractional second.
    if let Some(last) = result.last() {
        if at - parse(&last.time)? > MAX_AGE {
            result.pop();
        }
    }
    Ok(result)
}

// Only the newest valid value of each enabled metric competes. A normal PM2.5
// sample cannot supersede a delayed K+ sample, or vice versa. A newer high
// sample wins ties between different source hours; never replay a backlog.
pub(super) fn signal(rows: &[TriggerReading], settings: &Settings) -> Option<TriggerReading> {
    let k = rows.iter().find(|r| r.k.is_some());
    let pm = rows.iter().find(|r| r.pm25.is_some());
    let hour = k
        .filter(|r| r.k.is_some_and(|v| v > settings.potassium_threshold))
        .into_iter()
        .chain(pm.filter(|r| r.pm25.is_some_and(|v| v > settings.pm25_threshold)))
        .map(|r| &r.time)
        .max()?;
    // Keep the full row for the hourly log, but never name a PM2.5 mission
    // after a K+ value already superseded by a newer normal sample.
    Some(TriggerReading {
        time: hour.clone(),
        k: k.filter(|r| &r.time == hour).and_then(|r| r.k),
        pm25: pm.filter(|r| &r.time == hour).and_then(|r| r.pm25),
        exceeded: true,
    })
}

pub(super) fn latest_trigger(
    db: &Connection,
    settings: &Settings,
    at: NaiveDateTime,
) -> Result<Option<TriggerReading>, String> {
    Ok(fresh_readings(db, settings, at)?.into_iter().next())
}

pub(super) fn manual_hour(db: &Connection, at: NaiveDateTime) -> Result<String, String> {
    let settings = Settings {
        potassium_enabled: true,
        pm25_enabled: true,
        ..Default::default()
    };
    Ok(latest_trigger(db, &settings, at)?
        .map(|r| r.time)
        .unwrap_or_else(|| at.format("%Y-%m-%d %H:00:00").to_string()))
}

pub(super) fn source_valid(
    db: &Connection,
    event: &Event,
    at: NaiveDateTime,
    require_current: bool,
) -> Result<bool, String> {
    if event.source != "auto" {
        return Ok(true);
    }
    if setting(db, "enabled")?.as_deref() == Some("false") {
        return Ok(false);
    }
    let settings = crate::settings::read(db)?;
    let rows = fresh_readings(db, &settings, at)?;
    let hour = submission_hour(event);
    // A running countdown is a saved decision. A deferred or retried task
    // must additionally still own the latest qualifying signal.
    Ok(if require_current {
        signal(&rows, &settings).is_some_and(|r| Some(r.time.as_str()) == hour)
    } else {
        rows.iter().any(|r| {
            Some(r.time.as_str()) == hour
                && ((event.potassium.is_some()
                    && r.k.is_some_and(|v| v > settings.potassium_threshold))
                    || (event.pm25.is_some()
                        && r.pm25.is_some_and(|v| v > settings.pm25_threshold)))
        })
    })
}

pub(super) fn deadline(db: &Connection, event: &Event, at: NaiveDateTime) -> Result<i64, String> {
    if let Some(reason) = restriction_reason(db, event, at)? {
        return Err(reason);
    }
    let mut end = at + SUBMIT_WINDOW;
    if event.source == "auto" {
        end = end.min(parse(submission_hour(event).ok_or("自动任务缺少来源小时")?)? + MAX_AGE);
    }
    for period in crate::settings::read(db)?.no_fly_periods {
        let time = chrono::NaiveTime::parse_from_str(&period.start, "%H:%M")
            .map_err(|_| "禁飞时间格式无效")?;
        let mut start = at.date().and_time(time);
        if start <= at {
            start += Duration::days(1);
        }
        end = end.min(start);
    }
    Ok((end - Duration::hours(8)).and_utc().timestamp_millis())
}

pub(super) fn claim_submission(
    db: &Connection,
    event: &mut Event,
    at: NaiveDateTime,
) -> Result<Option<i64>, String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if needs_confirmation(event)
        || !current(&tx)?
            .is_some_and(|e| e.id == event.id && e.status == "preparing" && !needs_confirmation(&e))
    {
        return Ok(None);
    }
    if let Some(reason) = restriction_reason(&tx, event, at)? {
        restrict(&tx, event, reason)?;
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(None);
    }
    if !source_valid(&tx, event, at, event.workspace_delayed || event.attempt > 1)? {
        stop_invalid_source(&tx, event)?;
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(None);
    }
    if let Some(hour) = submission_hour(event) {
        if submitted_for_hour(&tx, hour)? {
            event.status = "canceled".into();
            event.error = Some("本小时已有起飞请求，已取消重复提交".into());
            save(&tx, event)?;
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(None);
        }
    }
    let deadline = deadline(&tx, event, at)?;
    if deadline <= (at - Duration::hours(8)).and_utc().timestamp_millis() {
        stop_invalid_source(&tx, event)?;
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(None);
    }
    event.manual_confirmation = Some(false);
    event.status = "submitting".into();
    event.submission_check = Some(submission_recovery::Check::claimed((at - Duration::hours(8)).and_utc().timestamp_millis()));
    save(&tx, event)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(deadline))
}

pub(crate) fn authorize_dispatch(
    db: &Connection,
    job: &serde_json::Value,
    at: NaiveDateTime,
) -> Result<i64, String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let event = current(&tx)?
        .filter(|e| {
            e.status == "submitting"
                && !needs_confirmation(e)
                && e.draft_phase == DraftPhase::FormEntered
                && e.resolved_at.is_none()
                && job["eventId"] == e.id
                && job["name"] == e.name
                && job["submit"] == true
                && e.draft_route_id
                    .as_deref()
                    .is_some_and(|id| job["routeId"] == id)
        })
        .ok_or("原计划或航线已变化，未派发提交请求。")?;
    let route = FlightRoute {
        name: job["route"].as_str().ok_or("缺少航线名称。")?.to_owned(),
        folder_path: serde_json::from_value(job["folderPath"].clone())
            .map_err(|_| "提交航线信息不完整。")?,
        ..Default::default()
    };
    if route.folder_path.is_empty() || event.route.as_deref() != Some(route.selection().as_str()) {
        return Err("原计划航线或文件夹已变化，未派发提交请求。".into());
    }
    let hour = submission_hour(&event).ok_or("缺少原计划来源小时。")?;
    if setting(&tx, &format!("flight_submission:{hour}"))?.as_deref() != Some(&event.id)
        || !source_valid(
            &tx,
            &event,
            at,
            job["queuedForWorkspace"] == true || event.workspace_delayed || event.attempt > 1,
        )?
    {
        return Err("原计划的提交名额或触发条件已变化，未派发提交请求。".into());
    }
    let end = deadline(&tx, &event, at)?.min(job["expiresAt"].as_i64().ok_or("缺少提交期限。")?);
    if end <= (at - Duration::hours(8)).and_utc().timestamp_millis() {
        return Err("提交请求已过期，请核查原计划。".into());
    }
    // Serialize settings changes with dispatch, without holding a lock across Chrome I/O.
    put(&tx, "flight_click_until", &end.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(end)
}
