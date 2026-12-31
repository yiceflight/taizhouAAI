use super::Event;
use crate::monitoring::{parse, put, setting};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize)]
pub(crate) struct Entry {
    at: Option<i64>,
    sync: bool,
    assessment: bool,
    task: Option<String>,
    title: String,
    detail: String,
}

pub(crate) fn read(
    db: &Connection,
    oldest: &str,
    newest: &str,
) -> Result<BTreeMap<String, Vec<Entry>>, String> {
    let mut stmt = db.prepare("SELECT hour, at, task, title, detail, subject='sync', subject='assessment' FROM hourly_dispositions WHERE hour BETWEEN ? AND ? ORDER BY hour, at, id").map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([oldest, newest], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Entry {
                    at: r.get(1)?,
                    sync: r.get(5)?,
                    assessment: r.get(6)?,
                    task: r.get(2)?,
                    title: r.get(3)?,
                    detail: r.get(4)?,
                },
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut result = BTreeMap::<_, Vec<Entry>>::new();
    for row in rows {
        let (hour, entry) = row.map_err(|e| e.to_string())?;
        result.entry(hour).or_default().push(entry);
    }
    Ok(result)
}

fn append(db: &Connection, hour: &str, subject: &str, entry: Entry) -> Result<(), String> {
    db.execute("INSERT INTO hourly_dispositions(hour, subject, at, task, title, detail)
        SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE NOT EXISTS (
            SELECT 1 FROM (SELECT title, detail FROM hourly_dispositions WHERE hour=?1 AND subject=?2 ORDER BY id DESC LIMIT 1)
            WHERE title=?5 AND detail=?6)", params![hour, subject, entry.at, entry.task, entry.title, entry.detail]).map_err(|e| e.to_string())?;
    Ok(())
}

// One assessment per hour. Fill in the second indicator on the same line,
// preserving subsequent task receipts and the original position in the log.
pub(super) fn assessment(
    db: &Connection,
    hour: &str,
    title: &str,
    detail: String,
) -> Result<(), String> {
    let at = chrono::Utc::now().timestamp_millis();
    let updated = db.execute("UPDATE hourly_dispositions SET at=?2, title=?3, detail=?4 WHERE hour=?1 AND subject='assessment'", params![hour, at, title, detail]).map_err(|e| e.to_string())?;
    if updated == 0 {
        db.execute("INSERT INTO hourly_dispositions(hour, subject, at, title, detail) VALUES (?, 'assessment', ?, ?, ?)", params![hour, at, title, detail]).map_err(|e| e.to_string())?;
    }
    Ok(())
}
pub(super) fn decision(
    db: &Connection,
    hour: &str,
    title: &str,
    detail: String,
) -> Result<(), String> {
    append(
        db,
        hour,
        "evaluation",
        Entry {
            at: Some(chrono::Utc::now().timestamp_millis()),
            sync: false,
            assessment: false,
            task: None,
            title: title.into(),
            detail,
        },
    )
}

fn receipt(db: &Connection, event: &Event, at: Option<i64>) -> Result<(), String> {
    let hour = event
        .source_hour
        .as_deref()
        .or_else(|| (event.source == "auto").then_some(event.observed_at.as_str()));
    let Some(hour) = hour else {
        return Ok(());
    };
    let preview = event.preview || event.source == "preview";
    let mode = if preview {
        "填写演练"
    } else if event.source == "manual" {
        "手动发起"
    } else if event.status == "ready" || event.manual_confirmation == Some(true) {
        "超标告警 · 人工确认"
    } else if event.manual_confirmation == Some(false) {
        "超标告警 · 自动执行"
    } else if event.source == "auto" {
        "超标告警"
    } else {
        "巡查任务"
    };
    let source_expired = at.is_some_and(|ms| {
        parse(hour).is_ok_and(|source| {
            let source_utc = (source - chrono::Duration::hours(8)).and_utc();
            ms > (source_utc + chrono::Duration::hours(3)).timestamp_millis()
        })
    });
    let state = match event.status.as_str() {
        "countdown" if event.manual_confirmation == Some(true) => "等待填写计划",
        "countdown" => "等待调度（倒计时）",
        "preparing" if event.retry_at.is_some() => "等待司空页面，稍后自动继续",
        "preparing" => "正在填写计划",
        "review_pending" => "计划状态待核查",
        "ready" if preview => "计划填写完成",
        "ready" if event.resolved_at.is_none() && source_expired => {
            "已过来源数据有效期，仍无人工确认回执"
        }
        "ready" => "待人工确认",
        "submitting" => "正在提交起飞请求",
        "submitted" => "起飞请求已提交",
        "uncertain" => "提交结果待核查",
        "flying" => "司空任务执行中",
        "paused" => "司空任务暂停",
        "completed" => "巡飞已完成",
        "flight_error" if event.error.as_deref().is_some_and(|reason| reason.starts_with("司空任务已结束：")) => {
            "执飞异常 · 任务已结束"
        }
        "flight_error" => "执飞异常",
        "failed" if event.retry_at.is_some() => "准备失败，等待重试",
        "failed" => "准备失败，未发送起飞请求",
        "not_flown" => "已记录未起飞",
        "restricted" => "禁飞时段，已跳过",
        "canceled" => "任务已取消",
        "dismissed" => "任务已结束处理",
        other => other,
    };
    let mut title = format!("{mode} · {state}");
    if event.resolved_at.is_some() {
        title.push_str(" · 已结束本地处理");
    }
    let mut details = Vec::new();
    if event.attempt > 1 {
        details.push(format!("第 {} 次尝试", event.attempt));
    }
    if let Some(error) = &event.error {
        details.push(error.clone());
    }
    if let Some(error) = &event.status_check_error {
        details.push(format!("状态核查：{error}"));
    } else if let Some(waiting) = &event.draft_wait_detail {
        details.push(format!("草稿核查：{waiting}"));
    } else if event.draft_absent_at.is_some() && event.resolved_at.is_none() {
        details.push("首次完整核查未找到原计划，等待复核".into());
    }
    append(
        db,
        hour,
        &event.id,
        Entry {
            at,
            sync: false,
            assessment: false,
            task: Some(event.name.clone()),
            title,
            detail: details.join("\n"),
        },
    )
}

pub(super) fn store(db: &Connection, key: &str, event: &Event) -> Result<(), String> {
    let write = |db: &Connection| {
        super::remember_submission(db, event)?;
        put(
            db,
            key,
            &serde_json::to_string(event).map_err(|e| e.to_string())?,
        )?;
        receipt(db, event, Some(chrono::Utc::now().timestamp_millis()))
    };
    if !db.is_autocommit() {
        return write(db);
    }
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    write(&tx)?;
    tx.commit().map_err(|e| e.to_string())
}

// Old clients kept only the last receipt. Import it once without inventing a transition time.
pub(super) fn import_receipts(db: &Connection) -> Result<(), String> {
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if setting(&tx, "hourly_dispositions_imported")?.is_some() {
        return Ok(());
    }
    {
        let mut stmt = tx.prepare("SELECT value FROM (
            SELECT value, rowid AS sequence, key='flight_event' AS active,
                row_number() OVER (PARTITION BY json_extract(value,'$.id')
                    ORDER BY key='flight_event' DESC, key GLOB 'flight_history:*' DESC, rowid DESC) AS choice
            FROM monitor_settings WHERE key='flight_event' OR key GLOB 'flight_history:*' OR key GLOB 'flight_restricted:*'
        ) WHERE choice=1 ORDER BY active, sequence").map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let event: Event = serde_json::from_str(&row.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            receipt(&tx, &event, None)?;
        }
    }
    put(&tx, "hourly_dispositions_imported", "true")?;
    tx.commit().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        flight::{archive, new_event, save},
        monitoring::connect,
    };
    use std::path::Path;

    #[test]
    fn receipt_history_preserves_cross_hour_transitions_and_deduplicates_polling() {
        let db = connect(Path::new(":memory:")).unwrap();
        let hour = "2026-10-20 23:00:00";
        let mut event = new_event(hour.into(), None, false);
        event.source_hour = Some(hour.into());
        event.manual_confirmation = Some(true);
        event.status = "ready".into();
        let source = (parse(hour).unwrap() - chrono::Duration::hours(8))
            .and_utc()
            .timestamp_millis();
        receipt(&db, &event, Some(source + 3_600_000)).unwrap();
        receipt(&db, &event, Some(source + 10_800_001)).unwrap();
        receipt(&db, &event, Some(source + 10_810_000)).unwrap();
        event.status = "submitted".into();
        save(&db, &event).unwrap();
        event.status = "completed".into();
        archive(&db, &event).unwrap();
        let mut manual = new_event("2026-10-21 02:20:00".into(), None, false);
        manual.source = "manual".into();
        save(&db, &manual).unwrap();
        manual.source_hour = Some(hour.into());
        save(&db, &manual).unwrap();
        let logs = read(&db, hour, "2026-10-21 03:00:00").unwrap();
        assert_eq!(logs.len(), 1);
        let titles: Vec<_> = logs[hour].iter().map(|e| e.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "超标告警 · 人工确认 · 待人工确认",
                "超标告警 · 人工确认 · 已过来源数据有效期，仍无人工确认回执",
                "超标告警 · 人工确认 · 起飞请求已提交",
                "超标告警 · 人工确认 · 巡飞已完成",
                "手动发起 · 正在填写计划"
            ]
        );
    }

    #[test]
    fn legacy_import_includes_hidden_tasks_over_list_limit_and_prefers_current_receipt() {
        let db = connect(Path::new(":memory:")).unwrap();
        let hour = "2026-10-21 01:00:00";
        for i in 0..35 {
            let mut event = new_event(hour.into(), Some(2.), false);
            event.status = "restricted".into();
            put(
                &db,
                &format!("flight_history:{}", event.id),
                &serde_json::to_string(&event).unwrap(),
            )
            .unwrap();
            put(&db, &format!("flight_task_hidden:{}", event.id), "true").unwrap();
            if i == 34 {
                event.status = "completed".into();
                put(&db, "flight_event", &serde_json::to_string(&event).unwrap()).unwrap();
            }
        }
        import_receipts(&db).unwrap();
        import_receipts(&db).unwrap();
        let logs = read(&db, hour, hour).unwrap();
        assert_eq!(logs[hour].len(), 35);
        assert!(logs[hour].iter().all(|e| e.at.is_none()));
        assert_eq!(
            logs[hour]
                .iter()
                .filter(|e| e.title.contains("巡飞已完成"))
                .count(),
            1
        );
    }
}
