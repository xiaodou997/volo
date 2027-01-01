//! Run the dispatcher and journal under a controlled clock. Channels stand
//! in for the external workflows; wall time does not determine success.
use super::*;
use crate::ai::automation::storage::{
    cancel_pending, list_attempts, list_for_editor, request_stop,
};
use crate::ai::automation::AutomationRetryPolicy;
use std::collections::{BTreeSet, HashMap};

const HOURS: u32 = 24;
const SLOW: [&str; 3] = ["hold-a", "hold-b", "hold-c"];

// Occurrence ID → (plan, original minute, retry delay, terminal state).
type Expected = HashMap<String, (String, u32, u32, &'static str)>;

// Use the same paginated projection as the automation panel, not a
// second SQL query that could mask missing or mislabelled history.
fn history_page(dir: &Path, owner: Option<&str>, cursor: Option<&str>) -> serde_json::Value {
    let page = list_attempts(dir, owner, cursor, false).unwrap();
    serde_json::to_value(page).unwrap()
}

#[tokio::test]
async fn sustained_pressure_keeps_one_lane_live_and_history_exact() {
    use AttemptOutcome::*;

    let dir = std::env::temp_dir().join(format!("volo-soak-{}", uuid::Uuid::new_v4()));
    for id in SLOW {
        save(&dir, id, 15);
    }
    // The one remaining worker must drain these in order, each hour.
    let peers = [
        ("done", Completed, "completed"),
        ("effect", FailedNoReplay, "failed"),
        ("later", Failed, "failed"),
        ("retry", Failed, "failed"),
        ("stop", Stopped, "cancelled"),
        ("unknown", Indeterminate, "indeterminate"),
    ];
    for (id, _, _) in peers {
        let job = WorkflowAutomation {
            id: id.into(),
            workflow_id: "fixture".into(),
            enabled: true,
            trigger: AutomationTrigger::Interval { every_minutes: 60 },
            retry_policy: Some(AutomationRetryPolicy {
                max_retries: 1,
                backoff_minutes: if id == "later" { 10 } else { 1 },
            }),
        };
        save_automation(&dir, job, at(0)).unwrap();
    }
    let original = list_for_editor(&dir).unwrap();
    let minute = Arc::new(AtomicU32::new(15));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut pool = Dispatcher::default();
    scan(&mut pool, &dir, &minute, &tx).await;
    let mut expected = Expected::new();
    let held = collect_slow(&mut rx, &mut expected, 15).await;

    let retry = [("retry", Completed, "completed")];
    for hour in 1..=HOURS {
        let due = hour * 60;
        for (delay, calls) in [(0, &peers[..]), (1, &retry[..])] {
            let tick = due + delay;
            minute.store(tick, Ordering::SeqCst);
            scan(&mut pool, &dir, &minute, &tx).await;
            assert_eq!(pool.workers.len(), MAX_WORKERS);
            for &(id, result, state) in calls {
                let (job, done) = started(&mut rx).await;
                assert_eq!(job.automation.id, id, "minute {tick}");
                assert_eq!(job.scheduled_for, at(due));
                assert_eq!(job.retry_attempt, (delay == 1).then_some(1));
                if result == Stopped {
                    assert!(request_stop(&dir, id, &job.occurrence_id).unwrap());
                }
                assert!(expected
                    .insert(job.occurrence_id, (id.to_owned(), due, delay, state))
                    .is_none());
                done.send(result).unwrap();
            }
            // Don't advance the clock while the terminal write is in flight.
            tokio::select! {
                extra = rx.recv() => panic!("unexpected call at {tick}: {extra:?}"),
                result = timeout(WAIT, pool.workers.join_next()) => {
                    result.expect("peer lane blocked").expect("missing worker")
                        .expect("worker panic").expect("failed to commit");
                }
            }
        }
        // Alternate a user cancellation and a missed retry window.
        // Capture the original identity before the next scan replaces it.
        let page = history_page(&dir, Some("later"), None);
        let pending = &page["items"][0];
        assert_eq!(pending["status"], "pending");
        let id = pending["id"].as_str().unwrap();
        assert!(expected
            .insert(id.to_owned(), ("later".into(), due, 10, "cancelled"))
            .is_none());
        if hour % 2 == 0 {
            assert!(cancel_pending(&dir, "later", id).unwrap());
        }
    }
    // A busy scan must not silently advance a long-running plan. Check
    // before release so a lost catch-up fails here, not on a receive timeout.
    for plan in list_for_editor(&dir).unwrap() {
        if SLOW.contains(&plan.record.automation.id.as_str()) {
            assert_eq!(plan.record.parsed_next_run().unwrap(), Some(at(30)));
        }
    }
    for release in held {
        release.send(Completed).unwrap();
    }
    drain_pool(&mut pool).await;
    assert!(rx.try_recv().is_err());

    // Only one catch-up per slow plan, labelled with the FIRST missed
    // deadline. Don't assume any ordering across released workers.
    scan(&mut pool, &dir, &minute, &tx).await;
    for done in collect_slow(&mut rx, &mut expected, 30).await {
        done.send(Completed).unwrap();
    }
    drain_pool(&mut pool).await;
    assert!(rx.try_recv().is_err());
    let plans = list_for_editor(&dir).unwrap();
    assert_eq!(plans.len(), original.len());
    for (plan, before) in plans.iter().zip(original) {
        assert_eq!(plan.target(), before.target());
        let interval = if SLOW.contains(&plan.record.automation.id.as_str()) {
            15
        } else {
            60
        };
        assert_eq!(
            plan.record.parsed_next_run().unwrap(),
            Some(at(HOURS * 60 + interval))
        );
        assert!(plan.record.retry_state.is_none());
    }
    assert_eq!(
        expected.len(),
        2 * SLOW.len() + HOURS as usize * (peers.len() + 2)
    );
    check_history(&dir, expected);
    std::fs::remove_dir_all(dir).unwrap();
}

async fn collect_slow(
    rx: &mut mpsc::UnboundedReceiver<Started>,
    expected: &mut Expected,
    due: u32,
) -> Vec<oneshot::Sender<AttemptOutcome>> {
    let mut waiting = BTreeSet::from(SLOW);
    let mut held = vec![];
    for _ in SLOW {
        let (job, release) = started(rx).await;
        assert!(waiting.remove(job.automation.id.as_str()));
        assert_eq!(job.scheduled_for, at(due));
        assert_eq!(job.retry_attempt, None);
        assert!(expected
            .insert(job.occurrence_id, (job.automation.id, due, 0, "completed"))
            .is_none());
        held.push(release);
    }
    held
}

async fn drain_pool(pool: &mut Dispatcher) {
    while let Some(worker) = timeout(WAIT, pool.workers.join_next()).await.unwrap() {
        worker.unwrap().unwrap();
    }
}

fn check_history(dir: &Path, mut expected: Expected) {
    let time = |t| at(t).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut cursor = None;
    loop {
        let page = history_page(dir, None, cursor.as_deref());
        assert_eq!(page["hasUnknown"], true);
        let items = page["items"].as_array().unwrap();
        assert!(!items.is_empty());
        for row in items {
            let (owner, due, delay, state) = expected
                .remove(row["id"].as_str().unwrap())
                .expect("duplicate or unexpected attempt");
            assert_eq!(row["automationId"], owner);
            assert_eq!(row["scheduledFor"], time(due));
            assert_eq!(row["dueAt"], time(due + delay));
            assert_eq!(row["attempt"], u32::from(delay != 0));
            assert_eq!(row["status"], state);
            assert_eq!(
                row["stopRequested"].as_bool().unwrap_or(false),
                owner == "stop"
            );
        }
        cursor = page["nextBefore"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert!(expected.is_empty());
}
