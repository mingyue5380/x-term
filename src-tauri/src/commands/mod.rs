//! Tauri 命令模块。
//!
//! 所有 `#[tauri::command]` 都集中在此目录下，按业务领域分文件。
//! 前端通过 `invoke('command_name', { ... })` 调用。
//!
//! 命令的完整列表在 [`register_handlers`] 中通过 `generate_handler!` 宏注册。

pub mod ai;
pub mod audit;
pub mod backup;
pub mod config_sync;
pub mod config;
pub mod db;
pub mod file_backend;
pub mod forward;
pub mod history;
pub mod local;
pub mod mcp;
pub mod monitor;
pub mod network;
pub mod output_log;
pub mod rdp;
pub mod remote_desktop;
pub mod session;
pub mod sftp;
pub mod ssh_key;
pub mod system;
pub mod terminal;
pub mod totp;
pub mod update;
pub mod vault;
pub mod vnc;
pub mod zmodem;

/// 把所有命令注册到给定的 [`tauri::Builder`] 上，返回 builder 自身以便链式调用。
pub fn register(builder: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry> {
    builder.invoke_handler(tauri::generate_handler![
        // vault
        crate::commands::vault::vault_exists,
        crate::commands::vault::vault_create,
        crate::commands::vault::vault_unlock,
        crate::commands::vault::vault_unlocked,
        crate::commands::vault::vault_lock,
        crate::commands::vault::credential_save,
        crate::commands::vault::credential_list,
        crate::commands::vault::credential_rename,
        crate::commands::vault::credential_get,
        crate::commands::vault::credential_delete,
        // ssh key（密钥对生成）
        crate::commands::ssh_key::ssh_key_generate,
        // local terminal（本机 shell 标签页）
        crate::commands::local::connect_local_terminal,
        crate::commands::local::local_terminal_shells,
        // vnc（内嵌 VNC 查看器的 WS↔TCP 桥接）
        crate::commands::vnc::vnc_bridge_start,
        crate::commands::vnc::vnc_bridge_stop,
        // rdp（内嵌 RDP 客户端的迷你网关桥接）
        crate::commands::rdp::rdp_bridge_start,
        crate::commands::rdp::rdp_bridge_stop,
        // session
        crate::commands::session::list_sessions,
        crate::commands::session::get_session,
        crate::commands::session::save_session,
        crate::commands::session::delete_session,
        crate::commands::session::list_groups,
        crate::commands::session::save_group,
        crate::commands::session::delete_group,
        crate::commands::session::connect_session,
        crate::commands::session::connect_session_with_manual_auth,
        crate::commands::session::clone_terminal_session,
        crate::commands::session::disconnect_session,
        crate::commands::session::open_sftp_for_session,
        crate::commands::session::ssh_auth_respond,
        crate::commands::session::ssh_host_key_respond,
        // terminal
        crate::commands::terminal::terminal_write,
        crate::commands::terminal::terminal_resize,
        crate::commands::terminal::terminal_attach,
        crate::commands::terminal::terminal_snapshot,
        // history（终端智能补全的命令历史）
        crate::commands::history::history_add,
        crate::commands::history::history_recent,
        crate::commands::history::history_delete,
        crate::commands::history::history_search,
        // monitor（服务器监控面板）
        crate::commands::monitor::monitor_start,
        crate::commands::monitor::monitor_stop,
        // output log（终端输出日志落盘）
        crate::commands::output_log::open_logs_dir,
        // audit（日志审计：操作记录 + 会话日志文件）
        crate::commands::audit::audit_list,
        crate::commands::audit::audit_targets,
        crate::commands::audit::audit_clear,
        crate::commands::audit::audit_export,
        crate::commands::audit::audit_log_files,
        crate::commands::audit::audit_log_read,
        // zmodem（rz/sz 无父窗口原生对话框，规避光标消失）
        crate::commands::zmodem::zmodem_pick_files,
        crate::commands::zmodem::zmodem_save_file,
        crate::commands::zmodem::zmodem_pick_folder,
        // sftp
        crate::commands::sftp::sftp_list,
        crate::commands::sftp::sftp_stat,
        crate::commands::sftp::sftp_pwd,
        crate::commands::sftp::sftp_read,
        crate::commands::sftp::sftp_mkdir,
        crate::commands::sftp::sftp_rename,
        crate::commands::sftp::sftp_remove,
        crate::commands::sftp::sftp_download,
        crate::commands::sftp::sftp_upload,
        crate::commands::sftp::sftp_close,
        crate::commands::sftp::sftp_transfer_cancel,
        // file backend (S3 / FTP / FTPS / SMB / NFS)
        crate::commands::file_backend::file_account_list,
        crate::commands::file_backend::file_account_save,
        crate::commands::file_backend::file_account_delete,
        crate::commands::file_backend::file_connect,
        crate::commands::file_backend::file_pwd,
        crate::commands::file_backend::file_disconnect,
        crate::commands::file_backend::file_list,
        crate::commands::file_backend::file_stat,
        crate::commands::file_backend::file_mkdir,
        crate::commands::file_backend::file_rename,
        crate::commands::file_backend::file_remove,
        crate::commands::file_backend::file_download,
        crate::commands::file_backend::file_upload,
        // forward
        crate::commands::forward::forward_start,
        crate::commands::forward::forward_stop,
        crate::commands::forward::forward_list_rules,
        crate::commands::forward::forward_list_running,
        crate::commands::forward::forward_save_rule,
        crate::commands::forward::forward_delete_rule,
        // network（端口扫描 / 远程抓包）
        crate::commands::network::network_scan_start,
        crate::commands::network::network_scan_cancel,
        crate::commands::network::network_capture_start,
        crate::commands::network::network_capture_stop,
        // remote desktop
        crate::commands::remote_desktop::remote_desktop_launch,
        crate::commands::remote_desktop::desktop_list,
        crate::commands::remote_desktop::desktop_save,
        crate::commands::remote_desktop::desktop_delete,
        crate::commands::remote_desktop::desktop_save_size,
        crate::commands::remote_desktop::desktop_group_list,
        crate::commands::remote_desktop::desktop_group_save,
        crate::commands::remote_desktop::desktop_group_delete,
        // ai
        crate::commands::ai::ai_chat,
        crate::commands::ai::ai_execute_tool,
        crate::commands::ai::ai_cancel_tool,
        crate::commands::ai::ai_desktop_tool_respond,
        crate::commands::ai::ai_ask_user_respond,
        crate::commands::ai::ai_stop,
        crate::commands::ai::ai_add_to_whitelist,
        crate::commands::ai::ai_default_command_whitelist,
        crate::commands::ai::ai_complete_command,
        crate::commands::ai::set_workspace_dir,
        crate::commands::ai::ai_scan_local_skills,
        crate::commands::ai::ai_read_local_skill,
        crate::commands::ai::ai_list_conversations,
        crate::commands::ai::ai_save_conversations,
        // config
        crate::commands::config::settings_load,
        crate::commands::config::settings_save,
        // totp
        crate::commands::totp::totp_list,
        crate::commands::totp::totp_add,
        crate::commands::totp::totp_delete,
        crate::commands::totp::totp_generate,
        crate::commands::totp::totp_generate_for_secret,
        crate::commands::totp::totp_fill_terminal,
        // db (MySQL)
        crate::commands::db::db_list_profiles,
        crate::commands::db::db_save_profile,
        crate::commands::db::db_delete_profile,
        crate::commands::db::db_list_groups,
        crate::commands::db::db_save_group,
        crate::commands::db::db_delete_group,
        crate::commands::db::db_connect,
        crate::commands::db::db_disconnect,
        crate::commands::db::db_use_database,
        crate::commands::db::db_exec_sql,
        crate::commands::db::db_classify_sql,
        crate::commands::db::db_list_tables,
        crate::commands::db::db_list_databases,
        crate::commands::db::db_describe_table,
        crate::commands::db::db_show_create_table,
        crate::commands::db::db_capabilities,
        crate::commands::db::db_default_table_query,
        crate::commands::db::db_execute_script,
        crate::commands::db::db_export_sql_file,
        crate::commands::db::db_check_sql_file,
        crate::commands::db::db_source_sql_file,
        crate::commands::db::db_cancel_sql_file,
        // mcp
        crate::commands::mcp::mcp_start,
        crate::commands::mcp::mcp_stop,
        crate::commands::mcp::mcp_status,
        crate::commands::mcp::mcp_save_config,
        crate::commands::mcp::mcp_load_config,
        crate::commands::mcp::mcp_generate_token,
        crate::commands::mcp::mcp_respond_approval,
        // MCP 终端绑定模式的上传 / 下载（经 rz / sz）：前端认领请求与回报结果
        crate::commands::mcp::mcp_zmodem_take,
        crate::commands::mcp::mcp_zmodem_report,
        crate::commands::mcp::mcp_rebind,
        crate::commands::mcp::mcp_rebind_multi,
        crate::commands::mcp::mcp_log,
        // update（应用自更新）
        crate::commands::update::update_get_info,
        crate::commands::update::update_get_manifest_url,
        crate::commands::update::update_set_manifest_url,
        crate::commands::update::update_check,
        crate::commands::update::update_download,
        crate::commands::update::update_install_and_exit,
        // backup（数据迁移：加密导入/导出）
        crate::commands::backup::backup_export,
        crate::commands::backup::backup_inspect,
        crate::commands::backup::backup_import,
        // config sync（配置同步到 Git 仓库）
        crate::commands::config_sync::config_sync_load,
        crate::commands::config_sync::config_sync_save,
        crate::commands::config_sync::config_sync_run,
        crate::commands::config_sync::config_sync_disconnect,
        // system（系统集成：文件管理器中定位文件 / 用系统浏览器打开链接 / 托盘探测）
        crate::commands::system::reveal_in_folder,
        crate::commands::system::open_external_url,
        crate::commands::system::tray_is_active,
        // windows（多窗口：标签拖出为独立窗口 / 跨窗口移动 / 整个应用的退出）
        crate::windows::tab_drag_begin,
        crate::windows::tab_drag_end,
        crate::windows::tab_drag_release,
        crate::windows::tab_detach,
        crate::windows::tab_transfer,
        crate::windows::tab_adopted,
        crate::windows::window_take_handoff,
        crate::windows::app_active_sessions,
        crate::windows::app_exit,
    ])
}
