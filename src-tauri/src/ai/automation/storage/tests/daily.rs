//! Device-local daily schedules. Never change the process time zone in a
//! parallel test. Use explicit offsets or a stored projection from another zone.
use super::*;
use chrono::FixedOffset;

fn daily() -> WorkflowAutomation {
    WorkflowAutomation {
        id: "daily".into(),
        workflow_id: "synthetic".into(),
        enabled: true,
        trigger: AutomationTrigger::Daily {
            hour: 9,
            minute: 30,
        },
        retry_policy: Some(AutomationRetryPolicy {
            max_retries: 1,
            backoff_minutes: 30,
        }),
    }
}

#[test]
fn daily_moves_either_way_but_never_back_to_a_committed_date() {
    let tokyo = FixedOffset::east_opt(9 * 3600).unwrap();
    let shanghai = FixedOffset::east_opt(8 * 3600).unwrap();
    let day = NaiveDate::from_ymd_opt(2027, 1, 2).unwrap();
    let start = day.and_hms_opt(0, 0, 0).unwrap().and_utc();
    let first = start + Duration::minutes(30);
    let later = first + Duration::hours(1);
    let mut r = AutomationRecord {
        automation: daily(),
        next_run_at: Some(format_time(first)),
        daily_slot: Some(DailySlot {
            date: day,
            after: start,
        }),
        retry_state: None,
    };
    r.resolve_deadline(&shanghai, &mut DailyGap::default())
        .unwrap();
    assert_eq!(r.parsed_next_run().unwrap(), Some(later));
    r.resolve_deadline(&tokyo, &mut DailyGap::default())
        .unwrap();
    assert_eq!(r.parsed_next_run().unwrap(), Some(first));

    // Once Tokyo's January 2 run was staged, Shanghai's January 2
    // time is still in the future but must not become another run.
    r.next_run_at = Some(format_time(first + Duration::days(1)));
    r.daily_slot = Some(DailySlot {
        date: day.succ_opt().unwrap(),
        after: first,
    });
    r.resolve_deadline(&shanghai, &mut DailyGap::default())
        .unwrap();
    assert_eq!(
        r.parsed_next_run().unwrap(),
        Some(later + Duration::days(1))
    );

    // A date-line crossing can map two civil dates to the same UTC
    // instant. UTC must also advance strictly, even on a different date.
    let west = FixedOffset::west_opt(10 * 3600).unwrap();
    let east = FixedOffset::east_opt(14 * 3600).unwrap();
    let previous = west
        .with_ymd_and_hms(2027, 1, 2, 9, 30, 0)
        .unwrap()
        .with_timezone(&Utc);
    r.daily_slot.as_mut().unwrap().after = previous;
    r.resolve_deadline(&east, &mut DailyGap::default()).unwrap();
    assert_eq!(
        r.parsed_next_run().unwrap(),
        Some(previous + Duration::days(1))
    );
}

fn local_due() -> DateTime<Utc> {
    Local
        .with_ymd_and_hms(2027, 1, 2, 9, 30, 0)
        .unwrap()
        .with_timezone(&Utc)
}

// Emulate a restart with the same civil slot projected an hour
// earlier/later. Leave generation, slot, and all attempt rows alone.
fn cached_in_other_zone(dir: &Path, cached: DateTime<Utc>) {
    let db = open_store(dir).unwrap();
    let (mut record, generation) = read_record(&db, "daily").unwrap().unwrap();
    assert!(record.daily_slot.is_some());
    record.next_run_at = Some(format_time(cached));
    put_record(&db, &record, &generation).unwrap();
}

#[test]
fn daily_editor_scan_and_save_follow_local_time_without_replay() {
    let due = local_due();
    let hour = Duration::hours(1);
    for shift in [-hour, hour] {
        let dir = test_dir();
        save_automation(&dir, daily(), due - hour * 2).unwrap();
        cached_in_other_zone(&dir, due + shift);
        let view = list_for_editor(&dir).unwrap().pop().unwrap();
        assert_eq!(view.record.parsed_next_run().unwrap(), Some(due));
        assert_eq!(scan_due(&dir, due - hour, 4).unwrap(), 0);
        assert_eq!(scan_due(&dir, due, 4).unwrap(), 1);
        let staged = pending(&open_store(&dir).unwrap(), due, 1)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(staged.scheduled_for, due);
        let next = advance_next_run(&daily().trigger, due, due).unwrap();
        cached_in_other_zone(&dir, next - hour);
        let saved = save_if_unchanged(&dir, daily(), Some(&view.target()), due).unwrap();
        assert_eq!(saved.revision, view.revision);
        assert_eq!(saved.record.parsed_next_run().unwrap(), Some(next));
        assert_eq!(start_next(&dir, || due).unwrap().unwrap(), staged);
        finish_attempt(&dir, &staged, AttemptOutcome::Completed, due).unwrap();
        assert_eq!(scan_due(&dir, due + hour, 4).unwrap(), 0);
        assert_eq!(scan_due(&dir, next - hour, 4).unwrap(), 0);
        assert_eq!(scan_due(&dir, next, 4).unwrap(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn daily_worker_checks_rebased_cutoff_before_scanner_without_rewriting_retry() {
    let due = local_due();
    let next = advance_next_run(&daily().trigger, due, due).unwrap();
    for expired in [false, true] {
        let dir = test_dir();
        save_automation(&dir, daily(), due - Duration::hours(2)).unwrap();
        scan_due(&dir, due, 4).unwrap();
        let job = start_next(&dir, || due).unwrap().unwrap();
        finish_attempt(&dir, &job, AttemptOutcome::FailedOn([7; 32]), due).unwrap();
        let retry = pending(&open_store(&dir).unwrap(), next, 1)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(retry.scheduled_for, due);
        assert_eq!(retry.retry_digest, Some(vec![7; 32]));
        if expired {
            cached_in_other_zone(&dir, next + Duration::hours(1));
            assert!(start_next(&dir, || next).unwrap().is_none());
            assert_eq!(scan_due(&dir, next, 4).unwrap(), 1);
            let normal = start_next(&dir, || next).unwrap().unwrap();
            assert_eq!((normal.scheduled_for, normal.retry_attempt), (next, None));
            assert_eq!(attempt_status(&dir, &retry), "cancelled");
        } else {
            cached_in_other_zone(&dir, next - Duration::hours(1));
            let now = next - Duration::minutes(30);
            assert_eq!(start_next(&dir, || now).unwrap().unwrap(), retry);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn legacy_daily_keeps_first_utc_deadline_then_acquires_a_slot() {
    let dir = test_dir();
    let due = local_due() - Duration::hours(1);
    let legacy = AutomationRecord {
        automation: daily(),
        next_run_at: Some(format_time(due)),
        daily_slot: None,
        retry_state: None,
    };
    let bytes = serde_json::to_vec(&legacy).unwrap();
    fs::write(dir.join(automation_file_name("daily").unwrap()), bytes).unwrap();
    assert_eq!(list_automations(&dir).unwrap(), vec![legacy]);
    assert_eq!(scan_due(&dir, due, 4).unwrap(), 1);
    assert_eq!(
        start_next(&dir, || due).unwrap().unwrap().scheduled_for,
        due
    );
    let r = list_automations(&dir).unwrap().pop().unwrap();
    assert_eq!(r.daily_slot.unwrap().after, due);
    assert_eq!(
        r.parsed_next_run().unwrap(),
        Some(advance_next_run(&daily().trigger, due, due).unwrap())
    );
    fs::remove_dir_all(dir).unwrap();
}
