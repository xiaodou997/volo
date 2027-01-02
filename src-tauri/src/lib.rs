//! Volo - 桌面效率工具箱

pub mod ai;
pub mod api;
pub mod core;
pub mod error;
pub mod platform;
pub mod plugin;
pub mod search;

use core::StartupManager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // 初始化插件
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        // 初始化状态
        .setup(|app| {
            // 初始化日志
            tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
                .init();

            // 关键启动流程必须完整成功。任何错误都直接终止 Tauri setup，
            // 避免 Config/Database/PermissionEngine 等 managed state 缺失后仍进入半初始化 UI。
            let app_handle = app.handle().clone();
            let startup_handle = app_handle.clone();
            if let Err(e) = tauri::async_runtime::block_on(async move {
                StartupManager::optimized_startup(&startup_handle).await
            }) {
                tracing::error!("Startup failed: {}", e);
                return Err(Box::<dyn std::error::Error>::from(e));
            }

            // 所有 managed state 初始化成功后再启动 Automation scheduler，
            // 避免后台任务在 Config / PermissionEngine / MCP Registry 尚未就绪时运行。
            ai::automation::scheduler::start(app_handle);

            Ok(())
        })
        // 注册命令
        .invoke_handler(tauri::generate_handler![
            // 窗口
            core::window::show_main_window,
            core::window::hide_main_window,
            core::window::toggle_main_window,
            core::window::set_window_height,
            // 配置
            core::config::get_config,
            core::config::save_config,
            core::config::llm_get_config,
            core::config::llm_set_config,
            // 凭证
            core::config::llm_set_api_key,
            core::config::llm_has_api_key,
            // Dock 图标显隐
            core::config::set_dock_icon_visible,
            // AI Agent
            ai::agent::agent_ask,
            ai::agent::agent_cancel,
            ai::agent::agent_new_session,
            ai::agent::agent_resume_session,
            ai::plugin_tools::plugin_tool_result,
            ai::session::open_sessions_dir,
            ai::session::agent_list_sessions,
            ai::session::agent_read_session,
            // Workflow
            ai::workflow::commands::workflow_list,
            ai::workflow::commands::workflow_save,
            ai::workflow::commands::workflow_delete,
            ai::workflow::commands::workflow_list_runs,
            ai::workflow::commands::workflow_run,
            // Automation
            ai::automation::commands::automation_list,
            ai::automation::commands::automation_attempts,
            ai::automation::commands::automation_attempt_audit,
            ai::automation::commands::automation_cancel_pending,
            ai::automation::commands::automation_request_stop,
            ai::automation::commands::automation_save,
            ai::automation::commands::automation_delete,
            ai::automation::commands::automation_permission_preflight,
            // Skill
            ai::skill::skill_list,
            ai::skill::skill_install_from_dir,
            ai::skill::skill_remove,
            ai::skill::open_skills_dir,
            // 快捷键
            core::shortcut::register_shortcut,
            core::shortcut::unregister_shortcut,
            // 剪贴板
            api::clipboard_read_text,
            api::clipboard_write_text,
            api::clipboard_read_image,
            api::clipboard_write_image,
            api::clipboard_read_files,
            // 数据库
            api::database::db_put,
            api::database::db_get,
            api::database::db_remove,
            api::database::db_all,
            // 文件系统
            api::fs::fs_read,
            api::fs::fs_read_binary,
            api::fs::fs_write,
            api::fs::fs_write_binary,
            api::fs::fs_exists,
            api::fs::fs_mkdir,
            api::fs::fs_remove,
            api::fs::fs_list,
            api::fs::fs_pick_file,
            api::fs::fs_pick_files,
            api::fs::fs_pick_folder,
            // 通知
            api::notification::notification_show,
            api::notification::notification_permission_status,
            api::notification::notification_request_permission,
            api::notification::notification_open_settings,
            // 截图
            api::screen::screen_capture,
            api::screen::screen_capture_area,
            // Shell
            api::shell::shell_open,
            api::shell::shell_open_path,
            // 权限
            core::permission::permission_respond,
            core::permission::permission_list_grants,
            ai::automation::commands::permission_request_workflow_always,
            core::permission::permission_revoke,
            // 搜索
            search::app_search::search,
            search::app_cache::refresh_app_cache,
            search::app_cache::get_app_count,
            search::app_cache::get_app_icon,
            search::history::record_item_usage,
            search::history::get_search_history,
            search::history::clear_search_history,
            // 文件索引（新的优化版本）
            search::file_index::file_index_search,
            search::file_index::file_index_stats,
            search::file_index::file_index_refresh,
            // 剪贴板历史
            core::clipboard_history::clipboard_history_get_all,
            core::clipboard_history::clipboard_history_remove,
            core::clipboard_history::clipboard_history_clear,
            core::clipboard_history::clipboard_history_save,
            // 插件
            plugin::manager::list_plugins,
            plugin::manager::get_plugin,
            plugin::manager::scan_plugins,
            plugin::manager::set_plugin_enabled,
            plugin::manager::install_plugin,
            plugin::manager::install_plugin_from_dir,
            plugin::manager::uninstall_plugin,
            plugin::runner::get_plugin_runtime,
            plugin::runner::get_plugin_html,
            plugin::runner::get_plugin_asset_path,
            plugin::runner::get_plugin_command_source,
            plugin::runner::get_plugin_tool_source,
            plugin::runner::load_plugin,
            plugin::runner::unload_plugin,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // 退出时终止所有 MCP 子进程。若 setup 在 managed state 注册前失败，
            // 应用不会进入 run 阶段，因此这里仍可安全读取 McpRegistry。
            if let tauri::RunEvent::Exit = event {
                use tauri::Manager;
                app_handle.state::<crate::ai::mcp::McpRegistry>().shutdown();
            }
        });
}
