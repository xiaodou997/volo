//! Tool Registry
//! Agent 可调用的内置工具：每个工具映射一个 capability，执行前过权限引擎

use serde::Serialize;
use serde_json::{json, Value};
use tauri::AppHandle;
use tauri_plugin_clipboard_manager::ClipboardExt;
#[cfg(not(target_os = "macos"))]
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use crate::core::permission::{enforce_background, PermissionEngine};
use crate::error::{Result, VoloError};

/// Agent 调工具时在权限引擎中的身份
pub const AGENT_PRINCIPAL: &str = "agent:builtin";

mod text_preview;

// File lookup may itself wait for a volume. Keep it separate from the
// authorized read: no blocking thread is held during interactive approval.
async fn file_io(task: impl FnOnce() -> Result<String> + Send + 'static) -> Result<String> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|err| VoloError::Other(format!("文件读取任务未返回结果: {err}")))?
}

fn read_argument(args: &Value) -> Result<&str> {
    args.get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| VoloError::Other("fs_read 缺少必填参数 path".to_string()))
}

fn resolve_read_path(path: &str) -> Result<String> {
    let expanded = ToolRegistry::expand_tilde(path);
    let resolved = crate::api::fs::canonicalize_existing_plugin_path(&expanded)?;
    resolved
        .into_os_string()
        .into_string()
        .map_err(|_| VoloError::PermissionDenied("fs_read 无法准确表示目标路径".into()))
}

async fn read_approved_text(path: String) -> Result<String> {
    file_io(move || {
        // Fail closed on a changed canonical path after the pool wait.
        // This is a path check, not an atomic lock on a file identity.
        if resolve_read_path(&path)? != path {
            return Err(VoloError::PermissionDenied(
                "fs_read 目标路径已变更，请重新确认".into(),
            ));
        }
        Ok(text_preview::read(std::fs::File::open(path)?)?)
    })
    .await
}

// Match the approved frontmatter name, not the folder name. Unlike
// fs_read, an instruction body must reach the next step in full.
async fn read_approved_skill(dir: std::path::PathBuf, name: String) -> Result<String> {
    file_io(move || crate::ai::skill::load_skill_body(&dir, &name)).await
}

// File::create may have truncated the destination even if write_all
// fails on the very first byte. The final contents are not known. Keep
// open failures distinct. Don't put paths or payloads in the new error.
pub(super) fn write_opened_file(
    opened: std::io::Result<impl std::io::Write>,
    content: &str,
) -> Result<Value> {
    let mut file = opened?;
    file.write_all(content.as_bytes()).map_err(|error| {
        VoloError::OutcomeUnknown(format!(
            "写入失败（{}），目标文件可能已清空或只写入部分内容",
            error.kind()
        ))
    })?;
    Ok(Value::String(format!("写入 {} 字节", content.len())))
}

/// 工具执行时的交互模式。
///
/// Foreground 保持现有审批弹窗语义；Background 永不发审批事件，
/// Medium/High/Critical capability 必须已有持久化 Always 授权。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExecutionMode {
    Foreground,
    Background,
}

/// 工具描述（parameters 为 JSON Schema）
///
/// name/description 用 String：内置工具是静态字符串，
/// 插件工具在运行时由 manifest 动态生成（见 ai::plugin_tools）
#[derive(Debug, Clone, Serialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// 内置工具注册表
pub struct ToolRegistry;

impl ToolRegistry {
    /// 全部内置工具的规格
    pub fn specs() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "clipboard_read".to_string(),
                description: "读取系统剪贴板的文本内容".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                }),
            },
            ToolSpec {
                name: "fs_read".to_string(),
                description: "读取本地文本文件的内容（超长会截断）".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "文件的绝对路径",
                        },
                    },
                    "required": ["path"],
                }),
            },
            ToolSpec {
                name: "notification_show".to_string(),
                description: "发送一条系统通知".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "body": {
                            "type": "string",
                            "description": "通知正文",
                        },
                        "title": {
                            "type": "string",
                            "description": "通知标题（可选）",
                        },
                    },
                    "required": ["body"],
                }),
            },
            ToolSpec {
                name: "fs_write".to_string(),
                description: "将文本内容写入本地文件（覆盖已有内容）".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "文件的绝对路径（支持 ~ 开头的主目录简写）",
                        },
                        "content": {
                            "type": "string",
                            "description": "要写入的文本内容",
                        },
                    },
                    "required": ["path", "content"],
                }),
            },
            ToolSpec {
                name: "shell_open".to_string(),
                description: "用系统默认程序打开 URL 或本地文件/文件夹".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "target": {
                            "type": "string",
                            "description": "http(s) URL 或本地文件/文件夹路径",
                        },
                    },
                    "required": ["target"],
                }),
            },
            ToolSpec {
                name: "clipboard_write".to_string(),
                description: "把文本写入系统剪贴板".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "text": {
                            "type": "string",
                            "description": "要写入剪贴板的文本",
                        },
                    },
                    "required": ["text"],
                }),
            },
            ToolSpec {
                name: "skill_load".to_string(),
                description: "加载指定技能的完整指令（用户意图与某个可用技能匹配时调用）"
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "技能名（system prompt 中列出的可用技能之一）",
                        },
                    },
                    "required": ["name"],
                }),
            },
        ]
    }

    /// 工具名对应的 capability；未知名返回 None
    pub fn capability_of(name: &str) -> Option<&'static str> {
        match name {
            "clipboard_read" => Some("clipboard.read"),
            "fs_read" => Some("fs.read"),
            "notification_show" => Some("notification.show"),
            "fs_write" => Some("fs.write"),
            "shell_open" => Some("shell.open"),
            "clipboard_write" => Some("clipboard.write"),
            "skill_load" => Some("skill.read"),
            _ => None,
        }
    }

    /// 以 Agent 默认身份执行工具；保留现有调用语义。
    pub async fn execute(
        app: &AppHandle,
        engine: &PermissionEngine,
        name: &str,
        args: &Value,
    ) -> Result<Value> {
        Self::execute_as(app, engine, AGENT_PRINCIPAL, name, args).await
    }

    /// 以前台审批语义、指定 principal 执行工具。
    ///
    /// Agent 使用 `agent:builtin`，Workflow 使用 `workflow:<id>`，从而让 Session/Always
    /// 授权彼此隔离；实际 capability、resource 与底层执行逻辑保持完全一致。
    pub async fn execute_as(
        app: &AppHandle,
        engine: &PermissionEngine,
        principal: &str,
        name: &str,
        args: &Value,
    ) -> Result<Value> {
        Self::execute_as_mode(
            app,
            engine,
            principal,
            name,
            args,
            ToolExecutionMode::Foreground,
        )
        .await
    }

    /// 以后台无交互审批语义、指定 principal 执行工具。
    pub async fn execute_as_background(
        app: &AppHandle,
        engine: &PermissionEngine,
        principal: &str,
        name: &str,
        args: &Value,
    ) -> Result<Value> {
        Self::execute_as_mode(
            app,
            engine,
            principal,
            name,
            args,
            ToolExecutionMode::Background,
        )
        .await
    }

    async fn execute_as_mode(
        app: &AppHandle,
        engine: &PermissionEngine,
        principal: &str,
        name: &str,
        args: &Value,
        mode: ToolExecutionMode,
    ) -> Result<Value> {
        let capability = Self::capability_of(name)
            .ok_or_else(|| VoloError::NotFound(format!("tool: {}", name)))?;

        // 资源解析必须与实际 I/O 使用同一个路径，权限提示、预检和执行才能保持一致。
        let resource_owned = Self::execution_resource(name, args).await?;
        let resource = resource_owned.as_deref();

        match mode {
            ToolExecutionMode::Foreground => {
                engine.enforce(app, principal, capability, resource).await?
            }
            ToolExecutionMode::Background => {
                enforce_background(engine, principal, capability, resource)?
            }
        }

        match name {
            "clipboard_read" => {
                let text = app
                    .clipboard()
                    .read_text()
                    .map_err(|e| VoloError::Other(format!("Clipboard read failed: {}", e)))?;
                Ok(Value::String(text))
            }
            "fs_read" => {
                let path = resource_owned
                    .ok_or_else(|| VoloError::Other("fs_read 缺少必填参数 path".to_string()))?;
                read_approved_text(path).await.map(Value::String)
            }
            "notification_show" => {
                let body = args.get("body").and_then(Value::as_str).ok_or_else(|| {
                    VoloError::Other("notification_show 缺少必填参数 body".to_string())
                })?;
                let title = args.get("title").and_then(Value::as_str).unwrap_or("Volo");
                // macOS 走 UNUserNotificationCenter 原生桥（旧 NSUserNotification
                // 已移除）；失败会携带真实原因返回，而不是插件路径的静默 Ok。
                crate::api::notification::show_system_notification(app, title, body)?;
                Ok(Value::String(
                    "通知请求已提交，是否展示取决于系统通知设置".to_string(),
                ))
            }
            "fs_write" => {
                let path = resource_owned
                    .ok_or_else(|| VoloError::Other("fs_write 缺少必填参数 path".to_string()))?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| VoloError::Other("fs_write 缺少必填参数 content".to_string()))?;
                write_opened_file(std::fs::File::create(path), content)
            }
            "shell_open" => {
                let target = args.get("target").and_then(Value::as_str).ok_or_else(|| {
                    VoloError::Other("shell_open 缺少必填参数 target".to_string())
                })?;
                // http(s) 用 open_url，其余按本地路径用 open_path（先展开 `~`）
                if target.starts_with("http://") || target.starts_with("https://") {
                    app.opener()
                        .open_url(target, None::<String>)
                        .map_err(|e| VoloError::Other(format!("打开 URL 失败: {}", e)))?;
                } else {
                    let target = Self::expand_tilde(target);
                    app.opener()
                        .open_path(&target, None::<String>)
                        .map_err(|e| VoloError::Other(format!("打开路径失败: {}", e)))?;
                }
                Ok(Value::String(format!("已打开 {}", target)))
            }
            "clipboard_write" => {
                let text = args.get("text").and_then(Value::as_str).ok_or_else(|| {
                    VoloError::Other("clipboard_write 缺少必填参数 text".to_string())
                })?;
                app.clipboard()
                    .write_text(text)
                    .map_err(|e| VoloError::Other(format!("Clipboard write failed: {}", e)))?;
                Ok(Value::String("已写入剪贴板".to_string()))
            }
            "skill_load" => {
                let name = resource_owned
                    .ok_or_else(|| VoloError::Other("skill_load 缺少必填参数 name".to_string()))?;
                let dir = crate::ai::skill::skills_dir(app)?;
                read_approved_skill(dir, name).await.map(Value::String)
            }
            _ => unreachable!("capability_of 已过滤未知工具"),
        }
    }

    pub(crate) async fn execution_resource(name: &str, args: &Value) -> Result<Option<String>> {
        if name != "fs_read" {
            return Self::resource_for(name, args);
        }
        let path = read_argument(args)?.to_owned();
        file_io(move || resolve_read_path(&path)).await.map(Some)
    }

    /// 计算工具调用用于权限裁决的资源。
    ///
    /// fs_read 会先展开 ~ 并 canonicalize，随后实际 I/O 也使用同一路径；
    /// 其他现有工具保持原资源语义。预检复用此函数可避免“检查一个路径、执行另一个路径”。
    pub(crate) fn resource_for(name: &str, args: &Value) -> Result<Option<String>> {
        match name {
            "fs_read" => resolve_read_path(read_argument(args)?).map(Some),
            "fs_write" => Ok(args
                .get("path")
                .and_then(Value::as_str)
                .map(Self::expand_tilde)),
            "shell_open" => Ok(args
                .get("target")
                .and_then(Value::as_str)
                .map(Self::expand_tilde)),
            "skill_load" => Ok(args.get("name").and_then(Value::as_str).map(String::from)),
            _ => Ok(None),
        }
    }

    /// 展开路径开头的 `~` 为用户主目录（LLM 常传字面量 `~/...`，std::fs 不会展开）
    pub(crate) fn expand_tilde(path: &str) -> String {
        let home = if path == "~" {
            Some("")
        } else {
            path.strip_prefix("~/")
        };
        match home {
            Some(rest) => match dirs::home_dir() {
                Some(dir) if rest.is_empty() => dir.to_string_lossy().into_owned(),
                Some(dir) => dir.join(rest).to_string_lossy().into_owned(),
                None => path.to_string(),
            },
            None => path.to_string(),
        }
    }
}

/// 以 ToolRegistry 为底层的 ToolExecutor（生产环境用，见 ai::agent）
pub struct RegistryExecutor<'a> {
    pub app: &'a AppHandle,
    pub engine: &'a PermissionEngine,
}

impl crate::ai::agent::ToolExecutor for RegistryExecutor<'_> {
    fn execute<'a>(
        &'a self,
        name: &'a str,
        args: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move { ToolRegistry::execute(self.app, self.engine, name, &args).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expand_tilde() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(
            ToolRegistry::expand_tilde("~/Desktop/a.txt"),
            home.join("Desktop/a.txt").to_string_lossy()
        );
        assert_eq!(ToolRegistry::expand_tilde("~"), home.to_string_lossy());
        // 非 ~ 路径原样返回
        assert_eq!(ToolRegistry::expand_tilde("/tmp/a.txt"), "/tmp/a.txt");
        // 中间的 ~ 不展开
        assert_eq!(ToolRegistry::expand_tilde("/tmp/~x"), "/tmp/~x");
    }

    #[test]
    fn test_specs_are_well_formed() {
        let specs = ToolRegistry::specs();
        assert_eq!(specs.len(), 7);

        for spec in &specs {
            assert!(!spec.name.is_empty());
            assert!(!spec.description.is_empty());
            assert_eq!(spec.parameters["type"], "object");
            assert!(spec.parameters.get("properties").is_some());
            // 每个工具都映射到已注册的 capability
            assert!(ToolRegistry::capability_of(&spec.name).is_some());
        }

        assert_eq!(ToolRegistry::capability_of("fs_read"), Some("fs.read"));
        assert_eq!(ToolRegistry::capability_of("fs_write"), Some("fs.write"));
        assert_eq!(
            ToolRegistry::capability_of("shell_open"),
            Some("shell.open")
        );
        assert_eq!(
            ToolRegistry::capability_of("clipboard_write"),
            Some("clipboard.write")
        );
        assert!(ToolRegistry::capability_of("not_a_tool").is_none());
    }

    #[test]
    fn test_fs_read_required_params() {
        let specs = ToolRegistry::specs();
        let fs = specs.iter().find(|s| s.name == "fs_read").unwrap();
        assert_eq!(fs.parameters["required"], json!(["path"]));

        let notif = specs
            .iter()
            .find(|s| s.name == "notification_show")
            .unwrap();
        assert_eq!(notif.parameters["required"], json!(["body"]));
    }

    #[test]
    fn test_new_tools_required_params() {
        let specs = ToolRegistry::specs();
        let fs_write = specs.iter().find(|s| s.name == "fs_write").unwrap();
        assert_eq!(fs_write.parameters["required"], json!(["path", "content"]));

        let shell_open = specs.iter().find(|s| s.name == "shell_open").unwrap();
        assert_eq!(shell_open.parameters["required"], json!(["target"]));

        let clipboard_write = specs.iter().find(|s| s.name == "clipboard_write").unwrap();
        assert_eq!(clipboard_write.parameters["required"], json!(["text"]));
    }

    #[tokio::test]
    async fn skill_load_uses_the_exact_resource_and_preserves_full_instructions() {
        let dir = std::env::temp_dir().join(format!("volo-load-{}", uuid::Uuid::new_v4()));
        let folder = dir.join("different-folder");
        std::fs::create_dir_all(&folder).unwrap();
        let body = format!("{}\n最后一步。\n", "正文🙂".repeat(8000));
        let path = folder.join("SKILL.md");
        std::fs::write(&path, format!("---\nname: 周报\n---\n\n{body}")).unwrap();
        let args = json!({"name": "周报"});
        let name = ToolRegistry::execution_resource("skill_load", &args)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(name, "周报");
        assert_eq!(
            ToolRegistry::capability_of("skill_load"),
            Some("skill.read")
        );
        assert_eq!(
            read_approved_skill(dir.clone(), name.clone())
                .await
                .unwrap(),
            body
        );
        std::fs::write(path, "---\nname: 周报\n---\nupdated").unwrap();
        assert_eq!(
            read_approved_skill(dir.clone(), name).await.unwrap(),
            "updated"
        );
        assert!(matches!(
            read_approved_skill(dir.clone(), "different-folder".into()).await,
            Err(VoloError::NotFound(_))
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn fs_read_preview_uses_the_resolved_resource_and_exact_byte_count() {
        let dir = std::env::temp_dir().join(format!("volo-preview-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("input.txt");
        std::fs::write(&path, "汉".repeat(3000)).unwrap();
        let args = json!({ "path": path });
        let resolved = ToolRegistry::execution_resource("fs_read", &args)
            .await
            .unwrap()
            .unwrap();
        let value = read_approved_text(resolved).await.unwrap();
        assert_eq!(
            value,
            format!("{}\n...（内容已截断，原文共 9000 字节）", "汉".repeat(1365))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fs_read_work_runs_off_the_async_thread() {
        let caller = std::thread::current().id();
        file_io(move || {
            assert_ne!(caller, std::thread::current().id());
            Ok(String::new())
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fs_read_rejects_a_changed_resource_after_approval() {
        let dir = std::env::temp_dir().join(format!("volo-recheck-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("original");
        let other = dir.join("other");
        std::fs::write(&file, "one").unwrap();
        std::fs::write(&other, "two").unwrap();
        let approved = resolve_read_path(file.to_str().unwrap()).unwrap();
        std::fs::rename(&file, dir.join("moved")).unwrap();
        std::os::unix::fs::symlink(other, file).unwrap();
        assert!(matches!(
            read_approved_text(approved).await,
            Err(VoloError::PermissionDenied(_))
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
