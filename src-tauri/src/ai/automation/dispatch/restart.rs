//! Mixed journal recovery across real process exits, with a controlled UTC clock.
use super::*;
use crate::ai::automation::storage::{
    list_for_editor, recover_interrupted, save_if_unchanged, try_scheduler_lock,
};
use crate::ai::automation::{AutomationRetryPolicy, AutomationTrigger, WorkflowAutomation};
use chrono::{Duration, TimeZone};
use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use uuid::Uuid;

const CHILD: &str = "ai::automation::dispatch::restart::exit_with_mixed_journal";
const FIXTURE: &str = "VOLO_RESTART_FIXTURE_ID";

fn directory(id: Uuid) -> PathBuf {
    std::env::temp_dir().join(format!("volo-restart-{id}"))
}

#[test]
#[ignore = "only the isolated restart test child may exit"]
fn exit_with_mixed_journal() {
    let Ok(id) = std::env::var(FIXTURE) else {
        return;
    };
    assert!(std::env::args_os()
        .skip(1)
        .eq(["--exact", CHILD, "--ignored"]));
    let dir = directory(id.parse().unwrap());
    let due: DateTime<Utc> = fs::read_to_string(dir.join("due"))
        .unwrap()
        .parse()
        .unwrap();
    let _owner = try_scheduler_lock(&dir).unwrap();
    assert_eq!(recover_interrupted(&dir).unwrap(), 0);
    assert_eq!(scan_due(&dir, due, MAX_WORKERS).unwrap(), 4);

    // Equal deadlines are staged in ID order. Lose the receipt for a,
    // interrupt b before any effect, commit c's failure and queued retry.
    let claim = |id| {
        let (job, _gate) = admit_next(&dir, || due).unwrap().unwrap();
        assert_eq!(job.automation.id, id);
        assert_eq!(job.scheduled_for, due);
        assert_eq!(job.retry_attempt, None);
        job
    };
    fs::write(dir.join("effect"), claim("a").occurrence_id).unwrap();
    claim("b");
    finish_attempt(&dir, &claim("c"), AttemptOutcome::FailedOn([73; 32]), due).unwrap();
    // d, e, f have never been admitted. Don't release the lock via Drop.
    std::process::exit(81);
}

type Key = (String, DateTime<Utc>, u32);
type Journal = BTreeMap<Key, (String, String)>;

fn journal(dir: &Path) -> Journal {
    let db = rusqlite::Connection::open(dir.join("automations.sqlite3")).unwrap();
    let mut stmt = db
        .prepare("SELECT automation_id,planned,attempt,id,status FROM attempts")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    let mut entries = Journal::new();
    while let Some(row) = rows.next().unwrap() {
        let planned = row.get::<_, String>(1).unwrap().parse().unwrap();
        let key = (row.get(0).unwrap(), planned, row.get(2).unwrap());
        let value = (row.get(3).unwrap(), row.get(4).unwrap());
        assert!(entries.insert(key, value).is_none());
    }
    entries
}

// Drain all four slots before advancing time. No sleeps or assumptions
// about which worker wins. Observe calls independently of terminal rows.
async fn resume(dir: &Path, now: DateTime<Utc>) -> BTreeMap<Key, (String, DateTime<Utc>)> {
    let mut pool = Dispatcher::default();
    // At most six normal calls plus one retry. Fail fast on excess work.
    let (tx, rx) = std::sync::mpsc::sync_channel(7);
    for tick in 0..=4 {
        let at = now + Duration::seconds(tick * 15);
        let calls = tx.clone();
        pool.scan(
            dir,
            move || at,
            move |job, _gate| {
                let bound = job.automation.id == "c" && job.retry_attempt.is_some();
                assert_eq!(job.retry_digest, bound.then(|| vec![73; 32]));
                let result = match (job.automation.id.as_str(), job.retry_attempt) {
                    ("d", None) => AttemptOutcome::Failed,
                    ("e", _) => AttemptOutcome::FailedNoReplay,
                    ("f", _) => AttemptOutcome::Indeterminate,
                    _ => AttemptOutcome::Completed,
                };
                let key = (
                    job.automation.id,
                    job.scheduled_for,
                    job.retry_attempt.unwrap_or(0),
                );
                calls.try_send((key, (job.occurrence_id, at))).unwrap();
                std::future::ready(result)
            },
        )
        .await
        .unwrap();
        while let Some(worker) = pool.workers.join_next().await {
            worker.unwrap().unwrap();
        }
    }
    let mut calls = BTreeMap::new();
    for (key, call) in rx.try_iter() {
        assert!(calls.insert(key.clone(), call).is_none(), "replay: {key:?}");
    }
    calls
}

#[tokio::test]
async fn mixed_restarts_preserve_identity_and_do_not_replay_effects() {
    let fixture = Uuid::new_v4();
    let dir = directory(fixture);
    fs::create_dir(&dir).unwrap();
    let start = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
    let mut versions = Vec::new();
    for id in ["a", "b", "c", "d", "e", "f"] {
        let plan = WorkflowAutomation {
            id: id.into(),
            workflow_id: "fixture".into(),
            enabled: true,
            trigger: AutomationTrigger::Interval { every_minutes: 15 },
            retry_policy: Some(AutomationRetryPolicy {
                max_retries: 2,
                backoff_minutes: 1,
            }),
        };
        versions.push(save_if_unchanged(&dir, plan, None, start).unwrap().target());
    }

    let mut due = start + Duration::minutes(15);
    let mut history = Journal::new();
    for gap in [0, 5, 15, 45, 720] {
        fs::write(dir.join("due"), due.to_rfc3339()).unwrap();
        let exit = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD, "--ignored"])
            .env(FIXTURE, fixture.to_string())
            .status()
            .unwrap();
        assert_eq!(exit.code(), Some(81));
        let owner = try_scheduler_lock(&dir).unwrap();
        let staged = journal(&dir);
        assert_eq!(staged.len(), history.len() + 7);
        let original = |id: &str, attempt| (id.to_owned(), due, attempt);
        for (id, state) in [
            ("a", "running"),
            ("b", "running"),
            ("c", "failed"),
            ("d", "pending"),
            ("e", "pending"),
            ("f", "pending"),
        ] {
            assert_eq!(staged[&original(id, 0)].1, state);
        }
        assert_eq!(staged[&original("c", 1)].1, "pending");
        assert_eq!(
            staged[&original("a", 0)].0,
            fs::read_to_string(dir.join("effect")).unwrap()
        );
        assert_eq!(recover_interrupted(&dir).unwrap(), 2);
        let now = due + Duration::minutes(gap);
        let mut calls = tokio::time::timeout(std::time::Duration::from_secs(60), resume(&dir, now))
            .await
            .expect("recovered dispatcher did not drain");
        let after = journal(&dir);

        // Enumerate the expected result without asking the scheduler to
        // compute deadlines. Compare both durable IDs and exact call times.
        let mut check = |key: Key, status: &str, called: Option<DateTime<Utc>>| {
            let (id, actual) = after
                .get(&key)
                .unwrap_or_else(|| panic!("missing after gap {gap}: {key:?}"));
            assert_eq!(actual, status, "gap {gap}: {key:?}");
            if let Some((before, _)) = staged.get(&key) {
                assert_eq!(id, before, "replaced after gap {gap}: {key:?}");
            }
            assert_eq!(
                calls.remove(&key),
                called.map(|at| (id.clone(), at)),
                "gap {gap}: {key:?}"
            );
            assert!(history.insert(key, (id.clone(), status.into())).is_none());
        };
        check(original("a", 0), "indeterminate", None);
        check(original("b", 0), "indeterminate", None);
        check(original("c", 0), "failed", None);
        if gap < 15 {
            check(
                original("c", 1),
                "completed",
                Some(now.max(due + Duration::minutes(1))),
            );
        } else {
            check(original("c", 1), "cancelled", None);
            for id in ["a", "b", "c"] {
                check(
                    (id.into(), due + Duration::minutes(15), 0),
                    "completed",
                    Some(now),
                );
            }
        }
        check(original("d", 0), "failed", Some(now));
        check(
            original("d", 1),
            "completed",
            Some(now + Duration::minutes(1)),
        );
        check(original("e", 0), "failed", Some(now));
        check(original("f", 0), "indeterminate", Some(now));
        assert!(calls.is_empty(), "unexpected calls: {calls:?}");
        assert_eq!(history, after);
        due += Duration::minutes((gap / 15 + 1) * 15);
        let plans = list_for_editor(&dir).unwrap();
        assert_eq!(plans.len(), versions.len());
        for (plan, version) in plans.iter().zip(&versions) {
            assert_eq!(&plan.target(), version);
            assert_eq!(plan.record.parsed_next_run().unwrap(), Some(due));
            assert!(plan.record.retry_state.is_none());
        }
        owner.unlock().unwrap();
    }
    fs::remove_dir_all(dir).unwrap();
}
