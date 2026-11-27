//! Tauri 2 desktop application backend for RakuTrans AI v2.

pub mod commands;
pub mod state;
pub mod updater;

use state::AppState;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app_state =
        AppState::initialize_default().expect("failed to initialize RakuTrans AI state");

    tauri::Builder::default()
        .manage(app_state)
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            commands::get_bootstrap_state,
            commands::get_locale_catalog,
            commands::save_config,
            commands::apply_rate_preset,
            commands::reset_advanced_defaults,
            commands::set_api_key,
            commands::fetch_models,
            commands::test_connection,
            commands::inspect_file,
            commands::start_translation,
            commands::start_conversion,
            commands::cancel_active_task,
            commands::get_cache_count,
            commands::clear_cache,
            commands::save_copy_as,
            commands::open_output_file,
            commands::reveal_in_folder,
            commands::open_external_url,
            commands::check_updates,
            commands::skip_update_version,
        ])
        .run(tauri::generate_context!())
        .expect("error while running RakuTrans AI");
}
