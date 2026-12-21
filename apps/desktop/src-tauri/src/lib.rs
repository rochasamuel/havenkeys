//! HavenKeys desktop shell. Thin by design: all security logic lives in
//! `havenkeys-core`; this crate wires it to Tauri, the clipboard and timers.

// The one macOS call into AppKit (quick_window::use_system_corners) opts in to unsafe.
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#![cfg_attr(target_os = "macos", deny(unsafe_code))]

mod account;
mod attachments;
mod autostart;
mod bank;
mod card;
mod change_password;
mod clipboard;
mod commands;
mod confirm;
mod custom_field;
#[cfg(target_os = "linux")]
mod desktop_entry;
mod device_label;
mod emergency_kit;
mod events;
mod export;
mod health;
mod identity;
mod import;
mod item_input;
mod native_host;
mod pairing;
mod pending_files;
mod qr_scan;
mod quick_access;
mod quick_shortcut;
mod quick_window;
mod removal;
mod scan_slot;
mod secret_store;
mod state;
mod sync;
mod tray;
mod updater;
mod updates;

use havenkeys_bridge::Bridge;
use havenkeys_core::store::Store;
use havenkeys_core::vault::VaultService;
use havenkeys_protocol::endpoint::Endpoint;
use state::AppState;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::plugin::TauriPlugin;
use tauri::{AppHandle, Emitter, Manager, RunEvent, Runtime, Url, WindowEvent};

pub(crate) const VAULT_FILE: &str = "vault.sqlite3";
const AUTO_LOCK_TICK: Duration = Duration::from_secs(5);

/// Only the bundled app may be loaded in the webview. Everything else
/// (remote sites, file://, javascript:, data:) is refused.
fn is_app_url(url: &Url) -> bool {
    match url.scheme() {
        "tauri" => url.host_str() == Some("localhost"),
        "http" | "https" => {
            url.host_str() == Some("tauri.localhost")
                || (cfg!(debug_assertions)
                    && url.host_str() == Some("localhost")
                    && url.port() == Some(1420))
        }
        _ => false,
    }
}

fn navigation_guard<R: Runtime>() -> TauriPlugin<R> {
    tauri::plugin::Builder::new("navigation-guard")
        .on_navigation(|_webview, url| is_app_url(url))
        .build()
}

fn vault_path<R: Runtime>(app: &tauri::App<R>) -> Result<PathBuf, &'static str> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|_| "Could not determine the data directory.")?;
    std::fs::create_dir_all(&dir).map_err(|_| "Could not create the data directory.")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| "Could not secure the data directory.")?;
    }
    Ok(dir.join(VAULT_FILE))
}

/// Open the vault file. A vault this build cannot open must not take the app
/// down with it: a panic in the setup hook leaves the user with a stack
/// trace in a terminal they may not even be looking at. The app opens on an
/// empty in-memory store instead, every command refuses with the returned
/// reason, and the window says what to do.
fn open_store(path: &Path, dir: &Path) -> Result<(Store, Option<state::CmdError>), String> {
    match Store::open(path) {
        Ok(store) => Ok((store, None)),
        Err(e) => Ok((
            Store::open_in_memory().map_err(|e| e.to_string())?,
            Some(state::CmdError::vault_open_failed(e, dir)),
        )),
    }
}

/// Browser integration. The bridge locks through AppState so an
/// extension-initiated lock behaves exactly like any other.
fn browser_bridge(app: &AppHandle, vault: Arc<Mutex<VaultService>>) -> Bridge {
    let lock_handle = app.clone();
    let change_handle = app.clone();
    let save_handle = app.clone();
    let bridge = Bridge::with_writer(
        vault,
        move || {
            if let Some(state) = lock_handle.try_state::<AppState>() {
                state.lock("extension");
            }
        },
        // A login saved from the browser: the item list must refresh
        // (the payload is empty; the UI re-reads the list itself).
        move || {
            let _ = change_handle.emit(state::ITEMS_CHANGED_EVENT, ());
        },
        // A save from the browser is an ordinary write: the server
        // assigns the revision, and only then is it recorded here.
        // The bridge thread waits for it, without the vault lock.
        move |staged| {
            let Some(state) = save_handle.try_state::<AppState>() else {
                return Err(havenkeys_protocol::ErrorCode::Internal);
            };
            let client = state.client().clone();
            tauri::async_runtime::block_on(async move { client.push(staged).await.map(|_| ()) })
                .map_err(sync::bridge_error)
        },
    );
    // "Open in HavenKeys" from the extension popup. The bridge has
    // already checked the item is saved for the page the popup was
    // opened on; this only raises the window and tells the UI.
    let open_handle = app.clone();
    bridge.set_open_item_hook(move |id| {
        tray::show_main_window(&open_handle);
        let _ = open_handle.emit(state::OPEN_ITEM_EVENT, id.to_string());
    });
    // The extension's Unlock: the master password is typed in the quick
    // window, never in the browser.
    let show_handle = app.clone();
    bridge.set_show_unlock_hook(move || quick_window::show_for_browser_unlock(&show_handle));
    // A repeat password change from the browser (spec 2026-10-13): raise the
    // window and ask. Runs on a bridge thread without the vault lock; any
    // failure is a Deny, and the wait ends at the bridge's deadline.
    let confirm_handle = app.clone();
    bridge.set_confirm_update_hook(move |summary, timeout| {
        confirm::ask(&confirm_handle, summary, timeout)
    });
    bridge
}

/// A Secret Key an earlier version (or a keychain that was unavailable
/// then) left in device.json moves to the keychain. Off the setup path: it
/// may wait on the keychain.
fn migrate_secret_key_in_background(app: AppHandle) {
    let _ = std::thread::Builder::new()
        .name("keychain-migrate".into())
        .spawn(move || {
            let state = app.state::<AppState>();
            // Vault before device; the vault guard ends here.
            let account = state.vault().ok().and_then(|v| v.account().ok().flatten());
            if let Some(account) = account {
                if let Ok(mut device) = state.client().device() {
                    device.migrate(account.account_id);
                }
            }
        });
}

/// The auto-lock thread: every tick it locks with the OS session and the
/// idle timer, and pulls from the server when a pull is due.
fn start_auto_lock(handle: AppHandle) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("auto-lock".into())
        .spawn(move || {
            // Lock with the OS session (screen lock) where the
            // platform tells us; see havenkeys-oslock.
            let mut session = havenkeys_oslock::SessionWatcher::new();
            loop {
                std::thread::sleep(AUTO_LOCK_TICK);
                let state = handle.state::<AppState>();
                if session.poll() {
                    state.lock("screen_lock");
                }
                state.auto_lock_tick();
                // Catch up with the server while unlocked, and find it
                // again after it stopped answering. A locked vault has no
                // session, so this simply does not run.
                if state.client().pull_due() {
                    let client = state.client().clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = client.sync_now().await;
                    });
                }
            }
        })?;
    Ok(())
}

/// Create the windows declared in tauri.conf.json. They carry
/// `"create": false` there, so Tauri does not open them before the setup
/// hook runs: a page that loads while the state is not yet managed can call
/// a command that reads it, and in a release build that panic ends the app.
/// Call this only after every `manage`.
fn create_windows(app: &AppHandle) -> tauri::Result<()> {
    for config in &app.config().app.windows {
        tauri::WebviewWindowBuilder::from_config(app, config)?.build()?;
    }
    Ok(())
}

pub fn run() {
    let builder = tauri::Builder::default()
        // First, so a second launch (the app icon while the login launch
        // sits in the tray) hands over to this process and exits before it
        // opens the vault or the bridge.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show_main_window(app);
        }))
        .plugin(navigation_guard())
        // Used from Rust only (autostart.rs). The capability grants the
        // renderer none of the plugin's commands.
        .plugin(autostart::plugin())
        // Used from Rust only (native file picker for imports). The capability
        // grants the renderer no dialog permissions.
        .plugin(tauri_plugin_dialog::init())
        // Used from Rust only (updater.rs). The capability grants the
        // renderer none of the plugin's commands.
        .plugin(tauri_plugin_updater::Builder::new().build());
    // Used from Rust only (quick_shortcut.rs). No capability grants the
    // renderer any of the plugin's commands.
    let app = quick_shortcut::install(builder)
        .setup(|app| {
            let path = vault_path(app)?;
            let dir = path.parent().ok_or("no data directory")?.to_path_buf();
            let (store, storage_error) = open_store(&path, &dir)?;
            let vault = Arc::new(Mutex::new(VaultService::new(store)));
            // Bounded by the keychain timeout; `Device::load` itself reads
            // only device.json.
            let device = havenkeys_client::device::Device::load(
                &dir,
                Box::new(secret_store::OsKeyStore::install()),
            );
            let events = Arc::new(events::DesktopEvents {
                app: app.handle().clone(),
            });
            let client = havenkeys_client::HavenClient::new(
                vault.clone(),
                device,
                storage_error,
                events,
                havenkeys_client::ClientConfig {
                    device_name: device_label::device_label(),
                    vault_path: path.clone(),
                },
            );
            // A wipe of a deleted account that a previous run did not finish.
            client.finish_pending_deletion();
            let bridge = browser_bridge(app.handle(), vault.clone());
            app.manage(AppState::new(client, vault, bridge.clone()));
            migrate_secret_key_in_background(app.handle().clone());
            // Failure (another instance running, unsafe socket directory)
            // disables browser integration but not the app.
            let _ = Endpoint::for_current_user().and_then(|ep| bridge.serve(&ep));
            // Point the browsers at the bundled native host (native_host.rs).
            native_host::register_in_background(dir.clone());
            // Give a running AppImage its dock icon (desktop_entry.rs).
            #[cfg(target_os = "linux")]
            desktop_entry::install_in_background();

            tray::install(app)?;

            // In-app updates: this computer's setting and the daily check.
            app.manage(updater::Updates::new(dir.clone()));
            // Quick Access: this computer's shortcut setting (quick-access.json).
            app.manage(quick_access::QuickAccess::new(dir.clone()));
            create_windows(app.handle())?;
            quick_shortcut::register_in_background(app.handle().clone());
            #[cfg(target_os = "macos")]
            quick_window::use_system_corners(app.handle());
            updater::schedule(app.handle().clone());

            // The window starts hidden (tauri.conf.json). A login launch
            // stays in the tray; any other launch shows it.
            if !autostart::launched_at_login() {
                tray::show_main_window(app.handle());
            }

            start_auto_lock(app.handle().clone())?;
            Ok(())
        })
        .on_window_event(|window, event| {
            // The quick window hides on close and on focus loss, and never
            // locks the vault or quits (quick_window.rs).
            if window.label() == quick_access::QUICK_WINDOW {
                quick_window::on_window_event(window, event);
                return;
            }
            match event {
                // Closing the window hides HavenKeys to the tray instead of
                // quitting: the tray menu's "Open HavenKeys" brings it back, and
                // "Quit HavenKeys" is the way out. The vault is deliberately not
                // locked here — the idle timer keeps running while the window is
                // hidden, so auto-lock still applies (`security-model.md` §5).
                WindowEvent::CloseRequested { api, .. } => {
                    // Closing the main window answers a pending confirmation
                    // with Deny instead of leaving it to time out unseen.
                    if window.label() == tray::MAIN_WINDOW {
                        if let Some(state) = window.app_handle().try_state::<AppState>() {
                            state.confirm.cancel();
                        }
                    }
                    api.prevent_close();
                    let _ = window.hide();
                }
                // The window is actually going away (quit, or the session ending).
                WindowEvent::Destroyed => {
                    let app = window.app_handle();
                    if let Some(state) = app.try_state::<AppState>() {
                        if window.label() == tray::MAIN_WINDOW {
                            state.confirm.cancel();
                        }
                        state.lock("exit");
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::vault_status,
            commands::unlock_vault,
            commands::lock_vault,
            commands::change_master_password,
            commands::record_activity,
            commands::list_items,
            commands::get_item,
            commands::sso_accounts,
            commands::provider_login,
            commands::reveal_secret,
            commands::password_history,
            commands::list_passkeys,
            commands::delete_passkey,
            attachments::pick_files,
            attachments::discard_pending_files,
            attachments::save_attachment,
            attachments::preview_attachment,
            confirm::answer_update_confirmation,
            account::device_status,
            account::account_status,
            account::preview_invite,
            account::open_signup,
            account::open_pricing,
            account::activate_account,
            account::sign_in,
            pairing::pairing_start,
            pairing::pairing_poll,
            pairing::pairing_cancel,
            account::sign_out,
            account::list_devices,
            account::revoke_device,
            removal::remove_device,
            removal::delete_account,
            emergency_kit::get_emergency_kit,
            account::reveal_account_secret_key,
            account::copy_account_field,
            identity::identity_item_id,
            identity::reveal_identity,
            identity::copy_identity_field,
            bank::reveal_bank,
            bank::reveal_bank_field,
            bank::copy_bank_field,
            card::reveal_card,
            card::reveal_card_field,
            card::copy_card_field,
            card::check_card_number,
            custom_field::item_fields,
            custom_field::reveal_item_field,
            custom_field::item_field_totp,
            custom_field::copy_item_field,
            custom_field::open_item_field_url,
            commands::sync_now,
            commands::resync_vault,
            commands::reveal_previous_password,
            commands::get_totp_code,
            commands::copy_secret,
            commands::open_website,
            change_password::open_change_password,
            health::health_report,
            health::set_health_ignored,
            health::open_health_help,
            commands::scan_totp_qr,
            commands::create_item,
            commands::update_item,
            commands::trash_item,
            commands::restore_item,
            commands::purge_item,
            commands::empty_trash,
            commands::list_trash,
            commands::generate_password,
            commands::estimate_master_password,
            commands::copy_generated_password,
            commands::get_settings,
            commands::update_settings,
            commands::set_generator_options,
            autostart::launch_at_login,
            autostart::set_launch_at_login,
            import::import_file,
            import::delete_import_file,
            import::restore_backup,
            export::export_summary,
            export::export_file,
            tray::set_ui_language,
            updater::update_status,
            updater::check_for_update,
            updater::install_update,
            updater::set_update_auto_check,
            quick_shortcut::quick_access_status,
            quick_shortcut::set_quick_access,
            quick_shortcut::set_quick_access_shortcut,
            quick_window::hide_quick_window,
            quick_window::open_in_app,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build the HavenKeys application");

    app.run(|handle, event| {
        if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
            if let Some(state) = handle.try_state::<AppState>() {
                state.lock("exit");
            }
        }
    });
}
