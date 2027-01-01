//! The scan stages work even when every worker is busy. Each worker pulls
//! one durable attempt at a time; there is no second unbounded memory queue.
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use tokio::task::JoinSet;

use super::storage::{
    admit_next, finish_attempt, reconcile_abandoned, scan_due, AttemptOutcome, DueAutomation,
    StopGate,
};
use crate::error::{Result, VoloError};

pub(super) const MAX_WORKERS: usize = 4;

// SQLite's busy timeout and filesystem sync must not stall a Tokio executor.
pub(super) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| VoloError::Other(format!("automation storage task failed: {e}")))?
}

#[derive(Default)]
pub(super) struct Dispatcher {
    workers: JoinSet<Result<()>>,
    abandoned: Arc<Mutex<Vec<String>>>,
}

// A worker exits on its first failed write. Its slot can leave at most one
// ID for the scanner. Never do I/O in Drop or retain a workflow payload.
struct Receipt {
    id: Option<String>,
    abandoned: Arc<Mutex<Vec<String>>>,
}

impl Drop for Receipt {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.abandoned.lock().unwrap().push(id);
        }
    }
}

impl Dispatcher {
    // Only the scanner removes IDs. Keep the original prefix until
    // commit has been acknowledged: a worker may append during the
    // write, and a cancelled scan may lose the blocking task's reply.
    async fn reconcile(&mut self, dir: &Path) {
        let ids = self.abandoned.lock().unwrap().clone();
        let count = ids.len();
        if count == 0 {
            return;
        }
        let path = dir.to_owned();
        match blocking(move || reconcile_abandoned(&path, &ids)).await {
            Ok(changed) => {
                self.abandoned.lock().unwrap().drain(..count);
                tracing::warn!(changed, "reconciled interrupted automation workers");
            }
            Err(e) => tracing::warn!("automation reconciliation deferred: {e}"),
        }
    }

    pub(super) async fn scan<C, F, Fut>(&mut self, dir: &Path, clock: C, execute: F) -> Result<()>
    where
        C: Fn() -> DateTime<Utc> + Clone + Send + 'static,
        F: Fn(DueAutomation, StopGate) -> Fut + Clone + Send + 'static,
        Fut: Future<Output = AttemptOutcome> + Send + 'static,
    {
        // Reap finished workers only. A slow workflow cannot hold up scans
        // or occupy more than its own slot. A panic is never a retry signal.
        while let Some(result) = self.workers.try_join_next() {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("automation worker stopped: {e}"),
                Err(e) => tracing::warn!("automation worker interrupted: {e}"),
            }
        }
        self.reconcile(dir).await;
        let path = dir.to_owned();
        let now = clock.clone();
        let demand = blocking(move || scan_due(&path, now(), MAX_WORKERS)).await?;
        // Keep unresolved IDs charged against capacity if repair fails.
        // Other slots can still run. A just-finished worker can be counted
        // twice until reaped; temporarily under-admit rather than overbook.
        let occupied = self.workers.len() + self.abandoned.lock().unwrap().len();
        for _ in 0..demand.min(MAX_WORKERS.saturating_sub(occupied)) {
            self.workers.spawn(drain(
                dir.to_owned(),
                clock.clone(),
                execute.clone(),
                Arc::clone(&self.abandoned),
            ));
        }
        Ok(())
    }
}

async fn drain<C, F, Fut>(
    dir: PathBuf,
    clock: C,
    execute: F,
    abandoned: Arc<Mutex<Vec<String>>>,
) -> Result<()>
where
    C: Fn() -> DateTime<Utc> + Clone + Send + 'static,
    F: Fn(DueAutomation, StopGate) -> Fut + Send + 'static,
    Fut: Future<Output = AttemptOutcome> + Send,
{
    loop {
        let path = dir.clone();
        let now = clock.clone();
        let lost = Arc::clone(&abandoned);
        // Arm only after admission commits, in the blocking task itself:
        // even dropping its reply must leave the committed ID recoverable.
        // Retry the entire admission with a fresh clock and queue snapshot.
        // Cancellation, edits or retry expiry may have won during backoff.
        let Some((claim, gate, mut receipt)) = worker_transaction(move || {
            Ok(admit_next(&path, now)?.map(|(claim, gate)| {
                let receipt = Receipt {
                    id: Some(claim.occurrence_id.clone()),
                    abandoned: lost,
                };
                (claim, gate, receipt)
            }))
        })
        .await?
        else {
            return Ok(());
        };
        // Never put the workflow inside either database retry boundary.
        let outcome = execute(claim.clone(), gate).await;
        let finished = clock();
        let path = dir.clone();
        let result =
            worker_transaction(move || finish_attempt(&path, &claim, outcome, finished)).await?;
        receipt.id = None;
        if let Some(record) = result {
            if let Some(retry) = record.retry_state {
                tracing::info!(automation_id = %record.automation.id, retry_attempt = retry.attempt,
                    retry_at = %retry.retry_at, "automation retry scheduled");
            }
        }
    }
}

// Both admission and completion contend for SQLite's single writer.
// Keep the slot occupied while backing off, but release the connection
// and blocking thread. A lost task reply is not a SQLite lock error.
async fn worker_transaction<T: Send + 'static>(
    write: impl FnOnce() -> Result<T> + Clone + Send + 'static,
) -> Result<T> {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    let mut delays = [250, 1000].into_iter();
    loop {
        match blocking(write.clone()).await {
            Err(VoloError::Database(e))
                if matches!(e.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked)) =>
            {
                let Some(ms) = delays.next() else {
                    return Err(VoloError::Database(e));
                };
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod restart;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::automation::storage::{list_automations, save_automation, start_next};
    use crate::ai::automation::{AutomationTrigger, WorkflowAutomation};
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;

    mod pressure;

    const WAIT: Duration = Duration::from_secs(15);
    type Started = (DueAutomation, oneshot::Sender<AttemptOutcome>);

    fn at(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 17, 12, 0, 0)
            .single()
            .unwrap()
            + chrono::Duration::minutes(minute.into())
    }

    fn save(dir: &Path, id: &str, every_minutes: u32) {
        save_automation(
            dir,
            WorkflowAutomation {
                id: id.to_owned(),
                workflow_id: "fixture".to_owned(),
                enabled: true,
                trigger: AutomationTrigger::Interval { every_minutes },
                retry_policy: None,
            },
            at(0),
        )
        .unwrap();
    }

    // Only the external workflow is replaced. Hold each admitted job behind
    // a channel instead of inferring concurrency from wall-clock timings.
    async fn scan(
        pool: &mut Dispatcher,
        dir: &Path,
        minute: &Arc<AtomicU32>,
        tx: &mpsc::UnboundedSender<Started>,
    ) {
        let clock = Arc::clone(minute);
        let tx = tx.clone();
        timeout(
            WAIT,
            pool.scan(
                dir,
                move || at(clock.load(Ordering::SeqCst)),
                move |claim, _gate| {
                    let (done, rx) = oneshot::channel();
                    tx.send((claim, done)).unwrap();
                    async move { rx.await.unwrap() }
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
    }

    async fn started(rx: &mut mpsc::UnboundedReceiver<Started>) -> Started {
        timeout(WAIT, rx.recv()).await.unwrap().unwrap()
    }

    async fn finish(pool: &mut Dispatcher, dir: PathBuf) {
        timeout(WAIT, async {
            while let Some(result) = pool.workers.join_next().await {
                result.unwrap().unwrap();
            }
        })
        .await
        .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn state(dir: &Path, claim: &DueAutomation) -> String {
        rusqlite::Connection::open(dir.join("automations.sqlite3"))
            .unwrap()
            .query_row(
                "SELECT status FROM attempts WHERE id=?1",
                [&claim.occurrence_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn failed_terminal_write_does_not_permanently_block_the_next_occurrence() {
        let dir = std::env::temp_dir().join(format!("volo-orphan-{}", uuid::Uuid::new_v4()));
        save(&dir, "job", 15);
        save(&dir, "other", 20);
        let minute = Arc::new(AtomicU32::new(15));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut pool = Dispatcher::default();
        scan(&mut pool, &dir, &minute, &tx).await;
        let (lost, done) = started(&mut rx).await;
        let db = rusqlite::Connection::open(dir.join("automations.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER deny_write BEFORE UPDATE ON attempts
             WHEN OLD.automation_id='job' AND OLD.status='running'
             BEGIN SELECT RAISE(ABORT,'injected terminal failure'); END",
        )
        .unwrap();
        done.send(AttemptOutcome::Completed).unwrap();
        let result = timeout(WAIT, pool.workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.is_err());
        assert_eq!(state(&dir, &lost), "running");

        // Repair is still blocked. Do not lose the ID or block unrelated work.
        minute.store(20, Ordering::SeqCst);
        scan(&mut pool, &dir, &minute, &tx).await;
        let (live, release) = started(&mut rx).await;
        assert_eq!(live.automation.id, "other");
        assert_eq!(state(&dir, &lost), "running");
        db.execute_batch("DROP TRIGGER deny_write").unwrap();
        drop(db);
        scan(&mut pool, &dir, &minute, &tx).await;
        assert_eq!(state(&dir, &lost), "indeterminate");
        assert_eq!(state(&dir, &live), "running");
        assert!(rx.try_recv().is_err());

        minute.store(30, Ordering::SeqCst);
        scan(&mut pool, &dir, &minute, &tx).await;
        let (next, done) = started(&mut rx).await;
        assert_eq!(next.automation.id, "job");
        assert_ne!(next.occurrence_id, lost.occurrence_id);
        assert_eq!(next.scheduled_for, at(30));
        assert_eq!(next.retry_attempt, None);
        done.send(AttemptOutcome::Completed).unwrap();
        release.send(AttemptOutcome::Completed).unwrap();
        finish(&mut pool, dir).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn dropped_workers_reserve_capacity_until_their_ids_are_reconciled() {
        let dir = std::env::temp_dir().join(format!("volo-dropped-{}", uuid::Uuid::new_v4()));
        for i in 0..=MAX_WORKERS {
            save(&dir, &format!("job-{i}"), 15);
        }
        let minute = Arc::new(AtomicU32::new(15));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut pool = Dispatcher::default();
        scan(&mut pool, &dir, &minute, &tx).await;
        let mut live = Vec::new();
        for _ in 0..MAX_WORKERS {
            live.push(started(&mut rx).await);
        }

        // Lose the reply to a successful commit. Never downgrade the
        // recorded outcome even if its worker subsequently disappears.
        finish_attempt(&dir, &live[0].0, AttemptOutcome::Completed, at(15)).unwrap();
        pool.workers.abort_all();
        timeout(WAIT, async {
            while let Some(result) = pool.workers.join_next().await {
                assert!(result.unwrap_err().is_cancelled());
            }
        })
        .await
        .unwrap();
        assert_eq!(pool.abandoned.lock().unwrap().len(), MAX_WORKERS);
        let db = rusqlite::Connection::open(dir.join("automations.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER deny_repair BEFORE UPDATE ON attempts
             WHEN NEW.status='indeterminate'
             BEGIN SELECT RAISE(ABORT,'injected repair failure'); END",
        )
        .unwrap();
        for _ in 0..2 {
            scan(&mut pool, &dir, &minute, &tx).await;
            assert!(pool.workers.is_empty());
            assert_eq!(pool.abandoned.lock().unwrap().len(), MAX_WORKERS);
        }
        db.execute_batch("DROP TRIGGER deny_repair").unwrap();
        drop(db);
        scan(&mut pool, &dir, &minute, &tx).await;
        let (last, done) = started(&mut rx).await;
        assert_eq!(last.automation.id, format!("job-{MAX_WORKERS}"));
        assert!(pool.abandoned.lock().unwrap().is_empty());
        assert_eq!(state(&dir, &live[0].0), "completed");
        for (claim, _) in &live[1..] {
            assert_eq!(state(&dir, claim), "indeterminate");
        }
        done.send(AttemptOutcome::Completed).unwrap();
        finish(&mut pool, dir).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn busy_admission_rolls_back_and_reselects_after_cancellation() {
        use crate::ai::automation::storage::cancel_pending;

        let dir = std::env::temp_dir().join(format!("volo-admit-{}", uuid::Uuid::new_v4()));
        save(&dir, "a", 15);
        save(&dir, "b", 15);
        assert_eq!(scan_due(&dir, at(15), 4).unwrap(), 2);
        let tries = Arc::new(AtomicU32::new(0));
        let operation = {
            let path = dir.clone();
            let count = Arc::clone(&tries);
            move || {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    // A real reader permits BEGIN IMMEDIATE and the update,
                    // but prevents COMMIT until the SQLite busy timeout.
                    let reader = rusqlite::Connection::open(path.join("automations.sqlite3"))?;
                    reader.execute_batch("BEGIN; SELECT id FROM attempts;")?;
                    let result = admit_next(&path, || at(31));
                    assert!(matches!(&result, Err(VoloError::Database(e))
                        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)));
                    return result;
                }
                // The first row must still be pending and cancellable.
                let db = rusqlite::Connection::open(path.join("automations.sqlite3"))?;
                let id: String = db.query_row(
                    "SELECT id FROM attempts WHERE automation_id='a'",
                    [],
                    |row| row.get(0),
                )?;
                assert!(cancel_pending(&path, "a", &id)?);
                admit_next(&path, || at(46))
            }
        };
        let (claim, gate) = worker_transaction(operation).await.unwrap().unwrap();
        assert_eq!(tries.load(Ordering::SeqCst), 2);
        assert_eq!(claim.automation.id, "b");
        assert_eq!(claim.scheduled_for, at(15));
        drop(gate);
        finish_attempt(&dir, &claim, AttemptOutcome::Completed, at(46)).unwrap();
        let records = list_automations(&dir).unwrap();
        assert_eq!(records[0].parsed_next_run().unwrap(), Some(at(30)));
        assert_eq!(records[1].parsed_next_run().unwrap(), Some(at(60)));
        assert!(start_next(&dir, || at(46)).unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn persistent_contention_returns_after_two_retries() {
        let tries = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&tries);
        let result: Result<()> = worker_transaction(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )
            .into())
        })
        .await;
        assert!(matches!(result, Err(VoloError::Database(e))
            if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)));
        assert_eq!(tries.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn transient_contention_retries_only_the_commit_and_rejects_replay() {
        let dir = std::env::temp_dir().join(format!("volo-commit-{}", uuid::Uuid::new_v4()));
        save(&dir, "job", 15);
        assert_eq!(scan_due(&dir, at(15), 4).unwrap(), 1);
        let claim = start_next(&dir, || at(15)).unwrap().unwrap();
        let writes = Arc::new(AtomicU32::new(0));
        let write = {
            let dir = dir.clone();
            let writes = Arc::clone(&writes);
            move || {
                if writes.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Produce real SQLITE_BUSY without sleeping for the production
                    // busy timeout. Release the competing writer on return.
                    let path = dir.join("automations.sqlite3");
                    let holder = rusqlite::Connection::open(&path)?;
                    holder.execute_batch("BEGIN IMMEDIATE")?;
                    let contender = rusqlite::Connection::open(&path)?;
                    contender.busy_timeout(Duration::ZERO)?;
                    contender.execute_batch("BEGIN IMMEDIATE")?;
                    panic!("expected write contention");
                }
                finish_attempt(&dir, &claim, AttemptOutcome::Completed, at(15))
            }
        };
        assert!(worker_transaction(write.clone()).await.unwrap().is_none());
        assert_eq!(writes.load(Ordering::SeqCst), 2);
        // Already finished is not contention. Do not retry this error.
        assert!(worker_transaction(write).await.is_err());
        assert_eq!(writes.load(Ordering::SeqCst), 3);
        assert!(start_next(&dir, || at(16)).unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn later_scan_starts_unrelated_job_before_long_work_finishes() {
        let dir = std::env::temp_dir().join(format!("volo-scan-{}", uuid::Uuid::new_v4()));
        save(&dir, "slow", 15);
        save(&dir, "later", 30);
        let minute = Arc::new(AtomicU32::new(15));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut pool = Dispatcher::default();
        scan(&mut pool, &dir, &minute, &tx).await;
        let (slow, release) = started(&mut rx).await;
        assert_eq!(slow.automation.id, "slow");
        minute.store(30, Ordering::SeqCst);
        scan(&mut pool, &dir, &minute, &tx).await;
        let (other, done) = started(&mut rx).await;
        assert_eq!(other.automation.id, "later");
        assert_eq!(other.scheduled_for, at(30));
        // The next slow occurrence must not be claimed while it is running.
        let records = list_automations(&dir).unwrap();
        let slow = records.iter().find(|r| r.automation.id == "slow").unwrap();
        assert_eq!(slow.parsed_next_run().unwrap(), Some(at(30)));
        done.send(AttemptOutcome::Completed).unwrap();
        release.send(AttemptOutcome::Completed).unwrap();
        finish(&mut pool, dir).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn full_pool_stages_more_work_and_drains_by_due_time_without_overlap() {
        let dir = std::env::temp_dir().join(format!("volo-pool-{}", uuid::Uuid::new_v4()));
        for i in 0..9 {
            save(&dir, &format!("job-{i}"), 15);
        }
        save(&dir, "a-later", 16);
        let minute = Arc::new(AtomicU32::new(15));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut pool = Dispatcher::default();
        scan(&mut pool, &dir, &minute, &tx).await;
        let mut held = Vec::new();
        let mut ids = std::collections::HashSet::new();
        for _ in 0..4 {
            let (claim, done) = started(&mut rx).await;
            assert!(ids.insert(claim.automation.id));
            held.push(done);
        }
        minute.store(16, Ordering::SeqCst);
        scan(&mut pool, &dir, &minute, &tx).await;
        assert_eq!(pool.workers.len(), 4);
        assert!(rx.try_recv().is_err());
        let records = list_automations(&dir).unwrap();
        let later = records
            .iter()
            .find(|r| r.automation.id == "a-later")
            .unwrap();
        assert_eq!(later.parsed_next_run().unwrap(), Some(at(32)));
        // Return one slot. The queue drains without another timer tick, even
        // though three unrelated workers remain blocked the entire time.
        held.pop().unwrap().send(AttemptOutcome::Completed).unwrap();
        for expected in ["job-4", "job-5", "job-6", "job-7", "job-8", "a-later"] {
            let (claim, done) = started(&mut rx).await;
            assert_eq!(claim.automation.id, expected);
            assert!(ids.insert(claim.automation.id));
            done.send(AttemptOutcome::Completed).unwrap();
        }
        assert_eq!(ids.len(), 10);
        for done in held {
            done.send(AttemptOutcome::Completed).unwrap();
        }
        finish(&mut pool, dir).await;
        assert!(rx.try_recv().is_err());
    }
}
