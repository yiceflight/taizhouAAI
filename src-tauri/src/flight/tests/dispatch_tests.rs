use super::*;

fn stamp(local: chrono::NaiveDateTime) -> i64 {
    (local - Duration::hours(8)).and_utc().timestamp_millis()
}

#[test]
fn late_metric_has_the_same_decision_on_import_queue_retry_and_submission() {
    let earlier = "2026-12-28 14:00:00";
    let newer = "2026-12-28 15:00:00";
    let at = parse(newer).unwrap();
    for potassium in [true, false] {
        for together in [true, false] {
            let mut db = db();
            if potassium {
                reading_pm25(&db, newer, Some(20.));
            } else {
                reading(&db, newer, Some(0.1));
            }
            if !together {
                assert!(observe(&mut db, at, true).unwrap().is_none());
            }
            if potassium {
                reading(&db, earlier, Some(2.));
            } else {
                reading_pm25(&db, earlier, Some(70.));
            }
            let created = observe(&mut db, at, true).unwrap().unwrap();
            assert_eq!(created.source_hour.as_deref(), Some(earlier));
            let due = created.launch_at.unwrap();
            let mut event = claim_due(&db, due, 0).unwrap().unwrap();
            let recheck = at + Duration::minutes(5);
            authorize_preflight(&db, &event.id, recheck, true, false).unwrap();
            event = current(&db).unwrap().unwrap();
            assert!(event.workspace_delayed);
            wait_for_preparation(&mut event, ENTRY_WAIT.into(), ENTRY_PROBE_MS, due);
            save(&db, &event).unwrap();
            let mut event = claim_due(&db, due + ENTRY_PROBE_MS, 0).unwrap().unwrap();
            event.status = "failed".into();
            event.retry_at = Some(due + RETRY_DELAY_MS);
            save(&db, &event).unwrap();
            let mut retry = claim_due(&db, due + RETRY_DELAY_MS, 0).unwrap().unwrap();
            assert_eq!(retry.source_hour, created.source_hour);
            assert!(
                claim_submission(&db, &mut retry, recheck + Duration::minutes(2))
                    .unwrap()
                    .is_some()
            );
            assert!(submitted_for_hour(&db, earlier).unwrap());
            assert!(!submitted_for_hour(&db, newer).unwrap());
        }
    }
}

#[test]
fn waiting_signal_survives_other_metrics_normal_hour() {
    let mut db = db();
    let h = "2026-12-28 14:00:00";
    let t = parse(h).unwrap();
    let old = begin_manual_at(&db, true, None, false, None, t).unwrap();
    reading(&db, h, Some(2.));
    assert!(observe(&mut db, t, true).unwrap().is_none());
    reading_pm25(&db, "2026-12-28 15:00:00", Some(1.));
    assert!(observe(&mut db, t + Duration::hours(1), true)
        .unwrap()
        .is_none());
    cancel(&db, &old.id).unwrap();
    let next = observe(&mut db, t + Duration::hours(1), true)
        .unwrap()
        .unwrap();
    assert_eq!(next.source_hour.as_deref(), Some(h));
}

#[test]
fn obsolete_same_metric_cannot_be_replayed_by_a_late_import() {
    let mut db = db();
    let at = parse("2026-12-28 15:00:00").unwrap();
    reading(&db, "2026-12-28 15:00:00", Some(0.1));
    assert!(observe(&mut db, at, true).unwrap().is_none());
    reading(&db, "2026-12-28 14:00:00", Some(3.));
    assert!(observe(&mut db, at, true).unwrap().is_none());
    assert!(current(&db).unwrap().is_none());
}

#[test]
fn stale_countdown_and_expiry_during_review_do_not_consume_submission() {
    for during_review in [false, true] {
        let mut db = db();
        let h = "2026-12-28 10:00:00";
        let t = parse(h).unwrap();
        reading(&db, h, Some(2.0));
        let seen = t + Duration::minutes(if during_review { 174 } else { 178 });
        let event = observe(&mut db, seen, true).unwrap().unwrap();
        let due = claim_due(&db, event.launch_at.unwrap(), 0).unwrap();
        if during_review {
            let mut event = due.unwrap();
            event.draft_phase = DraftPhase::FormEntered;
            save(&db, &event).unwrap();
            let expired = t + Duration::hours(3) + Duration::milliseconds(1);
            assert!(claim_submission(&db, &mut event, expired)
                .unwrap()
                .is_none());
            assert_eq!(current(&db).unwrap().unwrap().status, "review_pending");
        } else {
            assert!(due.is_none());
            assert_eq!(current(&db).unwrap().unwrap().status, "canceled");
        }
        assert!(!submitted_for_hour(&db, h).unwrap());
    }
}

#[test]
fn submission_deadline_is_capped_by_data_age_and_next_beijing_restriction() {
    let db = db();
    let t = parse("2026-12-28 04:00:00").unwrap();
    let auto = new_event("2026-12-28 02:00:00".into(), Some(3.), false);
    let mut manual = auto.clone();
    manual.source = "manual".into();
    let start = t + Duration::hours(1);
    let at = start - Duration::milliseconds(200);
    assert_eq!(dispatch::deadline(&db, &auto, at).unwrap(), stamp(start));
    assert_eq!(
        dispatch::deadline(&db, &manual, at).unwrap(),
        stamp(at) + 100000
    );
    morning_restriction(&db);
    assert_eq!(dispatch::deadline(&db, &manual, at).unwrap(), stamp(start));
    assert!(dispatch::deadline(&db, &manual, start).is_err());
    let mut settings = crate::settings::read(&db).unwrap();
    settings.no_fly_periods.push(crate::settings::NoFlyPeriod {
        start: "00:00".into(),
        end: "01:00".into(),
    });
    crate::settings::save_and_reconcile(&db, &settings, at).unwrap();
    let midnight = parse("2026-12-29 00:00:00").unwrap();
    assert_eq!(
        dispatch::deadline(&db, &manual, midnight - Duration::seconds(3)).unwrap(),
        stamp(midnight)
    );
}

#[test]
fn recheck_at_delivery_rejects_changed_settings_and_never_extends_deadline() {
    let db = db();
    let at = parse("2026-12-28 06:00:00").unwrap();
    let mut e = begin_manual_at(&db, false, None, false, None, at).unwrap();
    e.draft_phase = DraftPhase::FormEntered;
    e.draft_route_id = Some("route".into());
    e.route = Some("目录 / 测试航线".into());
    let end = claim_submission(&db, &mut e, at).unwrap().unwrap();
    let job = serde_json::json!({"eventId":e.id,"name":e.name,"routeId":"route","route":"测试航线","folderPath":[{"id":"folder","name":"目录"}],"expiresAt":end,"submit":true});
    for key in ["eventId", "routeId", "route", "folderPath", "name"] {
        let mut changed = job.clone();
        changed[key] = serde_json::json!("changed");
        assert!(authorize_dispatch(&db, &changed, at).is_err());
    }
    let original = crate::settings::read(&db).unwrap();
    morning_restriction(&db);
    let restricted = crate::settings::read(&db).unwrap();
    assert!(authorize_dispatch(&db, &job, at)
        .unwrap_err()
        .contains("禁飞"));
    crate::settings::save_and_reconcile(&db, &original, at).unwrap();
    assert_eq!(
        authorize_dispatch(&db, &job, at + Duration::seconds(35)).unwrap(),
        end
    );
    assert!(
        crate::settings::save_and_reconcile(&db, &restricted, at + Duration::seconds(40)).is_err()
    );
    assert!(authorize_dispatch(&db, &job, at + Duration::seconds(100)).is_err());
    crate::settings::save_and_reconcile(&db, &restricted, at + Duration::seconds(100)).unwrap();
}

#[test]
fn stale_and_future_monitoring_rows_do_not_lock_manual_requests_across_hours() {
    let db = db();
    let at = parse("2026-12-28 15:00:00").unwrap();
    reading(&db, "2026-12-28 11:00:00", Some(0.2));
    reading_pm25(&db, "2026-12-28 17:00:00", Some(80.));
    let begin = |t| begin_manual_at(&db, false, None, false, None, t);
    let mut event = begin(at).unwrap();
    assert_eq!(event.source_hour.as_deref(), Some("2026-12-28 15:00:00"));
    event.status = "completed".into();
    save(&db, &event).unwrap();
    assert!(begin(at).is_err());
    assert_eq!(
        begin(at + Duration::hours(1))
            .unwrap()
            .source_hour
            .as_deref(),
        Some("2026-12-28 16:00:00")
    );
}

#[test]
fn manual_weather_block_does_not_consume_next_observation() {
    let mut db = db();
    let at = parse("2026-12-28 15:00:00").unwrap();
    reading(&db, "2026-12-28 14:00:00", Some(0.2));
    let mut e = begin_manual_at(&db, false, None, false, None, at + Duration::minutes(10)).unwrap();
    assert!(claim_submission(&db, &mut e, at + Duration::minutes(11))
        .unwrap()
        .is_some());
    apply_submission_result(
        &db,
        &e.id,
        &e.name,
        Err("司空平台天气阻飞：风速；未继续执行".into()),
    )
    .unwrap();
    let h = "2026-12-28 15:00:00";
    reading(&db, h, Some(2.));
    let next = observe(&mut db, at + Duration::minutes(20), true)
        .unwrap()
        .unwrap();
    assert_eq!(next.source_hour.as_deref(), Some(h));
}

#[test]
fn unknown_cancellation_wording_and_refused_dispatch_keep_the_draft_reserved() {
    for refused in [false, true] {
        let db = db();
        let mut e = begin_manual(&db, false).unwrap();
        assert!(claim_submission(&db, &mut e, now()).unwrap().is_some());
        let receipt = if refused {
            Ok(
                serde_json::json!({"status":"not_dispatched","eventId":e.id,"submitted":false,"detail":"未派发"}),
            )
        } else {
            Err("司空平台要求人工确认：是否取消任务？；未继续执行".into())
        };
        apply_submission_result(&db, &e.id, &e.name, receipt).unwrap();
        let saved = current(&db).unwrap().unwrap();
        assert_eq!(
            saved.status,
            if refused {
                "review_pending"
            } else {
                "uncertain"
            }
        );
        assert!(saved.error.is_some() && trackable(&saved));
        assert!(begin_manual(&db, false).is_err());
    }
}

#[test]
fn superseded_potassium_cannot_mask_or_rename_late_pm25() {
    for together in [true, false] {
        let mut db = db();
        let hour = "2026-12-28 14:00:00";
        let at = parse("2026-12-28 15:00:00").unwrap();
        reading(&db, hour, Some(3.));
        reading(&db, "2026-12-28 15:00:00", Some(0.1));
        if !together {
            assert!(observe(&mut db, at, true).unwrap().is_none());
        }
        db.execute(
            "UPDATE hourly_observations SET pm25=70 WHERE observed_at=?",
            [hour],
        )
        .unwrap();
        let event = observe(&mut db, at, true).unwrap().unwrap();
        assert_eq!(event.name, "PM2.5超标巡查-20261228-14");
        assert_eq!(event.potassium, None);
        assert_eq!(event.pm25, Some(70.));
        assert!(claim_due(&db, event.launch_at.unwrap(), 0)
            .unwrap()
            .is_some());
    }
}

#[test]
fn exact_expiry_cannot_claim_a_click_and_pausing_cancels_unsubmitted_automation() {
    for pause in [false, true] {
        let mut db = db();
        let h = "2026-12-28 10:00:00";
        let t = parse(h).unwrap();
        reading(&db, h, Some(2.));
        let e = observe(&mut db, t, true).unwrap().unwrap();
        let mut pending = claim_due(&db, e.launch_at.unwrap(), 0).unwrap().unwrap();
        let check = if pause {
            put(&db, "enabled", "false").unwrap();
            t + Duration::minutes(6)
        } else {
            t + Duration::hours(3)
        };
        assert!(claim_submission(&db, &mut pending, check)
            .unwrap()
            .is_none());
        assert!(!submitted_for_hour(&db, h).unwrap());
        assert_eq!(current(&db).unwrap().unwrap().status, "canceled");
    }
}

#[test]
fn pre_click_receipt_requires_the_original_event_and_plan_and_never_refunds_the_hour() {
    for mismatch in ["none", "name", "eventId", "submitted"] {
        let db = db();
        let mut e = begin_manual(&db, false).unwrap();
        let deadline = claim_submission(&db, &mut e, now()).unwrap().unwrap();
        put(&db, "flight_click_until", &deadline.to_string()).unwrap();
        let mut result = serde_json::json!({"status":"not_clicked","eventId":e.id,"name":e.name,"submitted":false,"detail":"期限已过"});
        if mismatch != "none" {
            result[mismatch] = serde_json::json!(true);
        }
        apply_submission_result(&db, &e.id, &e.name, Ok(result)).unwrap();
        let saved = current(&db).unwrap().unwrap();
        if mismatch == "none" {
            assert_eq!(saved.status, "review_pending");
            assert_eq!(saved.draft_phase, DraftPhase::ReviewRequired);
            assert_eq!(
                setting(&db, "flight_click_until").unwrap().as_deref(),
                Some("0")
            );
        } else {
            assert_eq!(saved.status, "uncertain");
            assert_eq!(
                setting(&db, "flight_click_until").unwrap().unwrap(),
                deadline.to_string()
            );
        }
        assert!(trackable(&saved));
        assert!(submitted_for_hour(&db, submission_hour(&saved).unwrap()).unwrap());
    }
}

#[test]
fn preflight_handoff_rechecks_pause_and_expiration_even_without_contention() {
    for paused in [true, false] {
        let mut db = db();
        let h = "2026-12-28 10:00:00";
        let t = parse(h).unwrap();
        reading(&db, h, Some(2.));
        let e = observe(&mut db, t, true).unwrap().unwrap();
        let e = claim_due(&db, e.launch_at.unwrap(), 0).unwrap().unwrap();
        let check = if paused {
            put(&db, "enabled", "false").unwrap();
            t + Duration::minutes(6)
        } else {
            t + Duration::hours(3) + Duration::milliseconds(1)
        };
        assert!(authorize_preflight(&db, &e.id, check, false, true).is_err());
        let stopped = current(&db).unwrap().unwrap();
        assert_eq!(stopped.status, "canceled");
        assert_eq!(stopped.draft_phase, DraftPhase::New);
        assert!(!submitted_for_hour(&db, h).unwrap());
    }
}

#[test]
fn a_new_normal_hour_during_workspace_contention_blocks_a_queued_submission() {
    let mut db = db();
    let h = "2026-12-28 10:00:00";
    let t = parse(h).unwrap();
    reading(&db, h, Some(2.));
    let e = observe(&mut db, t, true).unwrap().unwrap();
    let mut e = claim_due(&db, e.launch_at.unwrap(), 0).unwrap().unwrap();
    e.draft_phase = DraftPhase::FormEntered;
    e.draft_route_id = Some("route".into());
    e.route = Some("目录 / 测试航线".into());
    save(&db, &e).unwrap();
    let at = t + Duration::hours(1);
    let end = claim_submission(&db, &mut e, at - Duration::seconds(10))
        .unwrap()
        .unwrap();
    let job = serde_json::json!({"eventId":e.id,"name":e.name,"routeId":"route","route":"测试航线","folderPath":[{"id":"folder","name":"目录"}],"expiresAt":end,"submit":true,"queuedForWorkspace":true});
    reading(&db, "2026-12-28 11:00:00", Some(0.1));
    assert!(authorize_dispatch(&db, &job, at).is_err());
    assert!(setting(&db, "flight_click_until").unwrap().is_none());
    assert!(submitted_for_hour(&db, h).unwrap());
}

fn pending_draft(db: &mut Connection, hour: &str) -> Event {
    reading(db, hour, Some(2.0));
    let mut event = observe(db, parse(hour).unwrap(), true).unwrap().unwrap();
    require_draft_review(&mut event, "无法确认原事件是否已打开草稿".into());
    save(db, &event).unwrap();
    event
}

#[test]
fn unattended_month_recovers_expired_drafts_without_replaying_or_losing_waiting_hours() {
    let mut db = db();
    let start = parse("2026-12-30 11:00:00").unwrap();
    let mut event = pending_draft(&mut db, "2026-12-30 11:00:00");
    for day in 1..=31 {
        let time = start + Duration::days(day) + Duration::hours(3);
        let hour = time.format("%Y-%m-%d %H:00:00").to_string();
        let at = time + Duration::minutes(97);
        reading_pm25(&db, &hour, Some(80.0));
        assert!(observe(&mut db, at, true).unwrap().is_none());
        assert_eq!(
            setting(&db, "flight_waiting_hour").unwrap(),
            Some(hour.clone())
        );
        assert!(!draft_recovery::record_absence(&db, &event, at).unwrap());
        recover(&db).unwrap();
        assert!(draft_recovery::record_absence(&db, &event, at + Duration::minutes(2)).unwrap());
        assert!(draft_workspace_releasable(&db, &event.id).unwrap());
        let archive: Event = serde_json::from_str(
            &setting(&db, &format!("flight_history:{}", event.id))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(archive.status, "review_pending");
        assert!(archive.resolved_at.is_some());
        assert!(archive
            .error
            .unwrap()
            .contains("无法确认原事件是否已打开草稿"));
        assert!(auto_handled_for_hour(&db, &event.observed_at).unwrap());
        let resumed = at + Duration::minutes(2);
        let mut next = observe(&mut db, resumed, true).unwrap().unwrap();
        assert_eq!(next.status, "countdown");
        assert_eq!(next.source_hour.as_ref(), Some(&hour));
        assert!(next.name.starts_with("PM2.5超标巡查-"));
        assert!(!draft_recovery::record_absence(&db, &event, resumed).unwrap());
        assert!(observe(&mut db, resumed, true).unwrap().is_none());
        assert!(!submitted_for_hour(&db, &hour).unwrap());
        require_draft_review(&mut next, event.error.clone().unwrap());
        save(&db, &next).unwrap();
        event = next;
    }
}

#[test]
fn absence_requires_two_recent_complete_checks_and_a_current_unclaimed_automatic_event() {
    let mut db = db();
    let hour = "2026-12-30 11:00:00";
    let event = pending_draft(&mut db, hour);
    let at = parse(hour).unwrap() + Duration::hours(3);
    let check = |t| draft_recovery::record_absence(&db, &event, t).unwrap();
    assert!(!check(at - Duration::seconds(1)));
    assert!(current(&db).unwrap().unwrap().draft_absent_at.is_none());
    assert!(!check(at));
    assert!(!check(at + Duration::seconds(59)));
    assert!(!check(at + Duration::minutes(11)));
    record_check_error(&db, &event.id, &event.name, "网络中断").unwrap();
    assert!(!check(at + Duration::minutes(13)));
    handle_unmatched_status(&db, &event.id, &event.name).unwrap();
    assert!(!check(at + Duration::minutes(15)));
    put(&db, &format!("flight_submission:{hour}"), &event.id).unwrap();
    assert!(!check(at + Duration::minutes(17)));
    assert_eq!(current(&db).unwrap().unwrap().id, event.id);
}

#[test]
fn absence_cannot_override_a_platform_receipt_or_a_non_automatic_draft() {
    let mut db = db();
    let hour = "2026-12-30 11:00:00";
    let event = pending_draft(&mut db, hour);
    let at = parse(hour).unwrap() + Duration::hours(4);
    for status in [
        "submitting",
        "uncertain",
        "submitted",
        "flying",
        "paused",
        "flight_error",
        "ready",
    ] {
        let mut other = event.clone();
        other.status = status.into();
        assert!(!draft_recovery::eligible(&db, &other, at).unwrap());
    }
    for source in ["manual", "preview"] {
        let mut other = event.clone();
        other.source = source.into();
        assert!(!draft_recovery::eligible(&db, &other, at).unwrap());
    }
    let data = serde_json::json!({"eventId":event.id,"url":PLAN_URL,"name":event.name,"status":null,
        "checkedBothLists":true,"noSubmissionClaim":true,"planAbsent":true});
    assert!(draft_recovery::verified_absence(&data, &event));
    for key in [
        "submitted",
        "clicked",
        "attemptedAt",
        "clickedAt",
        "conflict",
    ] {
        let mut conflict = data.clone();
        conflict[key] = serde_json::json!(true);
        assert!(!draft_recovery::verified_absence(&conflict, &event));
    }
    for key in [
        "eventId",
        "url",
        "name",
        "status",
        "checkedBothLists",
        "noSubmissionClaim",
        "planAbsent",
    ] {
        let mut invalid = data.clone();
        invalid.as_object_mut().unwrap().remove(key);
        assert!(!draft_recovery::verified_absence(&invalid, &event));
    }
    assert!(!draft_recovery::record_absence(&db, &event, at).unwrap());
    apply_observation(&db, &event.id, &event.name, "待执行").unwrap();
    assert!(!draft_recovery::record_absence(&db, &event, at + Duration::minutes(2)).unwrap());
    assert_eq!(current(&db).unwrap().unwrap().status, "submitted");
}

#[test]
fn lost_receipt_restarts_reconcile_and_resume_only_the_fresh_waiting_hour() {
    for outcome in ["执行成功", "执行失败", "执行终止", "部分执行", "已取消"] {
        for pm in [true, false] {
            let mut db = db();
            let h = "2025-10-20 11:00:00";
            let next = "2025-10-20 12:00:00";
            let at = parse(h).unwrap();
            reading(&db, h, Some(2.));
            let first = observe(&mut db, at, true).unwrap().unwrap();
            let mut e = claim_due(&db, first.launch_at.unwrap(), 0)
                .unwrap()
                .unwrap();
            let submitted = at + Duration::minutes(6);
            claim_submission(&db, &mut e, submitted).unwrap().unwrap();
            recover(&db).unwrap();
            let e = current(&db).unwrap().unwrap();
            assert_eq!(e.status, "uncertain");
            assert_eq!(submission_recovery::age(&e, stamp(submitted) + 3000), 3000);
            if pm {
                reading_pm25(&db, next, Some(83.));
            } else {
                reading(&db, next, Some(2.));
            }
            let later = parse(next).unwrap();
            assert!(observe(&mut db, later, true).unwrap().is_none());
            assert_eq!(
                setting(&db, "flight_waiting_hour").unwrap().as_deref(),
                Some(next)
            );
            if outcome == "已取消" {
                apply_observation(&db, &e.id, &e.name, outcome).unwrap();
            } else {
                let success = outcome == "执行成功";
                let data = serde_json::json!({"eventId":e.id,"url":PLAN_URL,"name":e.name,"status":null,"conflict":false,
                    "endedTask":{"taskId":uuid::Uuid::new_v4().to_string(),"plannedStartTime":stamp(submitted),
                        "actualTimeMissing":!success,"mission":{"missionId":0,"missionName":e.name,
                            "startTime":if success {stamp(submitted)} else {0}, "endTime":if success {stamp(submitted)+600000} else {0}},
                        "status":outcome,"mediaReady":false}});
                submission_recovery::verify(&db, e.clone(), &data).unwrap();
            }
            recover(&db).unwrap();
            assert!(current(&db).unwrap().is_none());
            let archived: Event = serde_json::from_str(
                &setting(&db, &format!("flight_history:{}", e.id))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                archived.status,
                match outcome {
                    "执行成功" => "completed",
                    "已取消" => "canceled",
                    _ => "flight_error",
                }
            );
            let replacement = observe(&mut db, later, true).unwrap().unwrap();
            assert_eq!(replacement.source_hour.as_deref(), Some(next));
            assert_eq!(replacement.name.starts_with("PM2.5"), pm);
            assert_ne!(replacement.id, e.id);
            assert!(submitted_for_hour(&db, h).unwrap());
            assert!(!submitted_for_hour(&db, next).unwrap());
            assert!(observe(&mut db, later, true).unwrap().is_none());
        }
    }
}

#[test]
fn queued_exceedance_rechecks_the_stopped_form_before_three_hours_without_replay() {
    let mut db = db();
    let old = "2026-12-31 18:00:00";
    let new = "2026-12-31 19:00:00";
    let at = parse(new).unwrap() + Duration::minutes(5);
    reading_pm25(&db, old, Some(80.));
    let mut event = observe(&mut db, parse(old).unwrap(), true)
        .unwrap()
        .unwrap();
    event.status = "preparing".into();
    event.draft_phase = DraftPhase::FormEntered;
    event.workspace_delayed = true;
    save(&db, &event).unwrap();
    reading_pm25(&db, new, Some(85.));
    assert!(observe(&mut db, at, true).unwrap().is_none());
    assert!(claim_submission(&db, &mut event, at).unwrap().is_none());
    assert_eq!(event.draft_phase, DraftPhase::ReviewRequired);
    assert!(draft_recovery::eligible(&db, &event, at).unwrap());
    assert!(!draft_recovery::record_absence(&db, &event, at).unwrap());
    assert!(!draft_recovery::record_absence(&db, &event, at + Duration::seconds(59)).unwrap());
    assert!(!draft_workspace_releasable(&db, &event.id).unwrap());
    recover(&db).unwrap();
    let resumed = at + Duration::minutes(2);
    assert!(draft_recovery::record_absence(&db, &event, resumed).unwrap());
    assert!(draft_workspace_releasable(&db, &event.id).unwrap());
    assert!(auto_handled_for_hour(&db, old).unwrap());
    let next = observe(&mut db, resumed, true).unwrap().unwrap();
    assert_eq!(next.source_hour.as_deref(), Some(new));
    assert_eq!(next.status, "countdown");
    assert_eq!(next.launch_at, Some(stamp(resumed + Duration::minutes(5))));
    assert!(!submitted_for_hour(&db, old).unwrap());
    assert!(!submitted_for_hour(&db, new).unwrap());
    assert!(observe(&mut db, resumed, true).unwrap().is_none());
}

#[test]
fn early_review_rechecks_the_waiting_signal_and_ownership_before_archiving() {
    for scenario in [
        "corrected",
        "paused",
        "stale queue",
        "newer",
        "restricted",
        "claim",
        "handled",
        "owner",
        "confirmed",
        "submitted",
        "active",
    ] {
        let mut db = db();
        let old = "2026-12-31 18:00:00";
        let new = "2026-12-31 19:00:00";
        let mut event = pending_draft(&mut db, old);
        let at = parse(new).unwrap() + Duration::minutes(59);
        reading_pm25(&db, new, Some(82.));
        assert!(!draft_recovery::eligible(&db, &event, at).unwrap());
        assert!(observe(&mut db, at, true).unwrap().is_none());
        assert!(draft_recovery::eligible(&db, &event, at).unwrap());
        assert!(!draft_recovery::record_absence(&db, &event, at).unwrap());
        match scenario {
            "corrected" => reading_pm25(&db, new, Some(25.)),
            "paused" => put(&db, "enabled", "false").unwrap(),
            "stale queue" => put(&db, "flight_waiting_hour", old).unwrap(),
            "newer" => reading(&db, "2026-12-31 20:00:00", Some(2.)),
            "restricted" => {
                let mut settings = crate::settings::read(&db).unwrap();
                settings.no_fly_periods.push(crate::settings::NoFlyPeriod {
                    start: "20:00".into(),
                    end: "21:00".into(),
                });
                crate::settings::save_and_reconcile(&db, &settings, at).unwrap();
            }
            "claim" => put(&db, &format!("flight_submission:{old}"), &event.id).unwrap(),
            "handled" => put(&db, &format!("flight_handled:{new}"), "other").unwrap(),
            "owner" => put(&db, &format!("flight_handled:{old}"), "other").unwrap(),
            "confirmed" => {
                event.manual_confirmation = Some(true);
                save(&db, &event).unwrap();
            }
            "submitted" => apply_observation(&db, &event.id, &event.name, "待执行").unwrap(),
            "active" => apply_observation(&db, &event.id, &event.name, "执行中").unwrap(),
            _ => unreachable!(),
        }
        assert!(
            !draft_recovery::record_absence(&db, &event, at + Duration::minutes(2)).unwrap(),
            "{scenario}"
        );
        assert_eq!(current(&db).unwrap().unwrap().id, event.id, "{scenario}");
    }
}

#[test]
fn only_explicit_stops_allow_reconciliation_and_the_hour_stays_consumed() {
    for kind in [
        "not_dispatched",
        "not_clicked",
        "timeout",
        "conflict",
        "wrong owner",
        "click pending",
    ] {
        let mut db = db();
        let old = "2026-12-31 18:00:00";
        let new = "2026-12-31 19:00:00";
        let at = parse(new).unwrap() + Duration::minutes(5);
        reading_pm25(&db, old, Some(80.));
        let mut event = observe(&mut db, parse(old).unwrap(), true)
            .unwrap()
            .unwrap();
        event.status = "preparing".into();
        event.draft_phase = DraftPhase::FormEntered;
        save(&db, &event).unwrap();
        assert!(
            claim_submission(&db, &mut event, parse(old).unwrap() + Duration::minutes(6))
                .unwrap()
                .is_some()
        );
        let mut receipt =
            serde_json::json!({"eventId":event.id,"status":"not_dispatched","submitted":false});
        if kind == "not_clicked" || kind == "conflict" {
            receipt["name"] = serde_json::json!(event.name);
            receipt["status"] = serde_json::json!("not_clicked");
        }
        if kind == "conflict" {
            receipt["clickedAt"] = serde_json::json!(stamp(at));
        }
        let result = if kind == "timeout" {
            Err("not_clicked".into())
        } else {
            Ok(receipt)
        };
        apply_submission_result(&db, &event.id, &event.name, result).unwrap();
        if kind == "wrong owner" {
            put(&db, &format!("flight_submission:{old}"), "other").unwrap();
        }
        if kind == "click pending" {
            put(&db, "flight_click_until", "123").unwrap();
        }
        reading_pm25(&db, new, Some(90.));
        assert!(observe(&mut db, at, true).unwrap().is_none());
        let saved = current(&db).unwrap().unwrap();
        let safe = matches!(kind, "not_dispatched" | "not_clicked");
        assert_eq!(
            draft_recovery::eligible(&db, &saved, at).unwrap(),
            safe,
            "{kind}"
        );
        assert!(!draft_recovery::record_absence(&db, &saved, at).unwrap());
        recover(&db).unwrap();
        let later = at + Duration::minutes(2);
        assert_eq!(
            draft_recovery::record_absence(&db, &saved, later).unwrap(),
            safe,
            "{kind}"
        );
        assert!(submitted_for_hour(&db, old).unwrap());
        assert_eq!(observe(&mut db, later, true).unwrap().is_some(), safe);
        assert!(!submitted_for_hour(&db, new).unwrap());
    }
}

#[test]
fn restoring_flight_hub_evaluates_only_the_current_signal_once() {
    for scenario in ["newer", "normal", "expired", "paused", "blocked"] {
        let mut db = db();
        let old = "2026-12-31 18:00:00";
        let new = "2026-12-31 19:00:00";
        let mut at = parse(new).unwrap() + Duration::minutes(10);
        let pending = AtomicBool::new(true);
        reading_pm25(&db, old, Some(80.));
        if scenario == "blocked" {
            pending_draft(&mut db, old);
        }
        reading_pm25(&db, new, Some(if scenario == "normal" { 10. } else { 90. }));
        if scenario == "expired" {
            at += Duration::hours(3);
        }
        if scenario == "paused" {
            put(&db, "enabled", "false").unwrap();
        }
        evaluate_pending(&mut db, &pending, at).unwrap();
        assert!(!pending.load(Ordering::Relaxed));
        let current_event = current(&db).unwrap();
        if scenario == "newer" {
            let event = current_event.unwrap();
            assert_eq!(event.status, "countdown");
            assert_eq!(event.source_hour.as_deref(), Some(new));
            evaluate_pending(&mut db, &pending, at).unwrap();
            assert_eq!(current(&db).unwrap().unwrap().id, event.id);
        } else if scenario == "blocked" {
            assert_eq!(current_event.unwrap().status, "review_pending");
            assert_eq!(
                setting(&db, "flight_waiting_hour").unwrap().as_deref(),
                Some(new)
            );
        } else {
            assert!(current_event.is_none(), "{scenario}");
        }
        assert!(!submitted_for_hour(&db, new).unwrap());
    }
}
