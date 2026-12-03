mod chat;
mod db;
mod error;
mod loopback;
mod mail;
mod notify;
mod secrets;
mod settings;
mod trakzen_files;
mod util;

use std::sync::Arc;

use serde::Deserialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};

use chat::ChatEngine;
use db::Db;
use error::Result;
use mail::store::MailStore;
use mail::Providers;

pub struct AppState {
    pub app: AppHandle,
    pub db: Arc<Db>,
    pub mail: MailStore,
    pub providers: Providers,
    pub chat: Arc<ChatEngine>,
    pub sync_guard: mail::commands::SyncGuard,
    pub page_tokens: mail::commands::PageTokens,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    google_client_id: Option<String>,
    google_client_secret: Option<String>,
    chat_display_name: Option<String>,
    chat_port: Option<u16>,
    chat_download_dir: Option<String>,
    chat_ask_files: Option<bool>,
    mail_show_images: Option<bool>,
    mail_signature: Option<String>,
    /// account id → signature; `None` value removes the override.
    account_signatures: Option<std::collections::HashMap<i64, Option<String>>>,
    mail_poll_seconds: Option<u64>,
    close_to_tray: Option<bool>,
    notifications: Option<bool>,
    notification_sound: Option<bool>,
    sound_mail: Option<String>,
    sound_chat: Option<String>,
    conversation_view: Option<bool>,
    undo_send_seconds: Option<u64>,
    mail_templates: Option<String>,
}

#[tauri::command]
async fn settings_get(state: State<'_, AppState>) -> Result<settings::SettingsView> {
    settings::view(&state.db)
}

#[tauri::command]
async fn settings_update(
    state: State<'_, AppState>,
    patch: SettingsPatch,
) -> Result<settings::SettingsView> {
    if let Some(v) = patch.google_client_id {
        settings::set(&state.db, settings::GOOGLE_CLIENT_ID, v.trim())?;
    }
    if let Some(v) = patch.google_client_secret {
        if v.trim().is_empty() {
            secrets::delete(secrets::GOOGLE_CLIENT_SECRET)?;
        } else {
            secrets::set(secrets::GOOGLE_CLIENT_SECRET, v.trim())?;
        }
    }
    if let Some(v) = patch.chat_display_name {
        state.chat.set_display_name(&v)?;
    }
    if let Some(v) = patch.chat_port {
        // Bind first so a port that cannot be opened leaves the old one in
        // place and the setting untouched.
        state.chat.rebind(v).await?;
        settings::set(&state.db, settings::CHAT_PORT, &v.to_string())?;
    }
    if let Some(v) = patch.chat_download_dir {
        settings::set(&state.db, settings::CHAT_DOWNLOAD_DIR, v.trim())?;
    }
    if let Some(v) = patch.chat_ask_files {
        settings::set(&state.db, settings::CHAT_ASK_FILES, if v { "true" } else { "false" })?;
    }
    if let Some(v) = patch.mail_show_images {
        settings::set(&state.db, settings::MAIL_SHOW_IMAGES, if v { "true" } else { "false" })?;
    }
    if let Some(v) = patch.mail_signature {
        settings::set(&state.db, settings::MAIL_SIGNATURE, v.trim_end())?;
    }
    if let Some(map) = patch.account_signatures {
        for (id, sig) in map {
            let key = settings::account_signature_key(id);
            match sig {
                Some(s) => settings::set(&state.db, &key, s.trim_end())?,
                None => {
                    state.db.conn().execute("DELETE FROM settings WHERE key = ?1", rusqlite::params![key])?;
                }
            }
        }
    }
    if let Some(v) = patch.mail_poll_seconds {
        // 0 pauses the poll loop.
        let before = settings::poll_seconds(&state.db).ok();
        settings::set(&state.db, settings::MAIL_POLL_SECONDS, &v.to_string())?;
        if before != Some(v) {
            mail::commands::wake_poller();
        }
    }
    let flag = |b: bool| if b { "true" } else { "false" };
    if let Some(v) = patch.close_to_tray {
        settings::set(&state.db, settings::CLOSE_TO_TRAY, flag(v))?;
    }
    if let Some(v) = patch.notifications {
        settings::set(&state.db, settings::NOTIFICATIONS, flag(v))?;
    }
    if let Some(v) = patch.notification_sound {
        settings::set(&state.db, settings::NOTIFICATION_SOUND, flag(v))?;
    }
    if let Some(v) = patch.sound_mail {
        settings::set(&state.db, settings::SOUND_MAIL, v.trim())?;
    }
    if let Some(v) = patch.sound_chat {
        settings::set(&state.db, settings::SOUND_CHAT, v.trim())?;
    }
    if let Some(v) = patch.conversation_view {
        settings::set(&state.db, settings::CONVERSATION_VIEW, flag(v))?;
    }
    if let Some(v) = patch.undo_send_seconds {
        settings::set(&state.db, settings::UNDO_SEND_SECONDS, &v.min(60).to_string())?;
    }
    if let Some(v) = patch.mail_templates {
        settings::set(&state.db, settings::MAIL_TEMPLATES, v.trim())?;
    }
    settings::view(&state.db)
}

fn show_main(app: &AppHandle) {
    notify::focus_main(app);
}

/// Whether some build (normally the installed app) already handles
/// `conecta://`.
#[cfg(any(windows, target_os = "linux"))]
fn scheme_has_handler() -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("reg")
            .args(["query", r"HKCU\Software\Classes\conecta\shell\open\command"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_or(false, |s| s.success())
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-mime")
            .args(["query", "default", "x-scheme-handler/conecta"])
            .output()
            .map_or(false, |o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
    }
}

/// Passed by the login item so the app starts in the tray.
const MINIMIZED_ARG: &str = "--minimized";

/// Login items written before `--minimized` existed open the window at login.
/// Rewriting the entry while it is enabled picks up the current arguments
/// (and executable path).
fn refresh_autostart_entry(app: &AppHandle) {
    use tauri_plugin_autostart::ManagerExt;
    // A dev build shares the entry name and would point it at target/debug.
    if cfg!(debug_assertions) {
        return;
    }
    let launcher = app.autolaunch();
    match launcher.is_enabled() {
        Ok(true) => {
            if let Err(e) = launcher.enable() {
                tracing::warn!(%e, "could not update the login item");
            }
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(%e, "could not read the login item"),
    }
}

#[tauri::command]
async fn app_quit(app: AppHandle) {
    app.exit(0);
}

/// Clickable desktop notification; `route` is a conecta:// link to open.
#[tauri::command]
async fn app_notify(app: AppHandle, title: String, body: String, route: Option<String>) {
    let r = route.as_deref().and_then(notify::parse_route);
    notify::show(&app, &title, &body, r);
}

/// Called by the UI once its navigate listener is up; returns the route a
/// cold start was launched with, if any.
#[tauri::command]
fn app_take_route(pending: State<'_, notify::PendingRoute>) -> Option<notify::Route> {
    pending.take()
}

/// Unread total shown on the tray tooltip and window title.
#[tauri::command]
async fn app_set_badge(app: AppHandle, count: u32) {
    let suffix = if count > 0 { format!(" ({count})") } else { String::new() };
    if let Some(t) = app.tray_by_id("main") {
        let _ = t.set_tooltip(Some(format!("Trakzen Conecta{suffix}")));
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_title(&format!("Trakzen Conecta{suffix}"));
        let _ = w.set_badge_count(if count > 0 { Some(count as i64) } else { None });
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    notify::set_app_user_model_id();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,trakzen_conecta_lib=debug".into()),
        )
        .init();

    tauri::Builder::default()
        // Must be first: a second launch (e.g. from a conecta:// link or a
        // notification while the app is closed) hands its arguments to the
        // running instance and exits.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // A login launch while the app is already running.
            if args.iter().any(|a| a == MINIMIZED_ARG) {
                return;
            }
            let urls: Vec<String> = args.into_iter().filter(|a| a.starts_with("conecta://")).collect();
            if urls.is_empty() {
                notify::open_route(app, None);
            } else {
                notify::handle_urls(app, &urls);
            }
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![MINIMIZED_ARG]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(notify::PendingRoute::default())
        .on_window_event(|window, event| {
            // Closing the main window hides it to the tray unless the user
            // turned that off; the tray menu has an explicit Quit.
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() != "main" {
                    return;
                }
                let state = window.state::<AppState>();
                let to_tray = settings::get(&state.db, settings::CLOSE_TO_TRAY)
                    .ok()
                    .flatten()
                    .map_or(true, |v| v == "true");
                if to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .setup(|app| {
            let show = MenuItem::with_id(app, "show", "Open Trakzen Conecta", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let tray = TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("bundled icon"))
                .tooltip("Trakzen Conecta")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_main(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main(tray.app_handle());
                    }
                })
                .build(app);
            if let Err(e) = &tray {
                tracing::warn!(%e, "could not create the tray icon");
            }
            // The window starts hidden (tauri.conf.json) so a login launch
            // doesn't flash it; without a tray there would be no way back to it.
            let minimized = std::env::args().any(|a| a == MINIMIZED_ARG);
            if !minimized || tray.is_err() {
                show_main(app.handle());
            }
            refresh_autostart_entry(app.handle());

            // Override lets a second instance run against its own database
            // (handy for testing chat on a single machine).
            let data_dir = match std::env::var("TRAKZEN_CONECTA_DATA_DIR") {
                Ok(dir) if !dir.trim().is_empty() => std::path::PathBuf::from(dir),
                _ => app.path().app_data_dir()?,
            };
            let db = Arc::new(Db::open(&data_dir)?);
            tracing::info!(path = %data_dir.join(db::DB_FILE_NAME).display(), "database ready");
            if let Err(e) = settings::migrate_secret_to_keyring(&db) {
                tracing::warn!(%e, "could not move client secret to the credential store");
            }

            let chat = ChatEngine::new(app.handle().clone(), db.clone())?;
            let state = AppState {
                app: app.handle().clone(),
                mail: MailStore::new(db.clone()),
                providers: Providers {
                    gmail: Arc::new(mail::gmail::GmailProvider::new(db.clone())),
                    imap: Arc::new(mail::imap::ImapProvider::new(db.clone())),
                },
                chat: chat.clone(),
                sync_guard: Default::default(),
                page_tokens: Default::default(),
                db,
            };
            app.manage(state);
            chat.start();

            // conecta:// links: register the scheme for dev builds (installers
            // do it themselves), route ones we were launched with, and listen
            // for later ones.
            #[cfg(any(windows, target_os = "linux"))]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                // Only claim the scheme when nothing owns it: a test build
                // running beside the installed app must not take over its
                // notification clicks.
                if cfg!(debug_assertions) && !scheme_has_handler() {
                    let _ = app.deep_link().register_all();
                }
                if let Ok(Some(urls)) = app.deep_link().get_current() {
                    let list: Vec<String> = urls.iter().map(|u| u.to_string()).collect();
                    // Held in PendingRoute until the UI asks for it.
                    notify::handle_urls(app.handle(), &list);
                }
                let handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    let list: Vec<String> = event.urls().iter().map(|u| u.to_string()).collect();
                    notify::handle_urls(&handle, &list);
                });
            }

            // Refresh every account in the background at launch; the UI
            // renders from the local cache immediately.
            let handle = app.handle().clone();
            match handle.state::<AppState>().mail.backfill_contacts() {
                Ok(n) if n > 0 => tracing::info!(messages = n, "built contacts from cached mail"),
                Ok(_) => {}
                Err(e) => tracing::warn!(%e, "contact backfill failed"),
            }
            if let Ok(n) = handle.state::<AppState>().mail.reclean_snippets() {
                if n > 0 {
                    tracing::info!(rows = n, "re-cleaned cached snippets");
                }
            }
            let accounts = handle.state::<AppState>().mail.list_accounts()?;
            for a in accounts {
                mail::commands::spawn_sync(handle.clone(), a.id);
            }

            // Snoozed mail comes back on a timer; the UI refreshes on the event.
            let snoozer = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    let due = snoozer
                        .state::<AppState>()
                        .mail
                        .pop_due_snoozes(db::now_ms())
                        .unwrap_or_default();
                    if !due.is_empty() {
                        let _ = snoozer.emit("mail://unsnoozed", &due);
                    }
                    mail::commands::flush_outbox(&snoozer).await;
                }
            });

            // Gmail has no push for installed apps short of Pub/Sub, so poll
            // the history API. Each tick is one small request per account.
            let poller = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let secs = {
                        let state = poller.state::<AppState>();
                        settings::poll_seconds(&state.db).unwrap_or(settings::DEFAULT_MAIL_POLL_SECONDS)
                    };
                    let wait = if secs == 0 { 30 } else { secs.max(15) };
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_secs(wait)) => {}
                        // Interval changed: start over with the new one.
                        _ = mail::commands::poller_woken() => continue,
                    }
                    if secs == 0 {
                        continue;
                    }
                    let accounts = poller
                        .state::<AppState>()
                        .mail
                        .list_accounts()
                        .unwrap_or_default();
                    for a in accounts {
                        mail::commands::spawn_sync(poller.clone(), a.id);
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            settings_get,
            settings_update,
            app_quit,
            mail::commands::mail_list_thread,
            mail::commands::mail_bulk_modify,
            mail::commands::mail_thread_modify,
            mail::commands::mail_mark_view,
            mail::commands::mail_view_count,
            mail::commands::mail_modify_view,
            mail::commands::mail_threads_modify,
            mail::commands::mail_create_label,
            mail::commands::mail_create_filter,
            mail::commands::mail_delete_filter,
            mail::commands::mail_update_filter,
            mail::commands::mail_reauth,
            mail::commands::mail_search_server,
            mail::commands::mail_unsubscribe,
            mail::commands::mail_snooze,
            mail::commands::mail_unsnooze,
            mail::commands::mail_list_snoozed,
            mail::commands::mail_save_draft,
            mail::commands::mail_file_sizes,
            mail::commands::mail_discard_draft,
            mail::commands::mail_open_draft,
            mail::commands::mail_list_accounts,
            mail::commands::mail_add_account,
            mail::commands::mail_add_imap,
            mail::commands::mail_remove_account,
            mail::commands::mail_sync,
            mail::commands::mail_list_messages,
            mail::commands::mail_search,
            mail::commands::mail_unread_count,
            mail::commands::mail_get_message,
            mail::commands::mail_prefetch_bodies,
            mail::commands::mail_set_flags,
            mail::commands::mail_trash,
            mail::commands::mail_archive,
            mail::commands::mail_compose_draft,
            mail::commands::mail_send,
            mail::commands::mail_save_attachment,
            mail::commands::mail_schedule,
            mail::commands::mail_rsvp,
            mail::commands::mail_list_labels,
            mail::commands::mail_modify_labels,
            mail::commands::mail_fetch_more,
            mail::commands::mail_list_filters,
            mail::commands::mail_suggest_contacts,
            chat::commands::chat_identity,
            chat::commands::chat_set_display_name,
            chat::commands::chat_list_peers,
            chat::commands::chat_add_peer,
            chat::commands::chat_update_peer,
            chat::commands::chat_remove_peer,
            chat::commands::chat_connect_peer,
            chat::commands::chat_list_messages,
            chat::commands::chat_mark_read,
            chat::commands::chat_send_text,
            chat::commands::chat_send_file,
            chat::commands::chat_open_file,
            chat::commands::chat_stash_blob,
            chat::commands::chat_file_preview,
            chat::commands::chat_pause_transfer,
            chat::commands::chat_list_transfers,
            chat::commands::chat_answer_file,
            chat::commands::chat_set_auto_accept,
            chat::commands::chat_pin,
            chat::commands::chat_list_pinned,
            chat::commands::chat_create_group,
            chat::commands::chat_group_members,
            chat::commands::chat_group_add_members,
            chat::commands::chat_group_remove_member,
            chat::commands::chat_group_rename,
            chat::commands::chat_group_leave,
            chat::commands::chat_delete_message,
            chat::commands::chat_clear_chat,
            chat::commands::chat_storage_stats,
            chat::commands::chat_clear_storage,
            chat::commands::chat_typing,
            chat::commands::chat_react,
            chat::commands::chat_edit,
            chat::commands::chat_search,
            chat::commands::chat_nearby,
            chat::commands::chat_add_nearby,
            chat::commands::chat_pairing_qr,
            app_set_badge,
            app_notify,
            app_take_route,
            trakzen_files::trakzen_files_status,
            trakzen_files::trakzen_files_discover,
            trakzen_files::trakzen_files_connect,
            trakzen_files::trakzen_files_disconnect,
            trakzen_files::trakzen_files_list,
            trakzen_files::trakzen_files_mkdir,
            trakzen_files::trakzen_files_upload,
            trakzen_files::trakzen_files_rename_upload,
            trakzen_files::trakzen_files_cancel_upload,
            trakzen_files::trakzen_files_abort,
            trakzen_files::trakzen_files_open,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
