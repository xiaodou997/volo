# M2: transactional automation storage (first increment)

This is the durable delivery foundation, not a claim of full M2 completion.
The existing 15-second scheduler tick and four-way batch concurrency remain.
The next increment separates scanning from long-running work, then exposes
the attempt journal and cancellation/reconciliation in the automation UI.

## Baseline evidence

On main `9481b18`, the storage implementation wrote each JSON's nextRunAt
before returning in-memory claims. An isolated exact-source Rust harness
reproduced two paths: a dropped claim between commit and execution, and a
successful first write followed by a failing later record write. Both
advanced an occurrence without preserving runnable work. The old baseline
also returned retryAt as scheduledFor on retries, losing lineage. These
are controlled regression fixtures, not reported production incidents.

## New invariant

- The local SQLite store (existing bundled rusqlite) is the sole authority.
  A transaction inserts pending attempts and advances nextRunAt together.
  A failure anywhere in the batch rolls back both; a pending attempt
  survives process exit and can be returned again with the same identity.
- Only a process holding the OS advisory scheduler lock may recover or
  dispatch. It retains the lock until exit; concurrent app processes can
  still read/edit through SQLite. Rust 1.89+ is required for std file locks.
- Before executing any tool, pending changes to running with an atomic
  compare-and-set; edited/deleted pending work is cancelled. A definition
  generation changes on edit, so returning to an identical configuration
  cannot attach a stale retry. Running work isn't retroactively cancelled.
- A terminal outcome and a retry intent are committed together. Original
  scheduledFor remains constant across attempts; dueAt differs. An imported
  older retry lacks its original occurrence time, so its existing retryAt
  is used as the lineage anchor, not an invented historical timestamp.
- Running attempts surviving scheduler ownership loss become indeterminate,
  not automatically retryable. This avoids replay of an unacknowledged
  external effect. It does not provide exactly-once notifications, AI
  charges, or tool side effects; a known later workflow failure can still
  be subject to its configured retry policy.
- The existing wake policy remains one catch-up occurrence, skipping
  intervening slots (12:15 due, 12:47 scan, label 12:15, next 13:00).
  At the next regular deadline, an unstarted retry expires, whether still
  an intent or already queued. The scan cancels a pending retry and stages
  its normal replacement atomically. A worker rechecks the deadline at
  admission, so waiting for capacity cannot start a stale retry between
  scans. A pending *normal* occurrence keeps its identity across sleep.
  Work admitted before the deadline can finish; the next occurrence
  cannot overlap it. Interrupted running retries become indeterminate.

## Upgrade and rollback

Close older Volo processes before upgrading. The store uses the existing
app-data `automations/` directory, `automations.sqlite3` and
`scheduler.lock`; legacy JSON bytes are moved into `legacy-v1/`.
Migration validates all records before moving, imports both the root and
archive on an interrupted first migration, rejects duplicate IDs or invalid
records, and commits the schema marker with all definitions. No original
definition is rewritten. The old JSON scanner won't see archived records;
new definitions are never dual-written. A malformed legacy record must be
repaired from backup before migration can proceed.

Back up the whole app-data directory with Volo stopped before upgrade.
Do not run old and new binaries simultaneously. Old Volo cannot read the
SQLite state; a downgrade is not a normal rollback. Restoring a pre-upgrade
backup restores older schedule state too and may replay already performed
side effects; reconcile and disable scheduled automations before using
that backup. No procedure should delete the SQLite database merely to make
an old client start. The migration has not run on a real user profile.

The internal journal persists only occurrence identity, definition, timing,
and status, not workflow inputs/outputs or actual screen/clipboard content.
An interrupted terminal commit leaves the attempt running for restart
reconciliation. The current Workflow Run History remains a separate
best-effort audit; journal UI, retention and live reconciliation are next
steps, not delivered by this increment.

## Validation

Run storage regressions on Linux, macOS and Windows. They include real
disposable SQLite transactions with injected SQL failures, migration
corruption/interruption, independent opens, compare-and-set, generation/ABA,
retry lineage, and a child test process that exits without Rust cleanup
before/after the running transition. The retry boundary fixture fails at
12:15, stages a retry at 12:16, reopens at 12:31 and expects just the 12:30
regular occurrence. Controls cover an unstaged intent, a busy worker at
12:30, rollback on replacement failure and an already-running retry.
No real external effects or production
profile are involved. Existing M1 and scheduler smoke workflows call the
same durable begin/finish boundaries. Physical install, real sleep/wake,
OS authorization, signed release, load/fairness and end-to-end migration
on an actual user profile still require acceptance.
