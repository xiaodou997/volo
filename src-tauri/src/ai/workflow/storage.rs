use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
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
    if workflow_id.as_bytes().len() > MAX_PERSISTED_WORKFLOW_ID_BYTES {
        return Err(VoloError::Other(format!(
            "workflow id 过长，最多 {} 字节",
            MAX_PERSISTED_WORKFLOW_ID_BYTES
        )));
    }
    Ok(format!(
        "{}.json",
        URL_SAFE_NO_PAD.encode(workflow_id.as_bytes())
    ))
}

fn workflow_path(dir: &Path, workflow_id: &str) -> Result<PathBuf> {
    Ok(dir.join(workflow_file_name(workflow_id)?))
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

    let temp_path = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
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

pub fn save_workflow(dir: &Path, workflow: &Workflow) -> Result<()> {
    validate_workflow(workflow)?;
    fs::create_dir_all(dir)?;
    harden_dir(dir)?;

    let path = workflow_path(dir, &workflow.id)?;
    let content = serde_json::to_vec_pretty(workflow)?;
    write_workflow_file(&path, &content, |from, to| fs::rename(from, to))
}

/// 按 id 读取单个已保存 Workflow，并重新执行结构校验。
pub fn load_workflow(dir: &Path, workflow_id: &str) -> Result<Workflow> {
    let path = workflow_path(dir, workflow_id)?;
    if !path.is_file() {
        return Err(VoloError::NotFound(format!("workflow: {}", workflow_id)));
    }

    let content = fs::read_to_string(path)?;
    let workflow: Workflow = serde_json::from_str(&content)?;
    validate_workflow(&workflow)?;
    Ok(workflow)
}

/// 列出所有可读取的 Workflow。
///
/// 单个损坏/旧格式文件不会让整个列表不可用；记录 warning 后跳过，方便用户仍能管理其余定义。
pub fn list_workflows(dir: &Path) -> Result<Vec<Workflow>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut workflows = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }

        let workflow = match fs::read_to_string(&path)
            .map_err(VoloError::from)
            .and_then(|content| serde_json::from_str::<Workflow>(&content).map_err(VoloError::from))
            .and_then(|workflow| {
                validate_workflow(&workflow)?;
                Ok(workflow)
            }) {
            Ok(workflow) => workflow,
            Err(error) => {
                tracing::warn!(path = %path.display(), "skip invalid workflow file: {}", error);
                continue;
            }
        };
        workflows.push(workflow);
    }

    workflows.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(workflows)
}

pub fn delete_workflow(dir: &Path, workflow_id: &str) -> Result<()> {
    let path = workflow_path(dir, workflow_id)?;
    if !path.is_file() {
        return Err(VoloError::NotFound(format!("workflow: {}", workflow_id)));
    }
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_cannot_replace_a_directory_and_leaves_no_temp() {
        let dir = test_dir();
        let item = workflow("daily", "Example");
        let path = workflow_path(&dir, &item.id).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(save_workflow(&dir, &item), Err(VoloError::Io(_))));
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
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
}
