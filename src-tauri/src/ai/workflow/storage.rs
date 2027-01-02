use std::collections::hash_map::{Entry, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

use crate::error::{Result, VoloError};

use super::{validate_workflow, Workflow};

const MAX_PERSISTED_WORKFLOW_ID_BYTES: usize = 128;

/// Workflow 定义目录：`app_data_dir/workflows/`。
pub fn workflows_dir(app: &AppHandle) -> Result<PathBuf> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|error| VoloError::Other(format!("app_data_dir unavailable: {}", error)))?
        .join("workflows"))
}

/// 用户提供的 workflow id 不直接作为文件名，避免目录穿越和平台非法字符。
fn workflow_file_name(workflow_id: &str) -> Result<String> {
    if workflow_id.len() > MAX_PERSISTED_WORKFLOW_ID_BYTES {
        return Err(VoloError::Other(format!(
            "workflow id 过长，最多 {} 字节",
            MAX_PERSISTED_WORKFLOW_ID_BYTES
        )));
    }

    // RFC 4648 Base32，无填充、单一大小写。额外的点让新旧文件名不可能重合。
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut name = String::with_capacity(7 + (workflow_id.len() * 8).div_ceil(5));
    name.push_str("w.");
    let mut buffer = 0u16;
    let mut bits = 0;
    for byte in workflow_id.bytes() {
        buffer = (buffer << 8) | u16::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            name.push(ALPHABET[usize::from((buffer >> bits) & 31)] as char);
        }
    }
    if bits > 0 {
        name.push(ALPHABET[usize::from((buffer << (5 - bits)) & 31)] as char);
    }
    name.push_str(".json");
    Ok(name)
}

fn workflow_path(dir: &Path, workflow_id: &str) -> Result<PathBuf> {
    Ok(dir.join(workflow_file_name(workflow_id)?))
}

fn legacy_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.json", URL_SAFE_NO_PAD.encode(id.as_bytes())))
}

/// The renderer never chooses the revision stored on disk. Compare the
/// exact bytes (including edits outside Volo) from the same read we parse.
#[derive(Debug, Serialize)]
pub struct EditorRecord {
    #[serde(flatten)]
    pub workflow: Workflow,
    pub revision: String,
}

struct Snapshot {
    workflow: Workflow,
    bytes: Vec<u8>,
}

fn revision(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn read_definition(path: &Path) -> Result<Option<Snapshot>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(meta) if !meta.is_file() => {
            return Err(std::io::Error::other("工作流路径不是普通文件").into());
        }
        Ok(_) => {}
    }
    let bytes = fs::read(path)?;
    Ok(Some(Snapshot {
        workflow: serde_json::from_slice(&bytes)?,
        bytes,
    }))
}

// 旧路径在不区分大小写的卷上可能命中别的编号。能确认是这种情况时，
// 视作该编号在旧格式下不存在；其他编号不符的文件留待人工核对。
fn read_for_id(dir: &Path, path: &Path, id: &str) -> Result<Option<Snapshot>> {
    let Some(record) = read_definition(path)? else {
        return Ok(None);
    };
    if record.workflow.id == id {
        return Ok(Some(record));
    }
    if legacy_path(dir, &record.workflow.id)
        .as_os_str()
        .eq_ignore_ascii_case(path.as_os_str())
    {
        return Ok(None);
    }
    Err(VoloError::Other("工作流文件与编号不符，已保留原件".into()))
}

/// 只为新编号生成新格式文件。旧定义就地更新，不在读取时迁移。
fn resolve(dir: &Path, id: &str) -> Result<(PathBuf, Option<Snapshot>)> {
    let path = workflow_path(dir, id)?;
    let legacy = legacy_path(dir, id);
    let current = read_for_id(dir, &path, id);
    let previous = read_for_id(dir, &legacy, id);

    // 只有一份可解析时，使用它且保留损坏的另一份。两份都能解析时不猜新旧，
    // 否则删除一份后，调度器可能重新执行本应停用的另一份。
    match (current, previous) {
        (Ok(Some(_)), Ok(Some(_))) => Err(VoloError::Other(format!(
            "工作流 {id} 有两份定义，请先备份并将其中一份移出 workflows 目录"
        ))),
        (Ok(Some(new)), Ok(None) | Err(VoloError::Json(_))) => Ok((path, Some(new))),
        (Ok(None) | Err(VoloError::Json(_)), Ok(Some(old))) => Ok((legacy, Some(old))),
        (Ok(None), Ok(None)) => Ok((path, None)),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

#[cfg(unix)]
fn harden_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn harden_dir(_path: &Path) -> Result<()> {
    Ok(())
}

/// 只在临时文件写完后做一次同目录替换。即使 Windows 拒绝替换，
/// 也不能先删原件：调度器还要按原路径加载上一次保存的定义。
fn write_workflow_file(
    path: &Path,
    content: &[u8],
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let temp_path = path.with_file_name(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);

    let mut file = options.open(&temp_path)?;
    let written = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written.and_then(|()| replace(&temp_path, path)) {
        let _ = fs::remove_file(&temp_path);
        return Err(error.into());
    }

    // 尽力同步目录中的 rename 元数据；不支持目录 fsync 的文件系统不阻断保存。
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

// Never lock the JSON inode: the atomic replacement changes it. All Volo
// writers use this same stable file across processes and both name formats.
// Readers (including the scheduler) need no lock. Never unlink a live lock.
fn writer_lock(dir: &Path) -> Result<fs::File> {
    fs::create_dir_all(dir)?;
    harden_dir(dir)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".writer.lock"))?;
    file.lock()?;
    Ok(file)
}

fn target(dir: &Path, id: &str, expected: Option<&str>) -> Result<PathBuf> {
    let (path, current) = resolve(dir, id)?;
    match (expected, current) {
        (None, None) => Ok(path),
        (None, Some(_)) => Err(VoloError::Other(
            "该工作流编号已存在。请改用新编号，或先加载已有版本再编辑。".into(),
        )),
        (Some(key), Some(snapshot)) if key == revision(&snapshot.bytes) => Ok(path),
        _ => Err(VoloError::Other(
            "工作流已变更或删除，未写入。请刷新列表后重新选择，或改用新编号另存。".into(),
        )),
    }
}

/// No expected revision means create only. A fresh write ID distinguishes
/// identical replacements (including delete/recreate) without a sidecar.
/// It is ignored by Workflow deserialization and never affects execution.
pub(super) fn save_if_current(
    dir: &Path,
    workflow: Workflow,
    expected: Option<&str>,
) -> Result<EditorRecord> {
    #[derive(Serialize)]
    struct Stored<'a> {
        #[serde(flatten)]
        workflow: &'a Workflow,
        #[serde(rename = "_voloWriteId")]
        write_id: uuid::Uuid,
    }

    validate_workflow(&workflow)?;
    let content = serde_json::to_vec_pretty(&Stored {
        workflow: &workflow,
        write_id: uuid::Uuid::new_v4(),
    })?;
    let revision = revision(&content);
    let _guard = writer_lock(dir)?;
    let path = target(dir, &workflow.id, expected)?;
    write_workflow_file(&path, &content, |from, to| fs::rename(from, to))?;
    Ok(EditorRecord { workflow, revision })
}

pub(super) fn delete_if_current(dir: &Path, id: &str, expected: &str) -> Result<()> {
    let _guard = writer_lock(dir)?;
    fs::remove_file(target(dir, id, Some(expected))?)?;
    Ok(())
}

/// 按 id 读取单个已保存 Workflow，并重新执行结构校验。
pub fn load_workflow(dir: &Path, workflow_id: &str) -> Result<Workflow> {
    let (_, snapshot) = resolve(dir, workflow_id)?;
    let workflow = snapshot
        .ok_or_else(|| VoloError::NotFound(format!("workflow: {workflow_id}")))?
        .workflow;
    validate_workflow(&workflow)?;
    Ok(workflow)
}

/// 列出所有可读取的 Workflow。
///
/// 只列出可按编号定位的定义。单个损坏、错放或重复的文件不影响其余工作流。
pub(super) fn list_for_editor(dir: &Path) -> Result<Vec<EditorRecord>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut unique = HashMap::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }

        let Snapshot { workflow, bytes } = match read_definition(&path) {
            Ok(Some(workflow)) => workflow,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(path = %path.display(), "skip invalid workflow file: {}", error);
                continue;
            }
        };
        let Ok(expected) = workflow_path(dir, &workflow.id) else {
            continue;
        };
        if path != expected && path != legacy_path(dir, &workflow.id) {
            tracing::warn!(path = %path.display(), "skip mismatched workflow filename");
            continue;
        }
        // 不依赖目录遍历顺序。重复编号不提供给编辑器或调度器选择。
        match unique.entry(workflow.id.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(Some(EditorRecord {
                    revision: revision(&bytes),
                    workflow,
                }));
            }
            Entry::Occupied(mut entry) => {
                tracing::warn!(path = %path.display(), "conflicting workflow definitions; both files preserved");
                entry.insert(None);
            }
        }
    }

    let mut workflows: Vec<_> = unique
        .into_values()
        .flatten()
        .filter(|record| {
            if let Err(error) = validate_workflow(&record.workflow) {
                tracing::warn!("skip invalid workflow: {}", error);
                return false;
            }
            true
        })
        .collect();
    workflows.sort_by(|a, b| {
        let (a, b) = (&a.workflow, &b.workflow);
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(workflows)
}

// Fixtures without an editor still exercise the checked writer.
#[cfg(test)]
pub fn save_workflow(dir: &Path, workflow: &Workflow) -> Result<()> {
    let (_, current) = resolve(dir, &workflow.id)?;
    let key = current.map(|s| revision(&s.bytes));
    save_if_current(dir, workflow.clone(), key.as_deref()).map(|_| ())
}

#[cfg(test)]
pub fn delete_workflow(dir: &Path, id: &str) -> Result<()> {
    let (_, current) = resolve(dir, id)?;
    let key = current.map(|s| revision(&s.bytes)).unwrap_or_default();
    delete_if_current(dir, id, &key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list_workflows(dir: &Path) -> Result<Vec<Workflow>> {
        Ok(list_for_editor(dir)?
            .into_iter()
            .map(|r| r.workflow)
            .collect())
    }

    fn entries_except_lock(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name() != ".writer.lock")
            .count()
    }

    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "volo-workflow-storage-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn workflow(id: &str, name: &str) -> Workflow {
        Workflow {
            id: id.to_string(),
            name: name.to_string(),
            steps: vec![super::super::WorkflowStep::Tool {
                id: "read".to_string(),
                name: "clipboard_read".to_string(),
                args: json!({}),
            }],
        }
    }

    #[test]
    fn editor_checks_exact_file_and_never_revives_an_old_revision() {
        for legacy in [true, false] {
            let dir = test_dir();
            let w = workflow(" job ", "Daily");
            let path = if legacy {
                legacy_path(&dir, &w.id)
            } else {
                workflow_path(&dir, &w.id).unwrap()
            };
            // Listing older files supplies an editor revision without migration.
            let original = serde_json::to_vec(&w).unwrap();
            fs::write(&path, &original).unwrap();
            let list = || list_for_editor(&dir).unwrap().pop().unwrap();
            let first = list().revision;
            assert_eq!(first, list().revision);
            assert_eq!(fs::read(&path).unwrap(), original);
            assert!(save_if_current(&dir, w.clone(), None).is_err());

            // Even an out-of-band change to whitespace invalidates this read.
            let mut external = original;
            external.push(b' ');
            fs::write(&path, &external).unwrap();
            assert!(save_if_current(&dir, w.clone(), Some(&first)).is_err());
            assert!(delete_if_current(&dir, &w.id, &first).is_err());
            assert_eq!(fs::read(&path).unwrap(), external);

            let old = list().revision;
            let saved = save_if_current(&dir, w.clone(), Some(&old)).unwrap();
            assert_ne!(saved.revision, old);
            assert_eq!(list().revision, saved.revision);
            assert_eq!(load_workflow(&dir, &w.id).unwrap(), w);
            assert!(path.is_file());
            assert!(delete_if_current(&dir, &w.id, &old).is_err());
            delete_if_current(&dir, &w.id, &saved.revision).unwrap();
            assert!(save_if_current(&dir, w.clone(), Some(&saved.revision)).is_err());
            assert!(list_for_editor(&dir).unwrap().is_empty());
            let recreated = save_if_current(&dir, w.clone(), None).unwrap();
            assert_ne!(saved.revision, recreated.revision);
            assert!(delete_if_current(&dir, &w.id, &saved.revision).is_err());
            assert!(
                save_if_current(&dir, workflow(&w.id, "Wrong"), Some(&saved.revision)).is_err()
            );
            assert_eq!(list().revision, recreated.revision);
            assert_eq!(load_workflow(&dir, &w.id).unwrap(), w);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn competing_editors_get_one_winner_for_create_update_and_delete() {
        for op in ["create", "update", "delete"] {
            let dir = test_dir();
            let base = (op != "create").then(|| {
                save_if_current(&dir, workflow("job", "initial"), None)
                    .unwrap()
                    .revision
            });
            let barrier = std::sync::Barrier::new(2);
            let save = |name| {
                barrier.wait();
                save_if_current(&dir, workflow("job", name), base.as_deref()).is_ok()
            };
            let (a, b) = std::thread::scope(|scope| {
                let writer = scope.spawn(|| save("first"));
                let other = if op == "delete" {
                    barrier.wait();
                    delete_if_current(&dir, "job", base.as_deref().unwrap()).is_ok()
                } else {
                    save("second")
                };
                (writer.join().unwrap(), other)
            });
            assert_ne!(a, b, "{op}");
            if op == "delete" && b {
                assert!(list_for_editor(&dir).unwrap().is_empty());
            } else {
                assert_eq!(
                    load_workflow(&dir, "job").unwrap().name,
                    if a { "first" } else { "second" }
                );
            }
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn encoded_filename_never_exposes_path_segments() {
        let name = workflow_file_name("../nested/workflow").unwrap();
        assert!(name.ends_with(".json"));
        assert!(!name.contains('/'));
        assert!(!name.contains(".."));
    }

    #[test]
    fn save_load_list_overwrite_and_delete_round_trip() {
        let dir = test_dir();
        let first = workflow("daily-note", "Daily Note");
        save_workflow(&dir, &first).unwrap();

        assert_eq!(load_workflow(&dir, "daily-note").unwrap(), first);
        let listed = list_workflows(&dir).unwrap();
        assert_eq!(listed, vec![first.clone()]);

        let mut updated = first.clone();
        updated.name = "Daily Note Updated".to_string();
        save_workflow(&dir, &updated).unwrap();
        assert_eq!(load_workflow(&dir, "daily-note").unwrap(), updated);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = fs::metadata(workflow_path(&dir, &updated.id).unwrap()).unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(list_workflows(&dir).unwrap(), vec![updated]);

        delete_workflow(&dir, "daily-note").unwrap();
        assert!(load_workflow(&dir, "daily-note").is_err());
        assert!(list_workflows(&dir).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_replace_keeps_previous_definition_readable_and_cleans_up_temp() {
        let dir = test_dir();
        let first = workflow("daily", "Original");
        save_workflow(&dir, &first).unwrap();
        let path = workflow_path(&dir, &first.id).unwrap();
        let original = fs::read(&path).unwrap();
        let bytes = serde_json::to_vec_pretty(&workflow("daily", "Replacement")).unwrap();

        let result = write_workflow_file(&path, &bytes, |temp, dest| {
            assert_eq!(dest, path);
            assert_eq!(temp.parent(), dest.parent());
            assert_eq!(fs::read(temp).unwrap(), bytes);
            assert_eq!(load_workflow(&dir, "daily").unwrap(), first);
            assert_eq!(list_workflows(&dir).unwrap(), vec![first.clone()]);
            Err(std::io::ErrorKind::PermissionDenied.into())
        });

        assert!(
            matches!(result, Err(VoloError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied)
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(entries_except_lock(&dir), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_cannot_replace_a_directory_and_leaves_no_temp() {
        let dir = test_dir();
        let item = workflow("daily", "Example");
        let path = workflow_path(&dir, &item.id).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(save_workflow(&dir, &item), Err(VoloError::Io(_))));
        // 保存入口现在会先核对身份，另外直测操作系统拒绝同目录替换的路径。
        let result = write_workflow_file(&path, b"test", |from, to| fs::rename(from, to));
        assert!(matches!(result, Err(VoloError::Io(_))));
        assert!(path.is_dir());
        assert_eq!(entries_except_lock(&dir), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_workflow_is_not_persisted() {
        let dir = test_dir();
        let invalid = Workflow {
            id: "invalid".to_string(),
            name: "Invalid".to_string(),
            steps: vec![],
        };
        assert!(save_workflow(&dir, &invalid).is_err());
        assert!(list_workflows(&dir).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_file_does_not_break_listing() {
        let dir = test_dir();
        let valid = workflow("valid", "Valid");
        save_workflow(&dir, &valid).unwrap();
        fs::write(dir.join("broken.json"), "{not-json").unwrap();

        assert_eq!(list_workflows(&dir).unwrap(), vec![valid]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn persisted_id_has_bounded_filename_length() {
        let id = "x".repeat(MAX_PERSISTED_WORKFLOW_ID_BYTES + 1);
        assert!(workflow_file_name(&id)
            .unwrap_err()
            .to_string()
            .contains("过长"));
    }

    #[test]
    fn new_names_separate_case_folded_legacy_ids_and_preserve_existing_files() {
        assert_eq!(workflow_file_name("foobar").unwrap(), "w.MZXW6YTBOI.json");
        for legacy in [true, false] {
            let dir = test_dir();
            let mut a = workflow("task-a", "A");
            let b = workflow("task-G", "B");
            let old = dir.join("dGFzay1h.json");
            assert_eq!(legacy_path(&dir, &a.id), old);
            assert_eq!(legacy_path(&dir, &b.id), dir.join("dGFzay1H.json"));
            assert!(!workflow_file_name(&a.id)
                .unwrap()
                .eq_ignore_ascii_case(&workflow_file_name(&b.id).unwrap()));
            if legacy {
                fs::write(&old, serde_json::to_vec(&a).unwrap()).unwrap();
            } else {
                save_workflow(&dir, &a).unwrap();
            }
            assert!(matches!(
                load_workflow(&dir, &b.id),
                Err(VoloError::NotFound(_))
            ));
            assert!(delete_workflow(&dir, &b.id).is_err());
            save_workflow(&dir, &b).unwrap();
            assert_eq!(load_workflow(&dir, &a.id).unwrap(), a);
            a.name = "A2".into();
            save_workflow(&dir, &a).unwrap();
            assert_eq!(load_workflow(&dir, &b.id).unwrap(), b);
            assert_eq!(list_workflows(&dir).unwrap(), vec![a.clone(), b.clone()]);
            assert_eq!(old.exists(), legacy);
            delete_workflow(&dir, &b.id).unwrap();
            assert_eq!(load_workflow(&dir, &a.id).unwrap(), a);
            assert!(load_workflow(&dir, &b.id).is_err());
            delete_workflow(&dir, &a.id).unwrap();
            assert_eq!(entries_except_lock(&dir), 0);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn legacy_alias_cannot_load_remove_or_overwrite_another_id_even_on_linux() {
        let dir = test_dir();
        let other = workflow("task-G", "G");
        let old = legacy_path(&dir, &other.id);
        let bytes = serde_json::to_vec(&workflow("task-a", "A")).unwrap();
        // 模拟文件系统通过另一种大小写找到了同一个旧文件。
        fs::write(&old, &bytes).unwrap();
        assert!(load_workflow(&dir, &other.id).is_err());
        assert!(delete_workflow(&dir, &other.id).is_err());
        save_workflow(&dir, &other).unwrap();
        assert_eq!(load_workflow(&dir, &other.id).unwrap(), other);
        delete_workflow(&dir, &other.id).unwrap();
        assert_eq!(fs::read(old).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_or_damaged_target_is_not_overwritten() {
        let dir = test_dir();
        let item = workflow("daily", "Daily");
        let path = workflow_path(&dir, &item.id).unwrap();
        for bytes in [
            serde_json::to_vec(&workflow("different", "Other")).unwrap(),
            b"{".to_vec(),
        ] {
            fs::write(&path, &bytes).unwrap();
            assert!(load_workflow(&dir, &item.id).is_err());
            assert!(delete_workflow(&dir, &item.id).is_err());
            assert!(save_workflow(&dir, &item).is_err());
            assert!(list_workflows(&dir).unwrap().is_empty());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duplicate_formats_never_reactivate_an_older_definition() {
        for old_first in [true, false] {
            let dir = test_dir();
            let id = "same-id";
            let old = legacy_path(&dir, id);
            let new = workflow_path(&dir, id).unwrap();
            let before = serde_json::to_vec(&workflow(id, "Before")).unwrap();
            let after = serde_json::to_vec(&workflow(id, "After")).unwrap();
            let mut files = [(&old, &before), (&new, &after)];
            if !old_first {
                files.reverse();
            }
            for (path, bytes) in files {
                fs::write(path, bytes).unwrap();
            }
            let valid = workflow("other", "Other");
            save_workflow(&dir, &valid).unwrap();
            assert!(load_workflow(&dir, id)
                .unwrap_err()
                .to_string()
                .contains("两份"));
            assert!(save_workflow(&dir, &workflow(id, "Changed")).is_err());
            assert!(delete_workflow(&dir, id).is_err());
            assert_eq!(fs::read(&old).unwrap(), before);
            assert_eq!(fs::read(&new).unwrap(), after);
            assert_eq!(list_workflows(&dir).unwrap(), vec![valid]);
            let (moved, name) = if old_first {
                (&old, "After")
            } else {
                (&new, "Before")
            };
            fs::rename(moved, dir.join("resolved.bak")).unwrap();
            assert_eq!(load_workflow(&dir, id).unwrap(), workflow(id, name));
            assert_eq!(list_workflows(&dir).unwrap().len(), 2);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn damaged_sibling_does_not_hide_a_valid_definition_or_get_replaced() {
        for legacy in [true, false] {
            let dir = test_dir();
            let item = workflow("id", "Original");
            let old = legacy_path(&dir, &item.id);
            let new = workflow_path(&dir, &item.id).unwrap();
            let (good, bad) = if legacy { (old, new) } else { (new, old) };
            fs::write(&good, serde_json::to_vec(&item).unwrap()).unwrap();
            fs::write(&bad, b"{").unwrap();
            assert_eq!(list_workflows(&dir).unwrap(), vec![item.clone()]);
            assert_eq!(load_workflow(&dir, &item.id).unwrap(), item);
            let updated = workflow("id", "Updated");
            save_workflow(&dir, &updated).unwrap();
            assert_eq!(load_workflow(&dir, &item.id).unwrap(), updated);
            delete_workflow(&dir, &item.id).unwrap();
            assert!(!good.exists());
            assert!(save_workflow(&dir, &updated).is_err());
            assert_eq!(fs::read(&bad).unwrap(), b"{");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn full_length_ids_round_trip_in_legacy_and_new_files() {
        for id in ["x".repeat(128), "记".repeat(42) + "aa"] {
            assert_eq!(id.len(), 128);
            for legacy in [true, false] {
                let dir = test_dir();
                let first = workflow(&id, "Before");
                let path = if legacy {
                    let old = dir.join(format!("{}.json", URL_SAFE_NO_PAD.encode(id.as_bytes())));
                    fs::write(&old, serde_json::to_vec(&first).unwrap()).unwrap();
                    old
                } else {
                    save_workflow(&dir, &first).unwrap();
                    workflow_path(&dir, &id).unwrap()
                };
                assert_eq!(load_workflow(&dir, &id).unwrap(), first);
                let bytes = serde_json::to_vec(&workflow(&id, "Pending")).unwrap();
                write_workflow_file(&path, &bytes, |temp, dest| {
                    let length = |p: &Path| p.file_name().unwrap().to_str().unwrap().len();
                    assert_eq!(length(dest), if legacy { 176 } else { 212 });
                    assert_eq!(length(temp), 41);
                    assert_eq!(temp.parent(), dest.parent());
                    assert_eq!(list_workflows(&dir).unwrap(), vec![first.clone()]);
                    fs::rename(temp, dest)
                })
                .unwrap();
                assert_eq!(load_workflow(&dir, &id).unwrap().name, "Pending");
                let updated = workflow(&id, "After");
                save_workflow(&dir, &updated).unwrap();
                assert_eq!(load_workflow(&dir, &id).unwrap(), updated);
                assert_eq!(list_workflows(&dir).unwrap(), vec![updated]);
                let before = fs::read(&path).unwrap();
                let too_long = id.clone() + "x";
                assert!(save_workflow(&dir, &workflow(&too_long, "Rejected")).is_err());
                assert!(load_workflow(&dir, &too_long).is_err());
                assert!(delete_workflow(&dir, &too_long).is_err());
                assert_eq!(fs::read(&path).unwrap(), before);
                delete_workflow(&dir, &id).unwrap();
                assert!(matches!(
                    load_workflow(&dir, &id),
                    Err(VoloError::NotFound(_))
                ));
                assert_eq!(entries_except_lock(&dir), 0);
                fs::remove_dir_all(dir).unwrap();
            }
        }
    }
}
