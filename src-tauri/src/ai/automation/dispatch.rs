//! The scan stages work even when every worker is busy. Each worker pulls
//! one durable attempt at a time; there is no second unbounded memory queue.
use std::future::Future;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use tokio::task::JoinSet;

use super::storage::{
    finish_attempt, scan_due, start_next, AttemptOutcome, AutomationRecord, DueAutomation,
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
}

impl Dispatcher {
    pub(super) async fn scan<C, F, Fut>(&mut self, dir: &Path, clock: C, execute: F) -> Result<()>
    where
        C: Fn() -> DateTime<Utc> + Clone + Send + 'static,
        F: Fn(DueAutomation) -> Fut + Clone + Send + 'static,
        Fut: Future<Output = AttemptOutcome> + Send + 'static,
    {
        let path = dir.to_owned();
        let now = clock.clone();
        let demand = blocking(move || scan_due(&path, now(), MAX_WORKERS)).await?;
        // Reap finished workers only. A slow workflow cannot hold up scans
        // or occupy more than its own slot. A panic is never a retry signal.
        while let Some(result) = self.workers.try_join_next() {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("automation worker stopped: {e}"),
                Err(e) => tracing::warn!("automation worker interrupted: {e}"),
            }
        }
        for _ in 0..demand.min(MAX_WORKERS - self.workers.len()) {
            self.workers
                .spawn(drain(dir.to_owned(), clock.clone(), execute.clone()));
        }
        Ok(())
    }
}

async fn drain<C, F, Fut>(dir: PathBuf, clock: C, execute: F) -> Result<()>
where
    C: Fn() -> DateTime<Utc> + Clone + Send + 'static,
    F: Fn(DueAutomation) -> Fut + Send + 'static,
    Fut: Future<Output = AttemptOutcome> + Send,
{
    loop {
        let path = dir.clone();
        let now = clock.clone();
        let Some(claim) = blocking(move || start_next(&path, now)).await? else {
            return Ok(());
        };
        let outcome = execute(claim.clone()).await;
        let finished = clock();
        let path = dir.clone();
        let result =
            commit_outcome(move || finish_attempt(&path, &claim, outcome, finished)).await?;
        if let Some(record) = result {
            if let Some(retry) = record.retry_state {
                tracing::info!(automation_id = %record.automation.id, retry_attempt = retry.attempt,
                    retry_at = %retry.retry_at, "automation retry scheduled");
            }
        }
    }
}

// Only retry the terminal SQLite transaction, never the workflow. The claim,
// outcome and finish time stay fixed, including the anchor for retry backoff.
// The slot stays occupied while committing, bounding outstanding writes too.
async fn commit_outcome(
    write: impl Fn() -> Result<Option<AutomationRecord>> + Clone + Send + 'static,
) -> Result<Option<AutomationRecord>> {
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
mod tests {
    use super::*;
    use crate::ai::automation::storage::{list_automations, save_automation};
    use crate::ai::automation::{AutomationTrigger, WorkflowAutomation};
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(15);
    type Started = (DueAutomation, oneshot::Sender<AttemptOutcome>);

    fn at(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 17, 12, minute, 0)
            .single()
            .unwrap()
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
                move |claim| {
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
        assert!(commit_outcome(write.clone()).await.unwrap().is_none());
        assert_eq!(writes.load(Ordering::SeqCst), 2);
        // Already finished is not contention. Do not retry this error.
        assert!(commit_outcome(write).await.is_err());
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
