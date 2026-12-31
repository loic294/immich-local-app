#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod activity_window;
mod app_menu;
mod commands;
mod db;
mod services;
mod util;
mod window_state;
use tauri::Manager;
use commands::album_local_status::get_album_local_status;
use commands::album_statistics::get_album_statistics;

use commands::albums::{
    add_assets_to_album, add_user_to_album, can_manage_album_sharing, create_album_with_assets,
    create_share_link_for_assets, delete_album, delete_local_album, fetch_albums,
    get_album_assets_paged, get_album_share_link, get_album_share_users, get_album_shareable_users,
    get_cached_album_full_grid_layout, get_or_create_album_share_link, get_recent_albums,
    get_shareable_users, record_recent_album, remove_user_from_album, rename_album,
    save_album_locally, update_album_user_role,
};
use commands::assets::{
    calculate_grid_layout, fetch_assets, fetch_assets_by_month, flush_pending_mutations,
    get_all_cached_assets, get_asset_playback, get_asset_thumbnail, get_cached_asset_days,
    get_cached_asset_details, get_cached_asset_jump_target, get_cached_assets,
    get_cached_calendar_full_grid_layout, get_cached_full_grid_layout, get_cached_timeline_layout,
    get_calendar_assets_paged, get_cameras_in_scope, get_pending_mutation_count,
    get_people_in_scope, get_person_thumbnail, get_timeline_months, is_video_download_complete,
    refresh_asset, update_asset_description, update_asset_favorite, update_asset_rating,
    update_asset_visibility,
};
use commands::deletion::{delete_asset, restore_deleted_asset, refresh_deleted_assets};
use commands::auth::{
    add_account_complete_oauth, add_account_oauth_url, add_account_with_key,
    add_account_with_password, authenticate, authenticate_with_password, check_server_connection,
    complete_oauth_flow, get_oauth_authorization_url, get_profile_image, list_accounts, logout,
    remove_account, restore_session, set_primary_account, update_account_server_url,
};
use commands::folders::get_cached_folder_full_grid_layout;
use commands::folders::{
    get_folder_assets_paged, get_folders_base_directory, get_unique_original_paths,
    refresh_folder_assets, set_folders_base_directory,
};
use commands::memories::fetch_memories;
use commands::local_original::remove_local_original;
use commands::settings::{get_cache_path, get_cache_stats, get_settings, update_settings};
use commands::shell::{
    copy_assets_to_clipboard, copy_assets_to_local_folder, copy_text_to_clipboard,
    open_folder_in_file_explorer, open_url,
};
use commands::sync::{
    apply_saved_local_file_changes, cancel_asset_sync, check_for_new_assets,
    dismiss_saved_local_file_changes, force_full_asset_sync, get_saved_local_file_changes,
    get_sync_status, refresh_album_assets, refresh_album_list, scan_saved_local_files,
    start_asset_sync,
};
use services::account_manager::AccountManager;
use services::db::Database;
use services::immich_client::ImmichClient;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tauri_plugin_deep_link::DeepLinkExt;

/// Directory inside the user's "Cache Location" where application log files are
/// written in production builds. Mirrors the cache root used for thumbnails,
/// videos, etc. so all on-disk app data lives under one place.
#[cfg_attr(debug_assertions, allow(dead_code))]
fn cache_logs_dir() -> Option<PathBuf> {
    crate::util::home_dir().map(|home| home.join(".config").join("immich-local-app").join("logs"))
}

/// Build the logging plugin.
///
/// In production builds, both Rust (`log::*`) and frontend (`console.*`, routed
/// through `@tauri-apps/plugin-log`) records are written to rotating files in
/// the user's Cache Location (`<cache>/logs`). In debug builds we keep the
/// developer-friendly Stdout + default app log dir targets instead.
fn build_log_plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    // The formatter sees every record once, before it is written anywhere, so it doubles as the
    // feed for the Activity Log window. The text it produces matches the plugin's default format.
    let builder = tauri_plugin_log::Builder::new()
        .level(log::LevelFilter::Info)
        .format(|out, message, record| {
            services::activity_log::ingest_log_record(record);
            out.finish(format_args!(
                "{}[{}][{}] {}",
                chrono::Utc::now().format("[%Y-%m-%d][%H:%M:%S]"),
                record.target(),
                record.level(),
                message
            ))
        });

    #[cfg(debug_assertions)]
    let builder = builder
        .target(tauri_plugin_log::Target::new(
            tauri_plugin_log::TargetKind::Stdout,
        ))
        .target(tauri_plugin_log::Target::new(
            tauri_plugin_log::TargetKind::LogDir {
                file_name: Some("immich-local-app".to_string()),
            },
        ));

    #[cfg(not(debug_assertions))]
    let builder = {
        let target = match cache_logs_dir() {
            Some(dir) => {
                // Best-effort: ensure the directory exists so the first write
                // doesn't fail silently. The plugin also creates it, but this
                // logs an early, actionable error if the path is unusable.
                if let Err(err) = std::fs::create_dir_all(&dir) {
                    eprintln!(
                        "[logging] failed to create cache logs dir {}: {}",
                        dir.display(),
                        err
                    );
                }
                tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Folder {
                    path: dir,
                    file_name: Some("immich-local-app".to_string()),
                })
            }
            // Fall back to the platform default log dir if the home directory
            // cannot be resolved, so production logging never silently breaks.
            None => tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                file_name: Some("immich-local-app".to_string()),
            }),
        };
        builder.target(target)
    };

    builder.build()
}

pub struct AppState {
    pub db: Arc<Database>,
    pub immich: Arc<ImmichClient>,
    pub accounts: Arc<AccountManager>,
    /// Cooperative cancellation flag for the background asset sync task. Set to
    /// `true` by `cancel_asset_sync` and checked at each page boundary in the
    /// sync loop; reset to `false` whenever a new sync starts.
    pub sync_cancel: Arc<AtomicBool>,
    pub sync_progress: Arc<commands::sync::SyncProgress>,
}

impl AppState {
    /// Resolve the [`ImmichClient`] for a specific account, falling back to the
    /// primary account's client when no account id is given or the requested
    /// account is not registered.
    pub fn client_for(&self, account_id: Option<&str>) -> Arc<ImmichClient> {
        match account_id {
            Some(id) => self
                .accounts
                .client(id)
                .unwrap_or_else(|| self.immich.clone()),
            None => self.immich.clone(),
        }
    }

    /// Resolve the locally-generated primary account id, consulting the
    /// in-memory registry first and falling back to the persisted accounts
    /// table. Returns an empty string when no account exists yet.
    pub fn primary_account_id(&self) -> String {
        self.accounts
            .primary_id()
            .or_else(|| {
                self.db
                    .get_primary_account()
                    .ok()
                    .flatten()
                    .map(|account| account.id)
            })
            .unwrap_or_default()
    }

    /// Resolve which account a cached asset belongs to plus the matching client,
    /// for routing per-asset network operations to the correct server session.
    /// Falls back to the primary account when the asset has no attribution.
    pub fn account_and_client_for_asset(&self, asset_id: &str) -> (String, Arc<ImmichClient>) {
        let account_id = self
            .db
            .get_asset_account_id(asset_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| self.primary_account_id());
        let client = self
            .accounts
            .client(&account_id)
            .unwrap_or_else(|| self.immich.clone());
        (account_id, client)
    }

    /// Resolve which account a cached album belongs to plus the matching client,
    /// for routing per-album network operations to the correct server session.
    /// Falls back to the primary account when the album has no attribution.
    pub fn account_and_client_for_album(&self, album_id: &str) -> (String, Arc<ImmichClient>) {
        let account_id = self
            .db
            .get_album_account_id(album_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| self.primary_account_id());
        let client = self
            .accounts
            .client(&account_id)
            .unwrap_or_else(|| self.immich.clone());
        (account_id, client)
    }

    /// All `(account_id, client)` pairs that should participate in a sync. Falls
    /// back to the primary account bound to the shared client when the registry
    /// has not been populated yet (e.g. immediately after a fresh login).
    pub fn sync_accounts(&self) -> Vec<(String, Arc<ImmichClient>)> {
        let registered = self.accounts.all();
        if !registered.is_empty() {
            return registered;
        }
        let primary_id = self.primary_account_id();
        if primary_id.is_empty() {
            Vec::new()
        } else {
            vec![(primary_id, self.immich.clone())]
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn main() {
    let context = tauri::generate_context!();
    // First thing: the panic hook and the on-disk activity log must exist before anything can fail.
    services::activity_log::init(&context.package_info().version.to_string());
    let db = Arc::new(Database::new().expect("failed to initialize sqlite"));
    let immich = Arc::new(ImmichClient::new());
    let accounts = Arc::new(AccountManager::new());
    let sync_cancel = Arc::new(AtomicBool::new(false));

    app_menu::install(tauri::Builder::default())
        .plugin(build_log_plugin())
        .plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {}))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_clipboard::init())
        .plugin(tauri_plugin_dialog::init())
        .on_window_event(|window, event| {
            window_state::on_window_event(window, event);
            activity_window::on_window_event(window, event);
        })
        .setup(|app| {
            window_state::initialize(app)?;
            // Editor watchers belong only to this app launch, including after a crash.
            app.state::<AppState>().db.clear_editor_jobs()?;
            // Finish any disposable-cache cleanup interrupted by the previous exit.
            services::storage::schedule_cache_limit();
            match app.deep_link().get_current() {
                Ok(Some(urls)) => {
                    log::info!("[oauth:deep-link:rust] startup urls={:?}", urls);
                }
                Ok(None) => {
                    log::info!("[oauth:deep-link:rust] startup urls=<none>");
                }
                Err(err) => {
                    log::error!("[oauth:deep-link:rust] get_current error={}", err);
                }
            }

            app.deep_link().on_open_url(|event| {
                let urls = event.urls();
                log::info!("[oauth:deep-link:rust] on_open_url urls={:?}", urls);
            });

            Ok(())
        })
        .manage(AppState {
            db,
            immich,
            accounts,
            sync_cancel,
            sync_progress: Default::default(),
        })
        .invoke_handler(tauri::generate_handler![
            commands::ism::get_ism_provider,
            commands::ism::save_ism_provider,
            commands::ism::test_ism_provider,
            commands::ism::remove_ism_provider,
            commands::ism::get_ism_import_folder,
            commands::ism::set_ism_import_folder,
            commands::ism::ism_rename_asset,
            commands::ism::ism_move_asset,
            commands::ism::ism_trash_asset,
            commands::ism::ism_create_folder,
            commands::ism::ism_move_folder,
            commands::ism::ism_trash_folder,
            commands::ism::ism_list_activity,
            commands::ism::ism_supported_assets,
            commands::ism::ism_folder_location,
            commands::ism::ism_folder_snapshot,
            commands::ism::ism_dismiss_activity,
            commands::media::get_media_preferences,
            commands::media::update_media_preferences,
            commands::media::list_media_devices,
            commands::media::scan_import_media,
            commands::media::get_import_preview,
            commands::media::import_media,
            commands::media::get_media_uploads,
            commands::media::retry_media_uploads,
            commands::media::flush_media_uploads,
            commands::media::begin_media_edit,
            commands::media::get_changed_editor_jobs,
            commands::media::export_media_edits,
            commands::media::get_edit_versions,
            commands::media::delete_edit_version,
            commands::media::track_media_event,
            commands::settings::get_feature_preferences,
            commands::settings::update_feature_preferences,
            commands::settings::get_storage_summary,
            commands::local_storage::get_local_storage_groups,
            commands::local_storage::prepare_local_storage_removal,
            commands::local_storage::remove_local_storage_group,
            commands::settings::clear_disposable_cache,
            commands::settings::get_video_quality_options,
            commands::browsing::get_cached_people,
            commands::browsing::get_cached_named_people,
            commands::browsing::refresh_people,
            commands::browsing::change_person,
            commands::browsing::get_cached_map_markers,
            commands::browsing::get_cached_map_assets,
            commands::browsing::get_cached_map_full_grid_layout,
            commands::browsing::refresh_map_assets,
            commands::time::shift_asset_times,
            authenticate,
            authenticate_with_password,
            restore_session,
            check_server_connection,
            logout,
            get_profile_image,
            get_oauth_authorization_url,
            complete_oauth_flow,
            list_accounts,
            set_primary_account,
            update_account_server_url,
            remove_account,
            add_account_with_key,
            add_account_with_password,
            add_account_oauth_url,
            add_account_complete_oauth,
            fetch_assets,
            get_cached_assets,
            get_all_cached_assets,
            get_cached_asset_days,
            get_cached_asset_jump_target,
            get_cached_timeline_layout,
            get_asset_thumbnail,
            get_cameras_in_scope,
            get_people_in_scope,
            get_person_thumbnail,
            get_asset_playback,
            is_video_download_complete,
            get_cached_asset_details,
            refresh_asset,
            get_timeline_months,
            update_asset_favorite,
            update_asset_visibility,
            delete_asset,
            restore_deleted_asset,
            refresh_deleted_assets,
            update_asset_rating,
            update_asset_description,
            flush_pending_mutations,
            get_pending_mutation_count,
            fetch_memories,
            fetch_albums,
            get_album_assets_paged,
            get_recent_albums,
            record_recent_album,
            get_cached_album_full_grid_layout,
            create_album_with_assets,
            add_assets_to_album,
            create_share_link_for_assets,
            can_manage_album_sharing,
            get_album_share_link,
            get_or_create_album_share_link,
            get_album_share_users,
            get_shareable_users,
            get_album_shareable_users,
            add_user_to_album,
            update_album_user_role,
            remove_user_from_album,
            save_album_locally,
            get_album_local_status,
            get_album_statistics,
            delete_album,
            rename_album,
            delete_local_album,
            get_unique_original_paths,
            get_folder_assets_paged,
            refresh_folder_assets,
            get_folders_base_directory,
            set_folders_base_directory,
            get_cached_folder_full_grid_layout,
            get_settings,
            update_settings,
            get_cache_stats,
            get_cache_path,
            open_url,
            open_folder_in_file_explorer,
            copy_assets_to_clipboard,
            copy_assets_to_local_folder,
            remove_local_original,
            copy_text_to_clipboard,
            fetch_assets_by_month,
            get_calendar_assets_paged,
            calculate_grid_layout,
            get_cached_full_grid_layout,
            get_cached_calendar_full_grid_layout,
            get_sync_status,
            start_asset_sync,
            force_full_asset_sync,
            cancel_asset_sync,
            check_for_new_assets,
            refresh_album_assets,
            refresh_album_list,
            scan_saved_local_files,
            get_saved_local_file_changes,
            apply_saved_local_file_changes,
            dismiss_saved_local_file_changes,
            app_menu::update_app_menu,
            activity_window::open_activity_log_window,
            commands::activity_log::get_activity_log_entries,
            commands::activity_log::get_activity_log_history,
            commands::activity_log::get_activity_log_info,
            commands::activity_log::record_frontend_activity,
            commands::activity_log::set_activity_log_verbose,
            commands::activity_log::clear_activity_log
        ])
        .build(context)
        .expect("error while building tauri application")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit) {
                window_state::save(app);
            }
            if matches!(event, tauri::RunEvent::Exit) {
                if let Err(error) = app.state::<AppState>().db.clear_editor_jobs() {
                    log::error!("[media:editor] failed to clear watchers on exit: {error}");
                }
                services::activity_log::shutdown();
            }
        });
}
