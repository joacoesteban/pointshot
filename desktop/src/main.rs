#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture;
mod clipboard;
mod config;
mod download;
mod i18n;
mod permissions;
mod picker;
mod platform;
mod popup;
mod shortcut;
mod stage;
mod store;
mod toast;
mod tray;
mod tree;
mod window;

use config::Config;
use picker::Picker;
use stage::{MAIN, Stage};
use store::ShotStore;
use tauri::{Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_global_shortcut::{Modifiers as ShortcutModifiers, ShortcutState};

const BACKGROUND_ARG: &str = "--background";
// The modifier the overlay reads as Command: the Command key on macOS, Control elsewhere.
#[cfg(target_os = "macos")]
const COMMAND_MOD: ShortcutModifiers = ShortcutModifiers::SUPER;
#[cfg(not(target_os = "macos"))]
const COMMAND_MOD: ShortcutModifiers = ShortcutModifiers::CONTROL;

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                window::open_main(&app, None, None).ok();
            });
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![BACKGROUND_ARG]),
        ))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state == ShortcutState::Pressed
                        && let Some(action) = app.state::<shortcut::Hotkey>().action(shortcut)
                    {
                        match action.as_str() {
                            "popup" => {
                                let app = app.clone();
                                tauri::async_runtime::spawn(
                                    async move { popup::toggle(&app).ok() },
                                );
                            }
                            _ => {
                                let mask = platform::Modifiers {
                                    shift: shortcut.mods.contains(ShortcutModifiers::SHIFT),
                                    command: shortcut.mods.contains(COMMAND_MOD),
                                };
                                tauri::async_runtime::spawn(stage::start_with_mask(
                                    app.clone(),
                                    action,
                                    mask,
                                ));
                            }
                        }
                    }
                })
                .build(),
        )
        .register_asynchronous_uri_scheme_protocol(store::SCHEME, |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                let response = app
                    .state::<capture::FreezeBuffer>()
                    .protocol_response(&request)
                    .unwrap_or_else(|| app.state::<ShotStore>().protocol_response(&request));
                responder.respond(response);
            });
        })
        .manage(Picker::spawn())
        .manage(Stage::default())
        .manage(capture::FreezeBuffer::default())
        .manage(shortcut::Hotkey::default())
        .manage(window::MainState::default())
        .manage(toast::ToastState::default())
        .setup(|app| {
            let config = Config::for_app(app.handle())?;
            let shortcuts = config.shortcuts();
            app.manage(config);
            app.manage(ShotStore::for_app(app.handle())?);
            app.state::<shortcut::Hotkey>()
                .restore(app.handle(), &shortcuts);
            tray::setup(app.handle())?;
            platform::watch_layout(app.handle());
            platform::watch_screens(app.handle());
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                handle.state::<Stage>().warm(&handle).await;
            });
            let background =
                std::env::args().any(|arg| arg == BACKGROUND_ARG) && platform::tray_supported();
            if background {
                window::sync_activation_policy(app.handle());
            } else {
                window::open_main(app.handle(), None, None)?;
            }
            Ok(())
        })
        .on_window_event(|window, event| match (window.label(), event) {
            (MAIN, WindowEvent::Destroyed) => {
                window::main_destroyed(window.app_handle());
                // The hidden overlays and toast are windows too, so without a tray to stay in, closing the library quits outright.
                if !platform::tray_supported() {
                    window.app_handle().exit(0);
                }
            }
            (label, WindowEvent::Destroyed) => window.state::<Stage>().closed(label),
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            stage::capture,
            popup::toggle_popup,
            stage::aim,
            stage::walk,
            stage::pick,
            stage::focus,
            stage::cancel,
            stage::overlay_ready,
            stage::set_area_mode,
            stage::overlay_state,
            stage::sample_loupe,
            toast::toast_current,
            toast::toast_ready,
            toast::toast_hover,
            toast::toast_dismiss,
            toast::toast_copy,
            toast::toast_save,
            toast::toast_drag,
            toast::pin_shot,
            clipboard::copy,
            clipboard::copy_text,
            config::storage_get,
            config::storage_set,
            config::get_show_in_dock,
            config::set_show_in_dock,
            config::get_freeze_frame,
            config::set_freeze_frame,
            download::download,
            permissions::permissions,
            permissions::grant,
            shortcut::get_shortcuts,
            shortcut::set_shortcut,
            shortcut::resolve_shortcut,
            shortcut::pause_shortcut,
            store::list_shots,
            store::get_shot,
            store::save_shot,
            store::remove_shots,
            store::shot_image_url,
            window::take_pending,
            window::open_shot,
            window::open_options,
            window::autostart_enabled,
            window::set_autostart,
            window::is_macos
        ])
        .build(tauri::generate_context!())
        .expect("the app builds")
        .run(|app, event| match event {
            // Keep running in the tray after closing the library window; explicit quit passes Some(code).
            RunEvent::ExitRequested { api, code, .. }
                if code.is_none() && platform::tray_supported() =>
            {
                api.prevent_exit();
            }
            RunEvent::Exit => {
                app.state::<Stage>().destroy_all(app);
                tauri::async_runtime::block_on(app.state::<Picker>().finish(None, false));
            }
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => {
                window::open_main(app, None, None).ok();
            }
            _ => {}
        });
}
