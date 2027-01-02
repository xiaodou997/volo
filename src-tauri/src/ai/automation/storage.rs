//! Transactional automation state and durable attempt journal.
//! The SQLite database is authoritative after one all-or-nothing legacy import.
//! External effects cannot be committed atomically with this database.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{DateTime, Duration, Local, NaiveDate, SecondsFormat, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use super::{
    advance_next_run, daily_from_date, initial_next_run, is_due, validate_automation,
    AutomationTrigger, DailyGap, WorkflowAutomation,
};
use crate::error::{Result, VoloError};

const SCHEMA_VERSION: i32 = 3;
// The v3 definitions are durable, but no scheduler may use them yet.
// Older builds reject this version instead of dispatching mid-import.
const ARCHIVING_V3: i32 = -3;
// Trusted schema literals, shared by the v1 CHECK and the journal query.
// A new status requires a schema migration for existing databases too.
const ATTEMPT_STATES: [&str; 6] = [
    "pending",
    "running",
    "completed",
    "failed",
    "indeterminate",
    "cancelled",
];

// Only the next, not-yet-staged daily slot floats with the device clock.
// Keep both bounds fixed until that slot advances. Recomputing from "now"
// could skip late work, repeat an already executed day or change a DST fold.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct DailySlot {
    date: NaiveDate,
    #[serde(with = "chrono::serde::ts_milliseconds")]
    after: DateTime<Utc>,
}

/// 后端托管的 Automation 持久化记录。
///
/// renderer 只提交 `WorkflowAutomation` definition；`next_run_at` 始终由后端计算和维护，
/// 避免保存 UI 表单时意外覆盖 scheduler runtime state。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRecord {
    #[serde(flatten)]
    pub automation: WorkflowAutomation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daily_slot: Option<DailySlot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // Read model for a pending retry. On disk only older definitions carry
    // this field; never persist a projection from the journal back into JSON.
    pub retry_state: Option<AutomationRetryState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRetryState {
    pub attempt: u32,
    pub retry_at: String,
    /// UTC of the original occurrence; absent only in imported legacy retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_scheduled_for: Option<String>,
}

impl AutomationRetryState {
    pub fn parsed_retry_at(&self) -> Result<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(&self.retry_at)
            .map(|value| value.with_timezone(&Utc))
            .map_err(|error| {
                VoloError::Other(format!(
                    "invalid automation retryAt '{}': {}",
                    self.retry_at, error
                ))
            })
    }
}

impl AutomationRecord {
    fn set_deadline(&mut self, next: DateTime<Utc>, after: DateTime<Utc>) {
        self.next_run_at = Some(format_time(next));
        self.daily_slot = match self.automation.trigger {
            AutomationTrigger::Daily { .. } => Some(DailySlot {
                date: next.with_timezone(&Local).date_naive(),
                after,
            }),
            AutomationTrigger::Interval { .. } => None,
        };
    }

    // nextRunAt is the last UTC projection. All consumers (editor, scan,
    // admission and retry creation) resolve the same slot on read, without
    // rewriting a plan on each tick. An old UTC-only record keeps its first
    // deadline: neither its original civil date nor its lower bound is known.
    fn resolve_deadline<Tz: TimeZone>(
        &mut self,
        zone: &Tz,
        gap: &mut DailyGap,
    ) -> Result<Option<DateTime<Utc>>> {
        let cached = self.parsed_next_run()?;
        if let (Some(slot), AutomationTrigger::Daily { hour, minute }) =
            (self.daily_slot, &self.automation.trigger)
        {
            let next = daily_from_date(zone, slot.date, *hour, *minute, slot.after, gap)?;
            if cached != Some(next) {
                self.next_run_at = Some(format_time(next));
            }
            return Ok(Some(next));
        }
        Ok(cached)
    }

    pub fn parsed_next_run(&self) -> Result<Option<DateTime<Utc>>> {
        self.next_run_at
            .as_deref()
            .map(|value| {
                DateTime::parse_from_rfc3339(value)
                    .map(|value| value.with_timezone(&Utc))
                    .map_err(|error| {
                        VoloError::Other(format!(
                            "invalid automation nextRunAt '{}': {}",
                            value, error
                        ))
                    })
            })
            .transpose()
    }
}

/// Scheduler 成功 claim 的一次到期任务。
/// Original planned time and durable attempt identity; no side effect is allowed
/// until the worker has committed a pending → running transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueAutomation {
    pub automation: WorkflowAutomation,
    pub occurrence_id: String,
    pub generation: String,
    pub scheduled_for: DateTime<Utc>,
    /// None 表示正常 schedule；Some(n) 表示第 n 次 retry。
    pub retry_attempt: Option<u32>,
    /// Only for a retry of a previously loaded workflow. Never sent over IPC.
    pub(super) retry_digest: Option<Vec<u8>>,
}

pub fn automations_dir(app: &AppHandle) -> Result<PathBuf> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|error| VoloError::Other(format!("app_data_dir unavailable: {}", error)))?
        .join("automations"))
}

fn automation_file_name(automation_id: &str) -> Result<String> {
    if automation_id.len() > super::MAX_AUTOMATION_ID_LEN {
        return Err(VoloError::Other("automation id exceeds 128 bytes".into()));
    }
    Ok(format!(
        "{}.json",
        URL_SAFE_NO_PAD.encode(automation_id.as_bytes())
    ))
}

fn format_time(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_time(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|v| v.with_timezone(&Utc))
        .map_err(|_| VoloError::Other("invalid persisted automation timestamp".into()))
}

fn parse_record(content: &str) -> Result<AutomationRecord> {
    Ok(parse_for_batch(content, &mut DailyGap::default())?.0)
}

fn parse_for_batch(
    content: &str,
    gap: &mut DailyGap,
) -> Result<(AutomationRecord, Option<DateTime<Utc>>)> {
    let mut record: AutomationRecord = serde_json::from_str(content)?;
    validate_automation(&record.automation)?;
    let next = record.resolve_deadline(&Local, gap)?;
    if let Some(retry) = &record.retry_state {
        retry.parsed_retry_at()?;
        if let Some(original) = &retry.original_scheduled_for {
            parse_time(original)?;
        }
    }
    Ok((record, next))
}

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open_store(dir: &Path) -> Result<Connection> {
    ensure_dir(dir)?;
    let mut db = Connection::open(dir.join("automations.sqlite3"))?;
    db.busy_timeout(StdDuration::from_secs(3))?;
    let mut version: i32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    while version != SCHEMA_VERSION {
        version = migrate_step(&mut db, dir)?;
    }
    Ok(db)
}

// Recheck under the writer lock: a concurrent opener can finish either
// transaction. A fresh install without JSON and v1/v2 upgrades take one.
fn migrate_step(db: &mut Connection, dir: &Path) -> Result<i32> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let mut next = SCHEMA_VERSION;
    if version == 0 {
        tx.execute_batch(&format!(
            "
            CREATE TABLE automations (
                id TEXT PRIMARY KEY, generation TEXT NOT NULL, record TEXT NOT NULL
            );
            CREATE TABLE attempts (
                id TEXT PRIMARY KEY, automation_id TEXT NOT NULL, generation TEXT NOT NULL,
                planned TEXT NOT NULL, due TEXT NOT NULL, attempt INTEGER NOT NULL,
                definition TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('{}')),
                UNIQUE(automation_id,generation,planned,attempt)
            );
            CREATE INDEX attempts_ready ON attempts(status,due);
            CREATE INDEX attempts_owner ON attempts(automation_id,status);
        ",
            ATTEMPT_STATES.join("','")
        ))?;
        let records = legacy_records(dir, false)?;
        if !records.is_empty() {
            // Commit the exact plan set before the first rename. An archive
            // alone cannot tell a crash from loss of the live database.
            for (record, _) in records.values() {
                put_record(&tx, record, &uuid::Uuid::new_v4().to_string())?;
            }
            next = ARCHIVING_V3;
        }
    }
    if matches!(version, 0 | 1) {
        // Additive: existing attempts read as not requested. No history
        // rewrite or full-table constraint check during startup.
        tx.execute_batch(
            "ALTER TABLE attempts ADD COLUMN stop_requested INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    if matches!(version, 0..=2) {
        // Pre-v3 attempts have no trusted snapshot. Don't infer a digest
        // from whichever workflow happens to be on disk during upgrade.
        tx.execute_batch(
            "ALTER TABLE attempts ADD COLUMN retry_digest BLOB;
             ALTER TABLE attempts ADD COLUMN workflow_changed INTEGER NOT NULL DEFAULT 0",
        )?;
    } else if version == ARCHIVING_V3 {
        archive_staged_plans(&tx, dir)?;
    } else if version != SCHEMA_VERSION {
        return Err(VoloError::Other(format!(
            "unsupported automation schema version {version}"
        )));
    }
    if version != next {
        tx.pragma_update(None, "user_version", next)?;
    }
    tx.commit()?;
    Ok(next)
}

type LegacyRecords = std::collections::BTreeMap<String, (AutomationRecord, PathBuf)>;

fn legacy_records(dir: &Path, resuming: bool) -> Result<LegacyRecords> {
    let archive = dir.join("legacy-v1");
    ensure_dir(&archive)?;
    let mut records = LegacyRecords::new();
    for source in [archive.as_path(), dir] {
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            if !resuming && source == archive {
                return Err(VoloError::Other(
                    "有旧计划归档，但调度数据库缺失或未初始化。已阻止自动导入，请退出 Volo 并核对完整备份。".into(),
                ));
            }
            if !entry.file_type()?.is_file() {
                return Err(VoloError::Other(format!(
                    "invalid legacy automation entry: {}",
                    path.display()
                )));
            }
            let record = parse_record(&fs::read_to_string(&path)?).map_err(|e| {
                VoloError::Other(format!(
                    "legacy automation import failed: {}: {e}",
                    path.display()
                ))
            })?;
            if entry.file_name().to_str() != Some(&automation_file_name(&record.automation.id)?) {
                return Err(VoloError::Other(format!(
                    "legacy automation id/filename mismatch: {}",
                    path.display()
                )));
            }
            let id = record.automation.id.clone();
            if records.insert(id.clone(), (record, path)).is_some() {
                return Err(VoloError::Other(format!(
                    "duplicate legacy automation id: {id}"
                )));
            }
        }
    }
    Ok(records)
}

fn archive_staged_plans(db: &Connection, dir: &Path) -> Result<()> {
    let records = legacy_records(dir, true)?;
    let count: usize = db.query_row("SELECT count(*) FROM automations", [], |r| r.get(0))?;
    let used: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM attempts)", [], |r| r.get(0))?;
    if used || count == 0 || count != records.len() {
        return Err(VoloError::Other("迁移中的计划不完整，请核对备份。".into()));
    }
    // A mix of root and archived files is safe only for this staged set.
    // Never replace the durable rows or their generations with file data.
    for (id, (record, _)) in &records {
        if read_record(db, id)?.is_none_or(|(stored, _)| &stored != record) {
            return Err(VoloError::Other(
                "迁移中的计划内容已变更，请核对备份。".into(),
            ));
        }
    }
    let archive = dir.join("legacy-v1");
    for (id, (_, path)) in records {
        let target = archive.join(automation_file_name(&id)?);
        if path != target {
            if target.exists() {
                return Err(VoloError::Other(
                    "legacy archive destination already exists".into(),
                ));
            }
            fs::rename(&path, &target)?;
        }
    }
    // Preserve rename durability before committing the DB on Unix.
    #[cfg(unix)]
    {
        fs::File::open(&archive)?.sync_all()?;
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

fn read_record(db: &Connection, id: &str) -> Result<Option<(AutomationRecord, String)>> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT record,generation FROM automations WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(record, generation)| Ok((parse_record(&record)?, generation)))
        .transpose()
}

fn put_record(db: &Connection, record: &AutomationRecord, generation: &str) -> Result<()> {
    db.execute(
        "INSERT INTO automations(id,generation,record) VALUES(?1,?2,?3)
        ON CONFLICT(id) DO UPDATE SET generation=excluded.generation,record=excluded.record",
        params![
            record.automation.id,
            generation,
            serde_json::to_string(record)?
        ],
    )?;
    Ok(())
}

// Validate every row in ID order, but only keep what this reader needs.
// Finish the SELECT before the scheduler modifies the same table.
fn collect_records<T>(
    db: &Connection,
    select: impl Fn(AutomationRecord, &str, Option<DateTime<Utc>>) -> Option<T>,
) -> Result<Vec<T>> {
    let mut stmt = db.prepare("SELECT record,generation FROM automations ORDER BY id")?;
    let mut rows = stmt.query([])?;
    let mut gap = DailyGap::default();
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let text = |i: usize| row.get_ref(i)?.as_str().map_err(rusqlite::Error::from);
        let (record, next) = parse_for_batch(text(0)?, &mut gap)?;
        if let Some(item) = select(record, text(1)?, next) {
            out.push(item);
        }
    }
    Ok(out)
}

// The existing generation identifies one definition, even across identical
// delete/recreate cycles. It is not a clock, a permission, or persisted JSON.
#[derive(Debug, Serialize)]
pub struct EditorRecord {
    #[serde(flatten)]
    pub record: AutomationRecord,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EditTarget {
    pub id: String,
    pub workflow_id: String,
    pub revision: String,
}

impl EditTarget {
    fn matches(&self, record: &AutomationRecord, generation: &str) -> bool {
        self.id == record.automation.id
            && self.workflow_id == record.automation.workflow_id
            && self.revision == generation
    }
}

fn conflict() -> VoloError {
    VoloError::Other(
        "计划已变更、已删除或编号已被占用。请刷新并重新载入计划，或使用新编号。".into(),
    )
}

#[cfg(test)]
impl EditorRecord {
    pub(super) fn target(&self) -> EditTarget {
        EditTarget {
            id: self.record.automation.id.clone(),
            workflow_id: self.record.automation.workflow_id.clone(),
            revision: self.revision.clone(),
        }
    }
}

// Fixtures that intentionally seed/replace a definition have no editor draft.
#[cfg(test)]
pub(super) fn save_automation(
    dir: &Path,
    automation: WorkflowAutomation,
    now: DateTime<Utc>,
) -> Result<AutomationRecord> {
    let current = read_record(&open_store(dir)?, &automation.id)?
        .map(|(record, revision)| EditorRecord { record, revision }.target());
    Ok(save_if_unchanged(dir, automation, current.as_ref(), now)?.record)
}

pub(super) fn save_if_unchanged(
    dir: &Path,
    automation: WorkflowAutomation,
    expected: Option<&EditTarget>,
    now: DateTime<Utc>,
) -> Result<EditorRecord> {
    validate_automation(&automation)?;
    let mut db = open_store(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = read_record(&tx, &automation.id)?;
    // Never turn a stale edit into a create. Runtime progress does not
    // rotate the generation. Check the binding used by the disable path too.
    match (existing.as_ref(), expected) {
        (None, None) => {}
        (Some((record, generation)), Some(target)) if target.matches(record, generation) => {}
        _ => return Err(conflict()),
    }
    let same_definition = existing
        .as_ref()
        .is_some_and(|(r, _)| r.automation == automation);
    let preserve_schedule = automation.enabled
        && existing.as_ref().is_some_and(|(r, _)| {
            r.automation.enabled
                && r.automation.workflow_id == automation.workflow_id
                && r.automation.trigger == automation.trigger
                && r.next_run_at.is_some()
        });
    let generation = if same_definition {
        existing.as_ref().unwrap().1.clone()
    } else {
        uuid::Uuid::new_v4().to_string()
    };
    let mut record = AutomationRecord {
        automation,
        next_run_at: None,
        daily_slot: None,
        retry_state: None,
    };
    if preserve_schedule {
        let (old, _) = existing.unwrap();
        record.next_run_at = old.next_run_at;
        record.daily_slot = old.daily_slot;
        if same_definition {
            record.retry_state = old.retry_state;
        }
    } else if record.automation.enabled {
        record.set_deadline(initial_next_run(&record.automation.trigger, now)?, now);
    }
    if !same_definition {
        // Definition edits invalidate pending old work, not work whose
        // external effects have already started. Generations prevent ABA.
        tx.execute(
            "UPDATE attempts SET status='cancelled',retry_digest=NULL WHERE automation_id=?1 AND status='pending'",
            [&record.automation.id],
        )?;
    }
    put_record(&tx, &record, &generation)?;
    if same_definition && record.retry_state.is_none() {
        record.retry_state = tx
            .query_row(
                "SELECT attempt,due,planned FROM attempts WHERE automation_id=?1
                 AND status='pending' AND generation=?2 AND attempt>0",
                params![record.automation.id, generation],
                pending_retry,
            )
            .optional()?;
    }
    tx.commit()?;
    Ok(EditorRecord {
        record,
        revision: generation,
    })
}

fn pending_retry(row: &rusqlite::Row<'_>) -> rusqlite::Result<AutomationRetryState> {
    let retry_at: String = row.get(1)?;
    let planned: String = row.get(2)?;
    Ok(AutomationRetryState {
        attempt: row.get(0)?,
        original_scheduled_for: (planned != retry_at).then_some(planned),
        retry_at,
    })
}

pub(super) fn list_for_editor(dir: &Path) -> Result<Vec<EditorRecord>> {
    let mut db = open_store(dir)?;
    let tx = db.transaction()?;
    let mut records = collect_records(&tx, |record, generation, _| {
        Some(EditorRecord {
            record,
            revision: generation.to_owned(),
        })
    })?;
    // One snapshot. Walk just the pending queue via attempts_ready, not
    // the entire history or one lookup per definition. collect_records orders
    // by id with SQLite's default binary collation.
    {
        let mut stmt = tx.prepare(
            "SELECT attempt,due,planned,automation_id,generation FROM attempts
             WHERE status='pending' AND attempt>0",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(3)?;
            let Ok(i) = records.binary_search_by(|r| r.record.automation.id.cmp(&id)) else {
                continue;
            };
            let entry = &mut records[i];
            if row.get::<_, String>(4)? == entry.revision {
                entry.record.retry_state = Some(pending_retry(row)?);
            }
        }
    }
    tx.commit()?;
    Ok(records)
}

#[cfg(test)]
pub(super) fn list_automations(dir: &Path) -> Result<Vec<AutomationRecord>> {
    Ok(list_for_editor(dir)?
        .into_iter()
        .map(|row| row.record)
        .collect())
}

#[cfg(test)]
pub(super) fn delete_automation(dir: &Path, id: &str) -> Result<()> {
    let (record, revision) = read_record(&open_store(dir)?, id)?.ok_or_else(conflict)?;
    delete_if_unchanged(dir, &EditorRecord { record, revision }.target())
}

pub(super) fn delete_if_unchanged(dir: &Path, target: &EditTarget) -> Result<()> {
    let mut db = open_store(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = &target.id;
    let (record, generation) = read_record(&tx, id)?.ok_or_else(conflict)?;
    if !target.matches(&record, &generation) {
        return Err(conflict());
    }
    if tx.execute("DELETE FROM automations WHERE id=?1", [id])? != 1 {
        return Err(conflict());
    }
    tx.execute(
        "UPDATE attempts SET status='cancelled',retry_digest=NULL WHERE automation_id=?1 AND status='pending'",
        [id],
    )?;
    tx.commit()?;
    Ok(())
}

// Renderer projection: deliberately no definition, generation or tool data.
// planned and due are scheduling times, not evidence of execution or delivery.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttemptSummary {
    id: String,
    automation_id: String,
    workflow_id: String,
    scheduled_for: String,
    due_at: String,
    attempt: u32,
    status: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stop_requested: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    workflow_changed: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttemptPage {
    items: Vec<AttemptSummary>,
    next_before: Option<String>,
    has_unknown: bool,
}

const PAGE_SIZE: usize = 10;

fn page_sql(scoped: bool, unknown_only: bool) -> String {
    const SELECT: &str =
        "SELECT id,automation_id,json_extract(definition,'$.workflowId'),planned,due,attempt,status,stop_requested,workflow_changed
         FROM attempts";
    match (scoped, unknown_only) {
        (false, false) => format!("{SELECT} WHERE rowid<=?1 ORDER BY rowid DESC LIMIT ?2"),
        (true, true) => format!(
            "{SELECT} WHERE automation_id=?3 AND status='indeterminate' AND rowid<=?1
             ORDER BY rowid DESC LIMIT ?2"
        ),
        // The ready index orders by deadline, not insertion. Only sort
        // integer keys here, then fetch definitions for the visible page.
        (false, true) => format!(
            "{SELECT} WHERE rowid IN (
                SELECT rowid FROM attempts WHERE status='indeterminate' AND rowid<=?1
                ORDER BY rowid DESC LIMIT ?2
             ) ORDER BY rowid DESC"
        ),
        (true, false) => {
            // attempts_owner orders by (automation_id, status, rowid).
            // Seeking by owner alone still sorts the owner's entire past.
            // Merge the disjoint ordered streams, stopping at page + 1.
            let parts = ATTEMPT_STATES.map(|state| {
                format!(
                    "SELECT rowid AS rid FROM attempts
                     WHERE automation_id=?3 AND status='{state}' AND rowid<=?1"
                )
            });
            let streams = parts.join(" UNION ALL ");
            format!(
                "{SELECT} WHERE rowid IN ({streams} ORDER BY rid DESC LIMIT ?2)
                 ORDER BY rowid DESC"
            )
        }
    }
}

pub(super) fn list_attempts(
    dir: &Path,
    automation_id: Option<&str>,
    before: Option<&str>,
    unknown_only: bool,
) -> Result<AttemptPage> {
    let mut db = open_store(dir)?;
    let tx = db.transaction()?;
    let last: i64 = if let Some(cursor) = before {
        // Resolve the stable attempt ID in this snapshot. Never fall back
        // to the first page if the old cursor is no longer available.
        let key: i64 = tx
            .query_row("SELECT rowid FROM attempts WHERE id=?1", [cursor], |r| {
                r.get(0)
            })
            .optional()?
            .ok_or_else(|| VoloError::NotFound("记录已变动，请刷新".into()))?;
        key.saturating_sub(1)
    } else {
        i64::MAX
    };
    // A nullable OR defeats the owner seek. Build just the selected scope
    // from fixed predicates; all user values still use bound parameters.
    let unknown_sql = if automation_id.is_some() {
        "SELECT EXISTS(SELECT 1 FROM attempts WHERE status='indeterminate' AND automation_id=?1)"
    } else {
        "SELECT EXISTS(SELECT 1 FROM attempts WHERE status='indeterminate')"
    };
    let has_unknown = tx.query_row(
        unknown_sql,
        rusqlite::params_from_iter(automation_id),
        |r| r.get(0),
    )?;

    let sql = page_sql(automation_id.is_some(), unknown_only);
    let mut stmt = tx.prepare(&sql)?;
    let rows = match automation_id {
        Some(owner) => stmt.query(params![last, PAGE_SIZE + 1, owner])?,
        None => stmt.query(params![last, PAGE_SIZE + 1])?,
    };
    let mut items = rows
        .mapped(|r| {
            Ok(AttemptSummary {
                id: r.get(0)?,
                automation_id: r.get(1)?,
                workflow_id: r.get(2)?,
                scheduled_for: r.get(3)?,
                due_at: r.get(4)?,
                attempt: r.get(5)?,
                status: r.get(6)?,
                stop_requested: r.get(7)?,
                workflow_changed: r.get(8)?,
            })
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_before = (items.len() > PAGE_SIZE).then(|| items[PAGE_SIZE - 1].id.clone());
    items.truncate(PAGE_SIZE);
    Ok(AttemptPage {
        items,
        next_before,
        has_unknown,
    })
}

pub(super) struct AuditTarget {
    pub status: String,
    pub workflow_id: String,
    pub planned: String,
    pub attempt: u32,
}

// Inspect the immutable snapshot, not today's possibly replaced definition.
// Unlike an editor read, this must never create or upgrade a database.
pub(super) fn audit_target(dir: &Path, owner: &str, id: uuid::Uuid) -> Result<Option<AuditTarget>> {
    let db = Connection::open_with_flags(
        dir.join("automations.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    if db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))? != SCHEMA_VERSION {
        return Err(VoloError::Other("unexpected automation schema".into()));
    }
    Ok(db
        .query_row(
            "SELECT json_extract(definition,'$.workflowId'), planned, attempt, status
             FROM attempts WHERE id=?1 AND automation_id=?2 AND
             (status IN ('completed','failed','indeterminate') OR
              (status='cancelled' AND stop_requested=1 AND workflow_changed=0))",
            params![id.to_string(), owner],
            |row| {
                Ok(AuditTarget {
                    workflow_id: row.get(0)?,
                    planned: row.get(1)?,
                    attempt: row.get(2)?,
                    status: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Competes with pending → running under SQLite's writer lock. Never
/// interrupt an in-flight effect or modify another occurrence's cadence.
pub(super) fn cancel_pending(dir: &Path, automation_id: &str, attempt_id: &str) -> Result<bool> {
    Ok(open_store(dir)?.execute(
        "UPDATE attempts SET status='cancelled',retry_digest=NULL
         WHERE id=?1 AND automation_id=?2 AND status='pending'",
        params![attempt_id, automation_id],
    )? == 1)
}

/// Request, not confirmation. Only the worker can say whether a step
/// remained to skip. A terminal commit wins against any later request.
pub(super) fn request_stop(dir: &Path, automation_id: &str, attempt_id: &str) -> Result<bool> {
    Ok(open_store(dir)?.execute(
        "UPDATE attempts SET stop_requested=1 WHERE id=?1 AND automation_id=?2
         AND status='running' AND stop_requested=0",
        params![attempt_id, automation_id],
    )? == 1)
}

/// Reuse the admission connection for short, independent reads. No
/// transaction, lock or query cursor spans an external call.
pub(super) struct StopGate {
    id: String,
    db: std::sync::Mutex<Connection>,
}

impl StopGate {
    pub(super) fn requested(&self) -> Result<bool> {
        let db = self
            .db
            .lock()
            .map_err(|_| VoloError::Other("stop gate unavailable".into()))?;
        let mut stmt = db.prepare_cached(
            "SELECT stop_requested FROM attempts WHERE id=?1 AND status='running'",
        )?;
        Ok(stmt.query_row([&self.id], |row| row.get(0))?)
    }
}

// The OS releases this lock on exit, including a crash. Only a scheduler
// holding it may recover running attempts or dispatch work. SQLite remains
// responsible for transaction isolation with other app/UI processes.
pub(crate) fn try_scheduler_lock(dir: &Path) -> Result<fs::File> {
    ensure_dir(dir)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("scheduler.lock"))?;
    lock.try_lock()
        .map_err(|e| VoloError::Other(format!("scheduler ownership unavailable: {e}")))?;
    Ok(lock)
}

pub(crate) fn recover_interrupted(dir: &Path) -> Result<usize> {
    let db = open_store(dir)?;
    // Running may have performed effects before their acknowledgement was
    // committed. Never replay; pending attempts are safe to recover.
    Ok(db.execute(
        "UPDATE attempts SET status='indeterminate' WHERE status='running'",
        [],
    )?)
}

/// While this scheduler is live, never sweep all running rows or infer
/// abandonment from elapsed time. Only its lost workers' exact attempts
/// qualify. A terminal commit can have succeeded despite a lost reply.
pub(super) fn reconcile_abandoned(dir: &Path, ids: &[String]) -> Result<usize> {
    let mut db = open_store(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut changed = 0;
    for id in ids {
        changed += tx.execute(
            "UPDATE attempts SET status='indeterminate' WHERE id=?1 AND status='running'",
            [id],
        )?;
    }
    tx.commit()?;
    Ok(changed)
}

fn enqueue(
    db: &Connection,
    record: &AutomationRecord,
    generation: &str,
    planned: DateTime<Utc>,
    due: DateTime<Utc>,
    attempt: u32,
    retry_digest: Option<&[u8]>,
) -> Result<()> {
    db.execute(
        "INSERT INTO attempts(id,automation_id,generation,planned,due,attempt,definition,status,retry_digest)
        VALUES(?1,?2,?3,?4,?5,?6,?7,'pending',?8)",
        params![
            uuid::Uuid::new_v4().to_string(),
            record.automation.id,
            generation,
            format_time(planned),
            format_time(due),
            attempt,
            serde_json::to_string(&record.automation)?,
            retry_digest,
        ],
    )?;
    Ok(())
}

/// Stage all due work on disk, without materializing the backlog as tasks.
/// Return only the number of worker slots needed, capped by capacity.
pub(super) fn scan_due(dir: &Path, now: DateTime<Utc>, capacity: usize) -> Result<usize> {
    let mut db = open_store(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Already staged attempts count towards demand below. Keep missing
    // deadlines and legacy retry intents even when no regular work is due.
    let due = collect_records(&tx, |record, generation, next| {
        let actionable = next.is_none_or(|t| is_due(t, now)) || record.retry_state.is_some();
        (record.automation.enabled && actionable).then(|| (record, generation.to_owned(), next))
    })?;
    for (mut record, generation, next_run) in due {
        // A retry cannot outlive its window just because a previous scan
        // staged it. Cancel it in the same transaction as its replacement.
        // A normal pending occurrence and any running attempt keep priority.
        if next_run.is_some_and(|t| is_due(t, now)) {
            tx.execute(
                "UPDATE attempts SET status='cancelled',retry_digest=NULL
                 WHERE automation_id=?1 AND generation=?2 AND status='pending' AND attempt>0",
                params![record.automation.id, generation],
            )?;
        }
        // Running work blocks even a new generation of the same automation.
        let busy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempts
             WHERE automation_id=?1 AND status IN ('pending','running'))",
            [&record.automation.id],
            |r| r.get(0),
        )?;
        if busy {
            continue;
        }
        let Some(scheduled_for) = next_run else {
            record.set_deadline(initial_next_run(&record.automation.trigger, now)?, now);
            record.retry_state = None;
            put_record(&tx, &record, &generation)?;
            continue;
        };
        if is_due(scheduled_for, now) {
            record.set_deadline(
                advance_next_run(&record.automation.trigger, scheduled_for, now)?,
                now,
            );
            record.retry_state = None;
            enqueue(
                &tx,
                &record,
                &generation,
                scheduled_for,
                scheduled_for,
                0,
                None,
            )?;
            put_record(&tx, &record, &generation)?;
        } else if let Some(retry) = record.retry_state.take() {
            // Older builds kept a future retry only in the definition.
            // Promote it once, in the same commit that clears that intent.
            let due = retry.parsed_retry_at()?;
            if due < scheduled_for {
                let planned = retry
                    .original_scheduled_for
                    .as_deref()
                    .map(parse_time)
                    .transpose()?
                    .unwrap_or(due);
                enqueue(&tx, &record, &generation, planned, due, retry.attempt, None)?;
            }
            put_record(&tx, &record, &generation)?;
        }
    }
    let demand = tx.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM attempts
         WHERE status='pending' AND due<=?1 LIMIT ?2)",
        params![format_time(now), capacity],
        |row| row.get(0),
    )?;
    tx.commit()?;
    Ok(demand)
}

// The ready index is (status, due, rowid): FIFO for ties, including after
// restart, without sorting or loading the whole queue on every admission.
fn pending(db: &Connection, now: DateTime<Utc>, limit: i64) -> Result<Vec<DueAutomation>> {
    let mut stmt = db.prepare(
        "SELECT id,generation,planned,attempt,definition,CAST(retry_digest AS BLOB) FROM attempts
         WHERE status='pending' AND due<=?1 ORDER BY due,rowid LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![format_time(now), limit], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, u32>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<Vec<u8>>>(5)?,
        ))
    })?;
    let mut claims = Vec::new();
    for row in rows {
        let (occurrence_id, generation, planned, attempt, definition, retry_digest) = row?;
        claims.push(DueAutomation {
            automation: serde_json::from_str(&definition)?,
            occurrence_id,
            generation,
            scheduled_for: parse_time(&planned)?,
            retry_attempt: (attempt > 0).then_some(attempt),
            retry_digest,
        });
    }
    Ok(claims)
}

/// A worker claims one occurrence only once it actually has capacity.
/// Selection and admission share the same write lock; no reservation queue
/// or extra in-memory ownership map competes with the durable journal.
pub(super) fn admit_next(
    dir: &Path,
    clock: impl Fn() -> DateTime<Utc>,
) -> Result<Option<(DueAutomation, StopGate)>> {
    let mut db = open_store(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(claim) = pending(&tx, clock(), 1)?.pop() else {
        return Ok(None);
    };
    if !mark_running(&tx, &claim, clock)? {
        // For example, the retry expired between scans. Park until a scan
        // atomically supersedes it instead of hot-looping on the same row.
        return Ok(None);
    }
    tx.commit()?;
    let gate = StopGate {
        id: claim.occurrence_id.clone(),
        db: std::sync::Mutex::new(db),
    };
    Ok(Some((claim, gate)))
}

#[cfg(test)]
pub(super) fn start_next(
    dir: &Path,
    clock: impl Fn() -> DateTime<Utc>,
) -> Result<Option<DueAutomation>> {
    Ok(admit_next(dir, clock)?.map(|(claim, _)| claim))
}

// Fixtures inspect the pre-admission boundary for interruption and CAS tests.
#[cfg(test)]
fn claim_due_automations(dir: &Path, now: DateTime<Utc>) -> Result<Vec<DueAutomation>> {
    scan_due(dir, now, 0)?;
    pending(&open_store(dir)?, now, -1)
}

#[cfg(test)]
fn begin_attempt(dir: &Path, claim: &DueAutomation) -> Result<bool> {
    // Normal on-time fixtures use the same synthetic clock as the scan.
    begin_attempt_with_clock(dir, claim, || claim.scheduled_for)
}

#[cfg(test)]
fn begin_attempt_with_clock(
    dir: &Path,
    claim: &DueAutomation,
    now: impl FnOnce() -> DateTime<Utc>,
) -> Result<bool> {
    let mut db = open_store(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let started = mark_running(&tx, claim, now)?;
    tx.commit()?;
    Ok(started)
}

fn mark_running(
    tx: &rusqlite::Transaction<'_>,
    claim: &DueAutomation,
    now: impl FnOnce() -> DateTime<Utc>,
) -> Result<bool> {
    // A worker can take a queued attempt before the first scan after wake.
    // Read the actual next deadline under the same writer lock as admission.
    let Some((mut record, generation)) = read_record(tx, &claim.automation.id)? else {
        return Ok(false);
    };
    if generation != claim.generation || !record.automation.enabled {
        return Ok(false);
    }
    let Some(next) = record.parsed_next_run()? else {
        return Ok(false);
    };
    let now = now();
    let missed = is_due(next, now);
    if missed && claim.retry_attempt.is_some() {
        // Leave the expired retry pending for the scanner to replace atomically.
        return Ok(false);
    }
    let started = tx.execute(
        "UPDATE attempts SET status='running',retry_digest=NULL WHERE id=?1 AND status='pending'
        AND automation_id=?2 AND generation=?3",
        params![claim.occurrence_id, claim.automation.id, claim.generation],
    )? == 1;
    if started && missed {
        // The pending regular occurrence is the one catch-up. Keep its ID
        // and planned time. Skip only slots missed BEFORE execution starts.
        record.set_deadline(
            advance_next_run(&record.automation.trigger, next, now)?,
            now,
        );
        put_record(tx, &record, &generation)?;
    }
    Ok(started)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttemptOutcome {
    Completed,
    Stopped,
    /// Eligible for the configured retry policy.
    Failed,
    /// Eligible failure after loading a specific set of executable steps.
    FailedOn([u8; 32]),
    /// This retry no longer matches the steps from its original occurrence.
    WorkflowChanged,
    /// Known failure, but replay would repeat a potentially external effect.
    FailedNoReplay,
    Indeterminate,
}

/// Completion and any retry intent commit together. A failure after an
/// external effect but before this commit leaves running for recovery to
/// mark indeterminate, not Failed/retryable.
pub(crate) fn finish_attempt(
    dir: &Path,
    claim: &DueAutomation,
    outcome: AttemptOutcome,
    now: DateTime<Utc>,
) -> Result<Option<AutomationRecord>> {
    let mut db = open_store(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let status = match outcome {
        AttemptOutcome::Completed => "completed",
        AttemptOutcome::Stopped | AttemptOutcome::WorkflowChanged => "cancelled",
        AttemptOutcome::Failed | AttemptOutcome::FailedOn(_) | AttemptOutcome::FailedNoReplay => {
            "failed"
        }
        AttemptOutcome::Indeterminate => "indeterminate",
    };
    // Resolve the stop/finish race under the same writer lock as retry
    // insertion. A late request cannot turn a real outcome into a stop.
    let stop_requested: bool = tx
        .query_row(
            "UPDATE attempts SET status=?2,workflow_changed=?3 WHERE id=?1 AND status='running'
             AND (?3=0 OR attempt>0)
             AND (?2!='cancelled' OR stop_requested=1 OR ?3=1) RETURNING stop_requested",
            params![
                claim.occurrence_id,
                status,
                outcome == AttemptOutcome::WorkflowChanged
            ],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            VoloError::Other(
                "attempt completion rejected: not running or stop not requested".into(),
            )
        })?;
    let mut retry_record = None;
    // An intervening file read error must not unbind a previously bound retry.
    let digest = match &outcome {
        AttemptOutcome::FailedOn(value) => Some(value.as_slice()),
        AttemptOutcome::Failed => claim.retry_digest.as_deref(),
        _ => {
            tx.commit()?;
            return Ok(None);
        }
    };
    if !stop_requested {
        if let Some((mut record, generation)) = read_record(&tx, &claim.automation.id)? {
            if record.automation.enabled && generation == claim.generation {
                if let Some(policy) = record.automation.retry_policy.as_ref() {
                    let attempt =
                        claim
                            .retry_attempt
                            .unwrap_or(0)
                            .checked_add(1)
                            .ok_or_else(|| {
                                VoloError::Other("automation retry attempt overflow".into())
                            })?;
                    let retry_at = now
                        .checked_add_signed(Duration::minutes(i64::from(policy.backoff_minutes)))
                        .ok_or_else(|| VoloError::Other("automation retry time overflow".into()))?;
                    if attempt <= policy.max_retries
                        && record.parsed_next_run()?.is_some_and(|t| retry_at < t)
                    {
                        // The row is immediately cancellable, but workers
                        // cannot admit it before its backoff deadline.
                        enqueue(
                            &tx,
                            &record,
                            &generation,
                            claim.scheduled_for,
                            retry_at,
                            attempt,
                            digest,
                        )?;
                        record.retry_state = Some(AutomationRetryState {
                            attempt,
                            retry_at: format_time(retry_at),
                            original_scheduled_for: Some(format_time(claim.scheduled_for)),
                        });
                        retry_record = Some(record);
                    }
                }
            }
        }
    }
    tx.commit()?;
    Ok(retry_record)
}
#[cfg(test)]
mod tests {
    mod daily;
    mod migration;

    use super::*;
    use crate::ai::automation::AutomationRetryPolicy;

    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "volo-automation-storage-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // A parallel subprocess launch can briefly retain a duplicate file
    // description between fork and exec. Explicitly release the lock for
    // in-process handoffs. The real exit fixture still skips all cleanup.
    fn hand_off_owner(dir: &Path, owner: fs::File) -> fs::File {
        owner.unlock().unwrap();
        drop(owner);
        try_scheduler_lock(dir).unwrap()
    }

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 17, hour, minute, 0)
            .single()
            .unwrap()
    }

    fn automation(id: &str, minutes: u32, enabled: bool) -> WorkflowAutomation {
        WorkflowAutomation {
            id: id.to_string(),
            workflow_id: "workflow-1".to_string(),
            enabled,
            trigger: AutomationTrigger::Interval {
                every_minutes: minutes,
            },
            retry_policy: None,
        }
    }

    fn retry_automation(
        id: &str,
        minutes: u32,
        max_retries: u32,
        backoff_minutes: u32,
    ) -> WorkflowAutomation {
        WorkflowAutomation {
            retry_policy: Some(AutomationRetryPolicy {
                max_retries,
                backoff_minutes,
            }),
            ..automation(id, minutes, true)
        }
    }

    fn fail_attempt(
        dir: &Path,
        claim: &DueAutomation,
        now: DateTime<Utc>,
    ) -> Result<Option<AutomationRecord>> {
        // Most tests exercise the full pending → running → failed transition.
        assert!(begin_attempt_with_clock(dir, claim, || now)?);
        finish_attempt(dir, claim, AttemptOutcome::Failed, now)
    }

    #[test]
    fn encoded_filename_never_exposes_path_segments() {
        let name = automation_file_name("../nested/job").unwrap();
        assert!(name.ends_with(".json"));
        assert!(!name.contains('/'));
        assert!(!name.contains(".."));
    }

    #[test]
    fn save_list_and_delete_round_trip() {
        let dir = test_dir();
        let saved = save_automation(&dir, automation("job-1", 15, true), at(12, 0)).unwrap();
        assert_eq!(saved.parsed_next_run().unwrap(), Some(at(12, 15)));
        assert_eq!(list_automations(&dir).unwrap(), vec![saved]);

        delete_automation(&dir, "job-1").unwrap();
        assert!(list_automations(&dir).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unchanged_enabled_definition_preserves_runtime_cadence() {
        let dir = test_dir();
        let definition = automation("job-1", 15, true);
        let first = save_automation(&dir, definition.clone(), at(12, 0)).unwrap();
        assert_eq!(first.parsed_next_run().unwrap(), Some(at(12, 15)));

        let second = save_automation(&dir, definition, at(12, 5)).unwrap();
        assert_eq!(second.parsed_next_run().unwrap(), Some(at(12, 15)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changing_only_retry_policy_preserves_schedule_and_clears_pending_retry() {
        let dir = test_dir();
        let definition = retry_automation("job-1", 15, 2, 1);
        save_automation(&dir, definition.clone(), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap();
        fail_attempt(&dir, &claim[0], at(12, 15)).unwrap().unwrap();

        let mut changed = definition;
        changed.retry_policy = Some(AutomationRetryPolicy {
            max_retries: 3,
            backoff_minutes: 2,
        });
        let saved = save_automation(&dir, changed, at(12, 16)).unwrap();
        assert_eq!(saved.parsed_next_run().unwrap(), Some(at(12, 30)));
        assert!(saved.retry_state.is_none());
        assert_eq!(
            list_attempts(&dir, None, None, false).unwrap().items[0].status,
            "cancelled"
        );
        assert!(start_next(&dir, || at(12, 16)).unwrap().is_none());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changed_trigger_restarts_schedule_from_save_time() {
        let dir = test_dir();
        save_automation(&dir, automation("job-1", 15, true), at(12, 0)).unwrap();
        let changed = save_automation(&dir, automation("job-1", 30, true), at(12, 5)).unwrap();
        assert_eq!(changed.parsed_next_run().unwrap(), Some(at(12, 35)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disable_clears_next_run_and_reenable_restarts_from_now() {
        let dir = test_dir();
        save_automation(&dir, automation("job-1", 15, true), at(12, 0)).unwrap();
        let disabled = save_automation(&dir, automation("job-1", 15, false), at(12, 5)).unwrap();
        assert_eq!(disabled.next_run_at, None);

        let enabled = save_automation(&dir, automation("job-1", 15, true), at(12, 10)).unwrap();
        assert_eq!(enabled.parsed_next_run().unwrap(), Some(at(12, 25)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scheduler_state_update_does_not_change_definition() {
        let dir = test_dir();
        let definition = automation("job-1", 15, true);
        save_automation(&dir, definition.clone(), at(12, 0)).unwrap();
        claim_due_automations(&dir, at(12, 47)).unwrap();
        let updated = list_automations(&dir).unwrap().remove(0);
        assert_eq!(updated.automation, definition);
        assert_eq!(updated.parsed_next_run().unwrap(), Some(at(13, 0)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn claim_due_advances_before_return_and_does_not_claim_twice() {
        let dir = test_dir();
        save_automation(&dir, automation("job-1", 15, true), at(12, 0)).unwrap();

        let claimed = claim_due_automations(&dir, at(12, 15)).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].automation.id, "job-1");
        assert_eq!(claimed[0].scheduled_for, at(12, 15));
        assert_eq!(claimed[0].retry_attempt, None);
        assert_eq!(
            list_automations(&dir).unwrap()[0]
                .parsed_next_run()
                .unwrap(),
            Some(at(12, 30))
        );
        assert_eq!(claim_due_automations(&dir, at(12, 15)).unwrap(), claimed);
        assert!(begin_attempt(&dir, &claimed[0]).unwrap());
        assert!(!begin_attempt(&dir, &claimed[0]).unwrap());
        assert!(claim_due_automations(&dir, at(12, 15)).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn claim_due_skips_missed_occurrences() {
        let dir = test_dir();
        save_automation(&dir, automation("job-1", 15, true), at(12, 0)).unwrap();

        let claimed = claim_due_automations(&dir, at(12, 47)).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].scheduled_for, at(12, 15));
        assert_eq!(
            list_automations(&dir).unwrap()[0]
                .parsed_next_run()
                .unwrap(),
            Some(at(13, 0))
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pending_normal_coalesces_missed_slots_at_admission_with_or_without_rescan() {
        for (now, next) in [
            (at(12, 29), at(12, 30)),
            (at(12, 30), at(12, 45)),
            (at(12, 47), at(13, 0)),
        ] {
            for rescan in [false, true] {
                let dir = test_dir();
                save_automation(&dir, automation("job", 15, true), at(12, 0)).unwrap();
                let original = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
                if rescan {
                    assert_eq!(scan_due(&dir, now, 4).unwrap(), 1);
                }
                let claim = start_next(&dir, || now).unwrap().unwrap();
                assert_eq!(claim, original);
                finish_attempt(&dir, &claim, AttemptOutcome::Completed, now).unwrap();

                let again = now + Duration::seconds(15);
                assert_eq!(scan_due(&dir, again, 4).unwrap(), 0);
                assert_eq!(
                    list_automations(&dir).unwrap()[0]
                        .parsed_next_run()
                        .unwrap(),
                    Some(next)
                );
                assert_eq!(scan_due(&dir, next, 4).unwrap(), 1);
                assert_eq!(
                    start_next(&dir, || next).unwrap().unwrap().scheduled_for,
                    next
                );
                fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn pending_daily_keeps_its_identity_and_skips_days_spent_waiting() {
        let dir = test_dir();
        let mut job = automation("daily", 1, true);
        job.trigger = AutomationTrigger::Daily {
            hour: 9,
            minute: 30,
        };
        let plan = save_automation(&dir, job, at(12, 0)).unwrap();
        let due = plan.parsed_next_run().unwrap().unwrap();
        let original = claim_due_automations(&dir, due).unwrap().remove(0);
        let wake = due + Duration::days(3) + Duration::hours(3);
        let next = initial_next_run(&plan.automation.trigger, wake).unwrap();
        assert_eq!(start_next(&dir, || wake).unwrap(), Some(original.clone()));
        // A crash after admission must not cause another catch-up or replay.
        assert_eq!(recover_interrupted(&dir).unwrap(), 1);
        assert_eq!(attempt_status(&dir, &original), "indeterminate");
        assert_eq!(scan_due(&dir, wake, 4).unwrap(), 0);
        assert_eq!(
            claim_due_automations(&dir, next).unwrap()[0].scheduled_for,
            next
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn delayed_admission_and_cadence_commit_together_only_on_a_winning_claim() {
        let dir = test_dir();
        save_automation(&dir, automation("job", 15, true), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        let db = open_store(&dir).unwrap();
        db.execute_batch(
            "CREATE TRIGGER refuse BEFORE UPDATE ON automations
             BEGIN SELECT RAISE(ABORT, 'cadence write failed'); END",
        )
        .unwrap();
        assert!(start_next(&dir, || at(12, 47)).is_err());
        assert_eq!(attempt_status(&dir, &claim), "pending");
        assert_eq!(
            list_automations(&dir).unwrap()[0]
                .parsed_next_run()
                .unwrap(),
            Some(at(12, 30))
        );
        db.execute_batch("DROP TRIGGER refuse").unwrap();
        drop(db);
        assert_eq!(
            start_next(&dir, || at(12, 47)).unwrap(),
            Some(claim.clone())
        );
        // Neither a stale second admission nor a long execution consumes 13:00.
        assert!(!begin_attempt_with_clock(&dir, &claim, || at(13, 1)).unwrap());
        finish_attempt(&dir, &claim, AttemptOutcome::Completed, at(13, 2)).unwrap();
        assert_eq!(
            claim_due_automations(&dir, at(13, 3)).unwrap()[0].scheduled_for,
            at(13, 0)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn delayed_regular_failure_preserves_retry_lineage_and_new_deadline() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job", 15, 2, 1), at(12, 0)).unwrap();
        let original = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        fail_attempt(&dir, &original, at(12, 47)).unwrap().unwrap();
        let retry = claim_due_automations(&dir, at(12, 48)).unwrap().remove(0);
        assert_eq!(retry.retry_attempt, Some(1));
        assert_eq!(retry.scheduled_for, original.scheduled_for);
        assert!(start_next(&dir, || at(13, 0)).unwrap().is_none());
        let regular = claim_due_automations(&dir, at(13, 0)).unwrap().remove(0);
        assert_eq!(attempt_status(&dir, &retry), "cancelled");
        assert_eq!(regular.scheduled_for, at(13, 0));
        assert_eq!(regular.retry_attempt, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retry_failure_schedules_claims_and_stops_at_max_retries() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job-1", 15, 2, 1), at(12, 0)).unwrap();

        let first = claim_due_automations(&dir, at(12, 15)).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].retry_attempt, None);

        let scheduled = fail_attempt(&dir, &first[0], at(12, 15)).unwrap().unwrap();
        let retry = scheduled.retry_state.unwrap();
        assert_eq!(retry.attempt, 1);
        assert_eq!(retry.parsed_retry_at().unwrap(), at(12, 16));

        let first_retry = claim_due_automations(&dir, at(12, 16)).unwrap();
        assert_eq!(first_retry.len(), 1);
        assert_eq!(first_retry[0].retry_attempt, Some(1));
        assert_eq!(first_retry[0].scheduled_for, first[0].scheduled_for);
        assert_eq!(
            list_automations(&dir).unwrap()[0].retry_state.as_ref(),
            Some(&retry)
        );

        let scheduled = fail_attempt(&dir, &first_retry[0], at(12, 16))
            .unwrap()
            .unwrap();
        assert_eq!(scheduled.retry_state.unwrap().attempt, 2);

        let second_retry = claim_due_automations(&dir, at(12, 17)).unwrap();
        assert_eq!(second_retry.len(), 1);
        assert_eq!(second_retry[0].retry_attempt, Some(2));
        assert_eq!(second_retry[0].scheduled_for, first[0].scheduled_for);
        assert!(fail_attempt(&dir, &second_retry[0], at(12, 17))
            .unwrap()
            .is_none());
        assert!(list_automations(&dir).unwrap()[0].retry_state.is_none());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retry_never_crosses_the_next_regular_occurrence() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job-1", 15, 3, 20), at(12, 0)).unwrap();

        let claim = claim_due_automations(&dir, at(12, 15)).unwrap();
        assert_eq!(claim.len(), 1);
        assert!(fail_attempt(&dir, &claim[0], at(12, 15)).unwrap().is_none());
        assert!(list_automations(&dir).unwrap()[0].retry_state.is_none());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn regular_schedule_supersedes_an_overdue_retry() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job-1", 15, 2, 1), at(12, 0)).unwrap();

        let claim = claim_due_automations(&dir, at(12, 15)).unwrap();
        fail_attempt(&dir, &claim[0], at(12, 15)).unwrap().unwrap();

        // App sleeps past both retryAt=12:16 and nextRunAt=12:30. Only the normal
        // occurrence is claimed; stale retry state is discarded.
        let resumed = claim_due_automations(&dir, at(12, 31)).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].retry_attempt, None);
        assert_eq!(resumed[0].scheduled_for, at(12, 30));
        let record = &list_automations(&dir).unwrap()[0];
        assert!(record.retry_state.is_none());
        assert_eq!(record.parsed_next_run().unwrap(), Some(at(12, 45)));

        fs::remove_dir_all(dir).unwrap();
    }

    fn stage_retry(dir: &Path) -> DueAutomation {
        save_automation(dir, retry_automation("job", 15, 2, 1), at(12, 0)).unwrap();
        let first = claim_due_automations(dir, at(12, 15)).unwrap().remove(0);
        fail_attempt(dir, &first, at(12, 15)).unwrap().unwrap();
        let retry = claim_due_automations(dir, at(12, 16)).unwrap().remove(0);
        assert_eq!(retry.retry_attempt, Some(1));
        assert_eq!(retry.scheduled_for, at(12, 15));
        retry
    }

    #[test]
    fn stale_disable_neither_recreates_a_plan_nor_cancels_replacement_work() {
        let dir = test_dir();
        let original = automation("job", 15, true);
        let disabled = automation("job", 15, false);
        let target = save_if_unchanged(&dir, original, None, at(12, 0))
            .unwrap()
            .target();
        delete_automation(&dir, "job").unwrap();
        let pause = || save_if_unchanged(&dir, disabled.clone(), Some(&target), at(12, 16));
        assert!(pause().is_err());
        assert!(list_automations(&dir).unwrap().is_empty());

        let retry = stage_retry(&dir);
        assert!(pause().is_err());
        assert!(save_if_unchanged(&dir, disabled, None, at(12, 16)).is_err());
        assert_eq!(attempt_status(&dir, &retry), "pending");
        assert_eq!(
            list_automations(&dir).unwrap()[0].automation,
            retry.automation
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disable_ignores_clock_progress_and_only_cancels_work_before_start() {
        for running in [false, true] {
            let dir = test_dir();
            let original = retry_automation("job", 15, 2, 1);
            let retry = stage_retry(&dir);
            if running {
                assert!(begin_attempt_with_clock(&dir, &retry, || at(12, 16)).unwrap());
            }
            let mut disabled = original.clone();
            disabled.enabled = false;
            let target = list_for_editor(&dir).unwrap()[0].target();
            let saved = save_if_unchanged(&dir, disabled, Some(&target), at(12, 16))
                .unwrap()
                .record;
            assert_eq!(
                (saved.next_run_at.as_ref(), saved.retry_state.as_ref()),
                (None, None)
            );
            if running {
                assert_eq!(attempt_status(&dir, &retry), "running");
                assert!(
                    finish_attempt(&dir, &retry, AttemptOutcome::Failed, at(12, 17))
                        .unwrap()
                        .is_none()
                );
            } else {
                assert_eq!(attempt_status(&dir, &retry), "cancelled");
            }
            assert!(claim_due_automations(&dir, at(13, 0)).unwrap().is_empty());
            assert_eq!(list_automations(&dir).unwrap(), vec![saved]);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn identical_recreation_rejects_both_old_writes_and_preserves_pending_work() {
        let dir = test_dir();
        let plan = retry_automation("job", 15, 2, 1);
        let first = save_if_unchanged(&dir, plan.clone(), None, at(12, 0)).unwrap();
        let old = first.target();
        delete_if_unchanged(&dir, &old).unwrap();
        let retry = stage_retry(&dir);
        let replacement = list_for_editor(&dir).unwrap().remove(0);
        assert_eq!(replacement.record.automation, plan);
        assert_ne!(replacement.revision, old.revision);
        let mut paused = plan;
        paused.enabled = false;
        assert!(save_if_unchanged(&dir, paused, Some(&old), at(12, 16)).is_err());
        assert!(delete_if_unchanged(&dir, &old).is_err());
        assert_eq!(
            list_for_editor(&dir).unwrap()[0].target(),
            replacement.target()
        );
        assert_eq!(attempt_status(&dir, &retry), "pending");
        delete_if_unchanged(&dir, &replacement.target()).unwrap();
        assert_eq!(attempt_status(&dir, &retry), "cancelled");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn editor_revision_survives_clock_and_retry_changes_without_entering_record_json() {
        let dir = test_dir();
        let plan = retry_automation("job", 15, 2, 1);
        let saved = save_if_unchanged(&dir, plan.clone(), None, at(12, 0)).unwrap();
        let target = saved.target();
        let wire = serde_json::to_value(&saved).unwrap();
        assert_eq!(wire["revision"], target.revision);
        assert_eq!(wire["workflowId"], plan.workflow_id);
        assert_eq!(serde_json::from_value::<EditTarget>(wire).unwrap(), target);
        let first = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        fail_attempt(&dir, &first, at(12, 15)).unwrap();
        let projected = list_for_editor(&dir).unwrap().remove(0);
        assert_ne!(saved.record.next_run_at, projected.record.next_run_at);
        assert!(projected.record.retry_state.is_some());
        assert_eq!(projected.target(), target);
        let same = save_if_unchanged(&dir, plan, Some(&target), at(12, 16)).unwrap();
        assert_eq!(same.target(), target);
        let raw: String = open_store(&dir)
            .unwrap()
            .query_row("SELECT record FROM automations WHERE id='job'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(!raw.contains("revision") && !raw.contains("retryState"));
        delete_if_unchanged(&dir, &target).unwrap();
        assert!(list_for_editor(&dir).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    fn attempt_status(dir: &Path, claim: &DueAutomation) -> String {
        open_store(dir)
            .unwrap()
            .query_row(
                "SELECT status FROM attempts WHERE id=?1",
                [&claim.occurrence_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn restart_supersedes_pending_retry_only_when_regular_is_due() {
        let dir = test_dir();
        let owner = try_scheduler_lock(&dir).unwrap();
        let retry = stage_retry(&dir);
        assert_eq!(
            claim_due_automations(&dir, at(12, 29)).unwrap(),
            vec![retry.clone()]
        );
        let owner = hand_off_owner(&dir, owner);
        assert_eq!(recover_interrupted(&dir).unwrap(), 0);
        let resumed = claim_due_automations(&dir, at(12, 31)).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].retry_attempt, None);
        assert_eq!(resumed[0].scheduled_for, at(12, 30));
        assert_eq!(attempt_status(&dir, &retry), "cancelled");
        assert!(!begin_attempt_with_clock(&dir, &retry, || at(12, 31)).unwrap());
        assert_eq!(
            list_automations(&dir).unwrap()[0]
                .parsed_next_run()
                .unwrap(),
            Some(at(12, 45))
        );
        // A normal pending occurrence still survives a later schedule boundary.
        assert_eq!(claim_due_automations(&dir, at(12, 47)).unwrap(), resumed);
        drop(owner);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replacing_pending_retry_rolls_back_if_regular_enqueue_fails() {
        let dir = test_dir();
        let retry = stage_retry(&dir);
        let db = open_store(&dir).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_regular BEFORE INSERT ON attempts
            WHEN NEW.attempt=0 BEGIN SELECT RAISE(ABORT,'regular enqueue failure'); END",
        )
        .unwrap();
        assert!(claim_due_automations(&dir, at(12, 30)).is_err());
        assert_eq!(attempt_status(&dir, &retry), "pending");
        assert_eq!(
            list_automations(&dir).unwrap()[0]
                .parsed_next_run()
                .unwrap(),
            Some(at(12, 30))
        );
        db.execute_batch("DROP TRIGGER reject_regular").unwrap();
        drop(db);
        let resumed = claim_due_automations(&dir, at(12, 30)).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].scheduled_for, at(12, 30));
        assert_eq!(attempt_status(&dir, &retry), "cancelled");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retry_waiting_for_worker_cannot_start_at_regular_deadline() {
        let dir = test_dir();
        let retry = stage_retry(&dir);
        // No intervening scan: all workers were busy from 12:16 to 12:30.
        assert!(start_next(&dir, || at(12, 30)).unwrap().is_none());
        assert_eq!(attempt_status(&dir, &retry), "pending");
        assert_eq!(scan_due(&dir, at(12, 30), 4).unwrap(), 1);
        let normal = start_next(&dir, || at(12, 30)).unwrap().unwrap();
        assert_eq!(normal.retry_attempt, None);
        assert_eq!(normal.scheduled_for, at(12, 30));
        assert_eq!(attempt_status(&dir, &retry), "cancelled");
        assert_eq!(attempt_status(&dir, &normal), "running");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn running_retry_blocks_regular_until_recovery_and_is_never_replayed() {
        let dir = test_dir();
        let owner = try_scheduler_lock(&dir).unwrap();
        let retry = stage_retry(&dir);
        assert!(begin_attempt_with_clock(&dir, &retry, || at(12, 29)).unwrap());
        assert!(claim_due_automations(&dir, at(12, 30)).unwrap().is_empty());
        assert_eq!(attempt_status(&dir, &retry), "running");
        let owner = hand_off_owner(&dir, owner);
        assert_eq!(recover_interrupted(&dir).unwrap(), 1);
        let resumed = claim_due_automations(&dir, at(12, 31)).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].scheduled_for, at(12, 30));
        assert_eq!(resumed[0].retry_attempt, None);
        assert_eq!(attempt_status(&dir, &retry), "indeterminate");
        drop(owner);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_execution_cannot_attach_retry_to_an_edited_definition() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job-1", 15, 2, 1), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap();

        assert!(begin_attempt(&dir, &claim[0]).unwrap());
        let mut edited = retry_automation("job-1", 30, 2, 1);
        edited.workflow_id = "workflow-2".to_string();
        save_automation(&dir, edited, at(12, 16)).unwrap();

        assert!(
            finish_attempt(&dir, &claim[0], AttemptOutcome::Failed, at(12, 16))
                .unwrap()
                .is_none()
        );
        assert!(list_automations(&dir).unwrap()[0].retry_state.is_none());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_validates_discarded_rows_before_staging_any_work() {
        let dir = test_dir();
        let id = "时".repeat(42) + "ab"; // 128 bytes, not characters
        save_automation(&dir, automation("a", 15, true), at(12, 0)).unwrap();
        save_automation(&dir, automation(&id, 60, true), at(12, 0)).unwrap();
        assert!(
            save_automation(&dir, automation(&format!("{id}c"), 60, false), at(12, 0)).is_err()
        );
        let db = open_store(&dir).unwrap();
        let (mut row, generation) = read_record(&db, &id).unwrap().unwrap();
        row.automation.enabled = false;
        row.next_run_at = Some("broken".into());
        put_record(&db, &row, &generation).unwrap();
        assert!(scan_due(&dir, at(12, 15), 4).is_err());
        assert!(list_for_editor(&dir).is_err());
        assert!(pending(&db, at(12, 15), 4).unwrap().is_empty());
        row.next_run_at = None;
        row.automation.enabled = true;
        put_record(&db, &row, &generation).unwrap();
        assert_eq!(scan_due(&dir, at(12, 15), 4).unwrap(), 1);
        assert_eq!(pending(&db, at(12, 15), 4).unwrap()[0].automation.id, "a");
        let rows = list_for_editor(&dir).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].revision, generation);
        assert_eq!(rows[1].record.parsed_next_run().unwrap(), Some(at(13, 15)));
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disabled_automation_is_never_claimed() {
        let dir = test_dir();
        save_automation(&dir, automation("job-1", 15, false), at(12, 0)).unwrap();
        assert!(claim_due_automations(&dir, at(13, 0)).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_legacy_file_is_not_reimported_after_database_migration() {
        let dir = test_dir();
        let valid = save_automation(&dir, automation("valid", 15, true), at(12, 0)).unwrap();
        fs::write(dir.join("broken.json"), "{not-json").unwrap();
        assert_eq!(list_automations(&dir).unwrap(), vec![valid]);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn pending_survives_restart_running_does_not_replay() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job", 15, 2, 1), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        let owner = try_scheduler_lock(&dir).unwrap();
        assert!(try_scheduler_lock(&dir).is_err());
        assert_eq!(recover_interrupted(&dir).unwrap(), 0);
        let owner = hand_off_owner(&dir, owner);
        assert_eq!(
            claim_due_automations(&dir, at(12, 16)).unwrap(),
            vec![claim.clone()]
        );
        assert!(begin_attempt(&dir, &claim).unwrap());
        let _owner = hand_off_owner(&dir, owner);
        assert_eq!(recover_interrupted(&dir).unwrap(), 1);
        assert!(claim_due_automations(&dir, at(12, 16)).unwrap().is_empty());
        assert!(list_automations(&dir).unwrap()[0].retry_state.is_none());
        assert_eq!(attempt_status(&dir, &claim), "indeterminate");
        assert!(finish_attempt(&dir, &claim, AttemptOutcome::Completed, at(12, 17)).is_err());
        drop(_owner);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn later_write_failure_rolls_back_all_advancement_and_pending_attempts() {
        let dir = test_dir();
        save_automation(&dir, automation("a", 15, true), at(12, 0)).unwrap();
        save_automation(&dir, automation("z", 15, true), at(12, 0)).unwrap();
        let db = open_store(&dir).unwrap();
        db.execute_batch(
            "CREATE TRIGGER inject_failure BEFORE UPDATE ON automations
            WHEN NEW.id='z' BEGIN SELECT RAISE(ABORT,'injected later write failure'); END",
        )
        .unwrap();
        assert!(claim_due_automations(&dir, at(12, 15)).is_err());
        assert!(list_automations(&dir)
            .unwrap()
            .iter()
            .all(|r| r.parsed_next_run().unwrap() == Some(at(12, 15))));
        let count: i64 = db
            .query_row("SELECT count(*) FROM attempts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        db.execute_batch("DROP TRIGGER inject_failure").unwrap();
        assert_eq!(claim_due_automations(&dir, at(12, 15)).unwrap().len(), 2);
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn terminal_write_and_retry_intent_are_atomic() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job", 15, 2, 1), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        assert!(begin_attempt(&dir, &claim).unwrap());
        let db = open_store(&dir).unwrap();
        db.execute_batch(
            "CREATE TRIGGER inject_failure BEFORE INSERT ON attempts WHEN NEW.attempt>0
            BEGIN SELECT RAISE(ABORT,'retry write failure'); END",
        )
        .unwrap();
        assert!(finish_attempt(&dir, &claim, AttemptOutcome::Failed, at(12, 15)).is_err());
        assert_eq!(attempt_status(&dir, &claim), "running");
        assert!(list_automations(&dir).unwrap()[0].retry_state.is_none());
        db.execute_batch("DROP TRIGGER inject_failure").unwrap();
        assert!(
            finish_attempt(&dir, &claim, AttemptOutcome::Failed, at(12, 15))
                .unwrap()
                .is_some()
        );
        assert!(finish_attempt(&dir, &claim, AttemptOutcome::Failed, at(12, 15)).is_err());
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    fn legacy_record(dir: &Path, id: &str) -> PathBuf {
        let record = AutomationRecord {
            automation: automation(id, 15, true),
            next_run_at: Some(format_time(at(12, 15))),
            daily_slot: None,
            retry_state: None,
        };
        let path = dir.join(automation_file_name(id).unwrap());
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        path
    }

    #[test]
    fn legacy_import_all_or_nothing_and_never_reimported() {
        let dir = test_dir();
        let a = legacy_record(&dir, "a");
        let b = dir.join(automation_file_name("b").unwrap());
        fs::write(&b, "broken").unwrap();
        assert!(list_automations(&dir).is_err());
        let db = Connection::open(dir.join("automations.sqlite3")).unwrap();
        let version: i32 = db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 0);
        drop(db);
        legacy_record(&dir, "b");
        let before = fs::read(&a).unwrap();
        assert_eq!(list_automations(&dir).unwrap().len(), 2);
        delete_automation(&dir, "a").unwrap();
        assert!(!a.exists());
        assert_eq!(
            fs::read(dir.join("legacy-v1").join(a.file_name().unwrap())).unwrap(),
            before
        );
        assert_eq!(list_automations(&dir).unwrap().len(), 1);
        assert_eq!(list_automations(&dir).unwrap()[0].automation.id, "b");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn edited_pending_is_cancelled_and_aba_cannot_retry_old_running() {
        let dir = test_dir();
        let definition = retry_automation("job", 15, 2, 1);
        save_automation(&dir, definition.clone(), at(12, 0)).unwrap();
        let old = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        assert!(begin_attempt(&dir, &old).unwrap());
        save_automation(&dir, automation("job", 30, true), at(12, 16)).unwrap();
        save_automation(&dir, definition, at(12, 17)).unwrap();
        assert!(
            finish_attempt(&dir, &old, AttemptOutcome::Failed, at(12, 18))
                .unwrap()
                .is_none()
        );
        let new = claim_due_automations(&dir, at(12, 32)).unwrap().remove(0);
        assert_ne!(new.generation, old.generation);
        delete_automation(&dir, "job").unwrap();
        assert!(!begin_attempt(&dir, &new).unwrap());
        assert!(claim_due_automations(&dir, at(12, 33)).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "only run in the explicit crash-test subprocess"]
    fn crash_fixture_child() {
        let Some(path) = std::env::var_os("VOLO_CRASH_FIXTURE_DIR") else {
            return;
        };
        let dir = PathBuf::from(path);
        let _owner = try_scheduler_lock(&dir).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        if std::env::var("VOLO_CRASH_FIXTURE_RUNNING").as_deref() == Ok("yes") {
            assert!(begin_attempt(&dir, &claim).unwrap());
        }
        // Exits this test subprocess without dropping the OS lock/DB state.
        std::process::exit(17);
    }

    #[test]
    fn process_exit_releases_ownership_and_never_replays_running() {
        for running in [false, true] {
            let dir = test_dir();
            save_automation(&dir, automation("job", 15, true), at(12, 0)).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ai::automation::storage::tests::crash_fixture_child",
                    "--ignored",
                ])
                .env("VOLO_CRASH_FIXTURE_DIR", &dir)
                .env(
                    "VOLO_CRASH_FIXTURE_RUNNING",
                    if running { "yes" } else { "no" },
                )
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(17));
            let owner = try_scheduler_lock(&dir).unwrap();
            assert_eq!(recover_interrupted(&dir).unwrap(), usize::from(running));
            let claims = claim_due_automations(&dir, at(12, 16)).unwrap();
            assert_eq!(claims.len(), usize::from(!running));
            assert_eq!(
                list_automations(&dir).unwrap()[0]
                    .parsed_next_run()
                    .unwrap(),
                Some(at(12, 30))
            );
            drop(owner);
            fs::remove_dir_all(dir).unwrap();
        }
    }
    #[test]
    fn independent_connections_have_one_winner_for_pending_attempt() {
        use std::sync::{Arc, Barrier};
        let dir = test_dir();
        save_automation(&dir, automation("job", 15, true), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        let barrier = Arc::new(Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let dir = dir.clone();
                let claim = claim.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    begin_attempt(&dir, &claim).unwrap()
                })
            })
            .collect();
        let winners = workers
            .into_iter()
            .map(|w| usize::from(w.join().unwrap()))
            .sum::<usize>();
        assert_eq!(winners, 1);
        finish_attempt(&dir, &claim, AttemptOutcome::Completed, at(12, 15)).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_indeterminate_does_not_create_retry() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job", 15, 2, 1), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        assert!(begin_attempt(&dir, &claim).unwrap());
        assert!(
            finish_attempt(&dir, &claim, AttemptOutcome::Indeterminate, at(12, 15))
                .unwrap()
                .is_none()
        );
        assert!(claim_due_automations(&dir, at(12, 16)).unwrap().is_empty());
        assert!(list_automations(&dir).unwrap()[0].retry_state.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn owner_page_does_not_walk_the_journal_or_sort_the_owners_history() {
        let dir = test_dir();
        let db = open_store(&dir).unwrap();
        db.execute_batch(
            r#"WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<4096)
               INSERT INTO attempts(id,automation_id,generation,planned,due,attempt,definition,status)
               SELECT i, CASE WHEN i<=12 THEN 'rare' ELSE 'hot' END, 'g', i, i, 0,
                 '{"workflowId":"w"}',
                 CASE i%6 WHEN 0 THEN 'pending' WHEN 1 THEN 'running' WHEN 2 THEN 'failed'
                          WHEN 3 THEN 'completed' WHEN 4 THEN 'indeterminate' ELSE 'cancelled' END
               FROM seq;"#,
        )
        .unwrap();
        for owner in ["rare", "hot", "missing"] {
            let mut stmt = db.prepare(&page_sql(true, false)).unwrap();
            let ids = stmt
                .query_map(params![i64::MAX, PAGE_SIZE + 1, owner], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            let end = match owner {
                "rare" => 12,
                "hot" => 4096,
                _ => 0,
            };
            let expected: Vec<_> = (1..=end)
                .rev()
                .take(PAGE_SIZE + 1)
                .map(|i| i.to_string())
                .collect();
            assert_eq!(ids, expected);
            // Count SQLite instructions, not wall time. Even one pass over
            // 4,096 keys would exceed this deliberately generous budget.
            let steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
            assert!(steps < 4096, "{owner}: {steps} SQLite steps");
        }
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scoped_pages_match_enqueued_attempts_across_statuses_and_id_reuse() {
        let dir = test_dir();
        let rare = "x' OR 1=1 --";
        for id in [rare, "hot"] {
            save_automation(&dir, automation(id, 1, true), at(12, 0)).unwrap();
        }
        let mut expected = Vec::new();
        for minute in 1..=28 {
            let now = at(12, minute);
            scan_due(&dir, now, 4).unwrap();
            while let Some(claim) = start_next(&dir, || now).unwrap() {
                let unknown = claim.automation.id == rare && minute % 2 == 1;
                let outcome = if unknown {
                    AttemptOutcome::Indeterminate
                } else {
                    AttemptOutcome::Completed
                };
                finish_attempt(&dir, &claim, outcome, now).unwrap();
                expected.push((claim.occurrence_id, claim.automation.id, unknown));
            }
            if minute == 24 {
                delete_automation(&dir, rare).unwrap();
            } else if minute == 27 {
                save_automation(&dir, automation(rare, 1, true), now).unwrap();
            }
        }
        for scope in [None, Some(rare), Some("hot"), Some("missing")] {
            for review in [false, true] {
                let matches = |id: &str| scope.is_none_or(|owner| owner == id);
                let ids: Vec<_> = expected
                    .iter()
                    .rev()
                    .filter(|(_, id, unknown)| matches(id) && (!review || *unknown))
                    .map(|(id, _, _)| id.clone())
                    .collect();
                let mut cursor = None;
                let mut seen = Vec::new();
                loop {
                    let page = list_attempts(&dir, scope, cursor.as_deref(), review).unwrap();
                    assert_eq!(
                        page.has_unknown,
                        expected
                            .iter()
                            .any(|(_, id, unknown)| matches(id) && *unknown)
                    );
                    seen.extend(page.items.into_iter().map(|row| row.id));
                    assert_eq!(page.next_before.is_some(), seen.len() < ids.len());
                    cursor = page.next_before;
                    if cursor.is_none() {
                        break;
                    }
                }
                assert_eq!(seen, ids);
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn journal_paginates_by_identity_and_does_not_hide_old_unknown_results() {
        let dir = test_dir();
        save_automation(&dir, automation("job", 1, true), at(12, 0)).unwrap();
        let mut ids = Vec::new();
        for minute in 1..=12 {
            let now = at(12, minute);
            assert_eq!(scan_due(&dir, now, 4).unwrap(), 1);
            let claim = start_next(&dir, || now).unwrap().unwrap();
            let outcome = if minute == 1 {
                AttemptOutcome::Indeterminate
            } else {
                AttemptOutcome::Completed
            };
            finish_attempt(&dir, &claim, outcome, now).unwrap();
            ids.push(claim.occurrence_id);
        }
        let page = list_attempts(&dir, Some("job"), None, false).unwrap();
        assert_eq!(page.items.len(), PAGE_SIZE);
        assert_eq!(page.items[0].id, ids[11]);
        assert!(page.has_unknown);
        let cursor = page.next_before.unwrap();
        assert_eq!(cursor, ids[2]);
        // A fresh insertion must neither repeat nor displace older items.
        scan_due(&dir, at(12, 13), 4).unwrap();
        let older = list_attempts(&dir, Some("job"), Some(&cursor), false).unwrap();
        assert_eq!(older.items.len(), 2);
        assert_eq!(older.items[0].id, ids[1]);
        assert_eq!(older.items[1].id, ids[0]);
        assert!(older.next_before.is_none());
        assert!(list_attempts(&dir, None, Some("missing"), false).is_err());
        let unrelated = list_attempts(&dir, Some("other"), None, false).unwrap();
        assert!(unrelated.items.is_empty());
        assert!(!unrelated.has_unknown);
        delete_automation(&dir, "job").unwrap();
        let review = list_attempts(&dir, None, None, true).unwrap();
        assert_eq!(review.items.len(), 1);
        assert_eq!(
            serde_json::to_value(&review.items[0]).unwrap(),
            serde_json::json!({
                "id":ids[0], "automationId":"job", "workflowId":"workflow-1",
                "scheduledFor":format_time(at(12,1)), "dueAt":format_time(at(12,1)),
                "attempt":0, "status":"indeterminate"
            })
        );
        assert!(!cancel_pending(&dir, "job", &ids[0]).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retry_can_be_cancelled_during_backoff_even_after_restart_and_unchanged_save() {
        for cancel in [false, true] {
            let dir = test_dir();
            let job = retry_automation("晨报", 15, 2, 5);
            save_automation(&dir, job.clone(), at(12, 0)).unwrap();
            let first = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
            let expected = fail_attempt(&dir, &first, at(12, 15)).unwrap().unwrap();
            let page = list_attempts(&dir, Some("晨报"), None, false).unwrap();
            assert_eq!(page.items.len(), 2);
            assert_eq!(page.items[1].id, first.occurrence_id);
            let retry = &page.items[0];
            assert_eq!(retry.status, "pending");
            assert_eq!(retry.attempt, 1);
            assert_eq!(retry.scheduled_for, format_time(at(12, 15)));
            assert_eq!(retry.due_at, format_time(at(12, 20)));
            assert_eq!(recover_interrupted(&dir).unwrap(), 0);
            assert_eq!(save_automation(&dir, job, at(12, 16)).unwrap(), expected);
            let idle = save_automation(&dir, automation("other", 60, true), at(12, 16)).unwrap();
            assert_eq!(list_automations(&dir).unwrap(), vec![idle, expected]);
            assert_eq!(scan_due(&dir, at(12, 16), 4).unwrap(), 0);
            if cancel {
                assert!(!cancel_pending(&dir, "other", &retry.id).unwrap());
                assert!(cancel_pending(&dir, "晨报", &retry.id).unwrap());
                assert!(!cancel_pending(&dir, "晨报", &retry.id).unwrap());
            }
            assert!(start_next(&dir, || at(12, 19)).unwrap().is_none());
            assert_eq!(scan_due(&dir, at(12, 20), 4).unwrap(), usize::from(!cancel));
            let started = start_next(&dir, || at(12, 20)).unwrap();
            assert!(list_automations(&dir).unwrap()[1].retry_state.is_none());
            if cancel {
                assert!(started.is_none());
            } else {
                let claim = started.unwrap();
                assert_eq!(claim.occurrence_id, retry.id);
                assert!(!cancel_pending(&dir, "晨报", &retry.id).unwrap());
                finish_attempt(&dir, &claim, AttemptOutcome::Completed, at(12, 20)).unwrap();
            }
            assert_eq!(scan_due(&dir, at(12, 30), 4).unwrap(), 1);
            let normal = start_next(&dir, || at(12, 30)).unwrap().unwrap();
            assert_eq!(normal.scheduled_for, at(12, 30));
            assert_eq!(normal.retry_attempt, None);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn legacy_retry_promotion_is_atomic_and_cannot_resurrect_after_cancellation() {
        for original in [None, Some(format_time(at(12, 15)))] {
            let dir = test_dir();
            let mut legacy =
                save_automation(&dir, retry_automation("job", 15, 2, 5), at(12, 15)).unwrap();
            legacy.retry_state = Some(AutomationRetryState {
                attempt: 1,
                retry_at: format_time(at(12, 20)),
                original_scheduled_for: original,
            });
            let db = open_store(&dir).unwrap();
            put_record(&db, &legacy, "legacy").unwrap();
            db.execute_batch(
                "CREATE TRIGGER reject_clear BEFORE UPDATE ON automations
                BEGIN SELECT RAISE(ABORT,'retain old intent'); END",
            )
            .unwrap();
            assert!(scan_due(&dir, at(12, 16), 4).is_err());
            assert_eq!(read_record(&db, "job").unwrap().unwrap().0, legacy);
            assert!(list_attempts(&dir, None, None, false)
                .unwrap()
                .items
                .is_empty());
            db.execute_batch("DROP TRIGGER reject_clear").unwrap();
            for minute in [16, 17] {
                assert_eq!(scan_due(&dir, at(12, minute), 4).unwrap(), 0);
                assert_eq!(list_automations(&dir).unwrap()[0], legacy);
            }
            assert!(read_record(&db, "job")
                .unwrap()
                .unwrap()
                .0
                .retry_state
                .is_none());
            drop(db);
            let page = list_attempts(&dir, None, None, false).unwrap();
            assert_eq!(page.items.len(), 1);
            assert!(cancel_pending(&dir, "job", &page.items[0].id).unwrap());
            assert_eq!(scan_due(&dir, at(12, 20), 4).unwrap(), 0);
            assert!(list_automations(&dir).unwrap()[0].retry_state.is_none());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn cancelling_a_queued_retry_preserves_lineage_and_next_regular_start() {
        let dir = test_dir();
        let retry = stage_retry(&dir);
        let page = list_attempts(&dir, None, None, false).unwrap();
        let row = &page.items[0];
        assert_eq!(row.id, retry.occurrence_id);
        assert_eq!(row.attempt, 1);
        assert_eq!(row.scheduled_for, format_time(at(12, 15)));
        assert_eq!(row.due_at, format_time(at(12, 16)));
        assert_eq!(row.status, "pending");
        assert_eq!(page.items[1].status, "failed");
        assert!(!cancel_pending(&dir, "other", &row.id).unwrap());
        assert!(cancel_pending(&dir, "job", &row.id).unwrap());
        assert!(!cancel_pending(&dir, "job", &row.id).unwrap());
        assert_eq!(attempt_status(&dir, &retry), "cancelled");
        assert!(start_next(&dir, || at(12, 16)).unwrap().is_none());
        assert_eq!(scan_due(&dir, at(12, 30), 4).unwrap(), 1);
        let regular = start_next(&dir, || at(12, 30)).unwrap().unwrap();
        assert_eq!(regular.retry_attempt, None);
        assert!(!cancel_pending(&dir, "job", &regular.occurrence_id).unwrap());
        assert_eq!(attempt_status(&dir, &regular), "running");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn admission_and_cancellation_race_has_exactly_one_winner() {
        let dir = test_dir();
        save_automation(&dir, automation("job", 15, true), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        let barrier = std::sync::Barrier::new(2);
        let (started, cancelled) = std::thread::scope(|s| {
            let admission = s.spawn(|| {
                barrier.wait();
                start_next(&dir, || at(12, 15)).unwrap().is_some()
            });
            barrier.wait();
            let cancelled = cancel_pending(&dir, "job", &claim.occurrence_id).unwrap();
            (admission.join().unwrap(), cancelled)
        });
        assert_ne!(started, cancelled);
        assert_eq!(
            attempt_status(&dir, &claim),
            if started { "running" } else { "cancelled" }
        );
        assert!(start_next(&dir, || at(12, 15)).unwrap().is_none());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn v2_upgrade_preserves_unbound_retries_and_stop_requests() {
        let dir = test_dir();
        let retry = stage_retry(&dir);
        save_automation(&dir, automation("other", 15, true), at(12, 0)).unwrap();
        scan_due(&dir, at(12, 15), 4).unwrap();
        let running = start_next(&dir, || at(12, 15)).unwrap().unwrap();
        assert!(request_stop(&dir, "other", &running.occurrence_id).unwrap());
        let page =
            || serde_json::to_value(list_attempts(&dir, None, None, false).unwrap()).unwrap();
        let before = page();
        let db = open_store(&dir).unwrap();
        db.execute_batch(
            "ALTER TABLE attempts DROP COLUMN workflow_changed;
            ALTER TABLE attempts DROP COLUMN retry_digest; PRAGMA user_version=2;",
        )
        .unwrap();
        drop(db);
        assert_eq!(page(), before);
        finish_attempt(&dir, &running, AttemptOutcome::Stopped, at(12, 15)).unwrap();
        assert_eq!(start_next(&dir, || at(12, 16)).unwrap(), Some(retry));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retry_digest_is_only_kept_while_pending_and_never_sent_to_the_editor() {
        for action in ["cancel", "expire", "edit", "delete", "start"] {
            let dir = test_dir();
            save_automation(&dir, retry_automation("job", 15, 2, 1), at(12, 0)).unwrap();
            scan_due(&dir, at(12, 15), 4).unwrap();
            let first = start_next(&dir, || at(12, 15)).unwrap().unwrap();
            assert!(
                finish_attempt(&dir, &first, AttemptOutcome::WorkflowChanged, at(12, 15)).is_err()
            );
            finish_attempt(&dir, &first, AttemptOutcome::FailedOn([73; 32]), at(12, 15)).unwrap();
            let pending = || {
                open_store(&dir)
                    .unwrap()
                    .query_row("SELECT count(retry_digest) FROM attempts", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .unwrap()
            };
            assert_eq!(pending(), 1);
            let page = list_attempts(&dir, None, None, false).unwrap();
            let fields = serde_json::to_value(&page.items[0]).unwrap();
            assert_eq!(fields.as_object().unwrap().len(), 7);
            assert!(!serde_json::to_string(&list_for_editor(&dir).unwrap())
                .unwrap()
                .contains("igest"));
            match action {
                "cancel" => assert!(cancel_pending(&dir, "job", &page.items[0].id).unwrap()),
                "expire" => {
                    scan_due(&dir, at(12, 30), 4).unwrap();
                }
                "edit" => {
                    save_automation(&dir, automation("job", 20, true), at(12, 15)).unwrap();
                }
                "delete" => delete_automation(&dir, "job").unwrap(),
                _ => {
                    let retry = start_next(&dir, || at(12, 16)).unwrap().unwrap();
                    assert_eq!(retry.retry_digest, Some(vec![73; 32]));
                    assert!(request_stop(&dir, "job", &retry.occurrence_id).unwrap());
                    finish_attempt(&dir, &retry, AttemptOutcome::WorkflowChanged, at(12, 16))
                        .unwrap();
                    let latest = &list_attempts(&dir, None, None, false).unwrap().items[0];
                    assert!(latest.workflow_changed && latest.stop_requested);
                }
            }
            assert_eq!(pending(), 0, "{action}");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn v1_upgrade_preserves_pending_attempts_and_concurrent_openers() {
        let dir = test_dir();
        save_automation(&dir, automation("job", 15, true), at(12, 0)).unwrap();
        let claim = claim_due_automations(&dir, at(12, 15)).unwrap().remove(0);
        let before = list_automations(&dir).unwrap();
        // Recreate the exact previous schema, including the two queue indexes.
        open_store(&dir)
            .unwrap()
            .execute_batch(
                "ALTER TABLE attempts DROP COLUMN workflow_changed;
                 ALTER TABLE attempts DROP COLUMN retry_digest;
                 ALTER TABLE attempts DROP COLUMN stop_requested; PRAGMA user_version=1;",
            )
            .unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    barrier.wait();
                    let page = list_attempts(&dir, None, None, false).unwrap();
                    assert_eq!(page.items.len(), 1);
                    assert_eq!(page.items[0].id, claim.occurrence_id);
                    assert!(!page.items[0].stop_requested);
                });
            }
        });
        assert_eq!(list_automations(&dir).unwrap(), before);
        assert!(!request_stop(&dir, "job", &claim.occurrence_id).unwrap());
        assert_eq!(start_next(&dir, || at(12, 15)).unwrap(), Some(claim));
        let db = open_store(&dir).unwrap();
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        db.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(open_store(&dir).is_err());
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))
                .unwrap(),
            SCHEMA_VERSION + 1
        );
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stop_request_survives_a_crash_without_claiming_success_or_crossing_id_reuse() {
        let dir = test_dir();
        let job = automation("job", 15, true);
        save_automation(&dir, job.clone(), at(12, 0)).unwrap();
        scan_due(&dir, at(12, 15), 4).unwrap();
        let (first, gate) = admit_next(&dir, || at(12, 15)).unwrap().unwrap();
        let id = &first.occurrence_id;
        assert!(!request_stop(&dir, "other", id).unwrap());
        assert!(!gate.requested().unwrap());
        assert!(finish_attempt(&dir, &first, AttemptOutcome::Stopped, at(12, 15)).is_err());
        assert!(request_stop(&dir, "job", id).unwrap());
        assert!(!request_stop(&dir, "job", id).unwrap());
        assert!(gate.requested().unwrap());
        let page = serde_json::to_value(list_attempts(&dir, None, None, false).unwrap()).unwrap();
        assert_eq!(page["items"][0]["stopRequested"], true);
        assert_eq!(page["items"][0]["status"], "running");
        drop(gate);
        assert_eq!(recover_interrupted(&dir).unwrap(), 1);
        assert_eq!(attempt_status(&dir, &first), "indeterminate");
        delete_automation(&dir, "job").unwrap();
        save_automation(&dir, job, at(12, 16)).unwrap();
        scan_due(&dir, at(12, 31), 4).unwrap();
        let (second, gate) = admit_next(&dir, || at(12, 31)).unwrap().unwrap();
        assert_ne!(id, &second.occurrence_id);
        assert!(!request_stop(&dir, "job", id).unwrap());
        assert!(!gate.requested().unwrap());
        finish_attempt(&dir, &second, AttemptOutcome::Completed, at(12, 31)).unwrap();
        assert!(gate.requested().is_err());
        drop(gate);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn terminal_failure_racing_stop_cannot_accept_stop_and_enqueue_retry() {
        let dir = test_dir();
        save_automation(&dir, retry_automation("job", 15, 1, 1), at(12, 0)).unwrap();
        scan_due(&dir, at(12, 15), 4).unwrap();
        let claim = start_next(&dir, || at(12, 15)).unwrap().unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (accepted, scheduled) = std::thread::scope(|s| {
            let request = s.spawn(|| {
                barrier.wait();
                request_stop(&dir, "job", &claim.occurrence_id).unwrap()
            });
            barrier.wait();
            let retry = finish_attempt(&dir, &claim, AttemptOutcome::Failed, at(12, 15)).unwrap();
            (request.join().unwrap(), retry.is_some())
        });
        assert_ne!(accepted, scheduled);
        assert_eq!(attempt_status(&dir, &claim), "failed");
        assert_eq!(
            scan_due(&dir, at(12, 16), 4).unwrap(),
            usize::from(scheduled)
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
