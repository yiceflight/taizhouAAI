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
