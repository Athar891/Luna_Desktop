mod actions;
mod commands;
mod db;
mod documents;
mod files;
mod memory;
mod ollama;

use commands::actions::{create_note, create_reminder, parse_reminder, search_files, smart_home_toggle};
use commands::activity::{add_activity, clear_activity_log, list_activity};
use commands::chat::{
    create_conversation, get_messages, list_conversations, ollama_pull_model, ollama_status, send_message, OllamaClientState,
};
use commands::documents::summarize_document;
use commands::files::list_directory;
use commands::memory::{delete_all_memories, delete_memory, list_memories, save_memory};
use commands::permissions::{check_permission, grant_permission, list_permissions, revoke_all_permissions, revoke_permission};
use commands::settings::{get_all_settings, get_setting, set_setting};
use db::DbState;
use std::sync::Mutex;
use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let conn = db::init(app.handle())?;
            app.manage(DbState(Mutex::new(conn)));
            app.manage(OllamaClientState(reqwest::Client::new()));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_setting,
            set_setting,
            get_all_settings,
            list_conversations,
            create_conversation,
            get_messages,
            send_message,
            ollama_status,
            ollama_pull_model,
            check_permission,
            grant_permission,
            revoke_permission,
            list_permissions,
            add_activity,
            list_activity,
            save_memory,
            list_memories,
            delete_memory,
            delete_all_memories,
            parse_reminder,
            create_reminder,
            search_files,
            create_note,
            smart_home_toggle,
            summarize_document,
            list_directory,
            clear_activity_log,
            revoke_all_permissions,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
