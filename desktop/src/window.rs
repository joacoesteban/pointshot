use crate::config::Config;
use crate::download;
use crate::stage::MAIN;
use serde::Serialize;
use std::sync::{Mutex, PoisonError};
use tauri::webview::{DownloadEvent, NewWindowResponse};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_opener::OpenerExt;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenShot {
    pub id: String,
    pub view: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pending {
    pub view: Option<String>,
    pub open_shot: Option<OpenShot>,
    pub failed: Option<String>,
    pub permissions: bool,
}

impl Pending {
    fn merge(&mut self, next: Self) {
        if next.view.is_some() {
            self.view = next.view;
        }
        if next.open_shot.is_some() {
            self.open_shot = next.open_shot;
        }
        if next.failed.is_some() {
            self.failed = next.failed;
        }
        self.permissions |= next.permissions;
    }
}

#[derive(Default)]
pub struct MainState {
    pending: Mutex<Option<Pending>>,
}

impl MainState {
    fn push(&self, next: Pending) {
        let mut slot = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        match slot.as_mut() {
            Some(current) => current.merge(next),
            None => *slot = Some(next),
        }
    }

    fn take(&self) -> Option<Pending> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

#[cfg(target_os = "macos")]
fn set_policy(app: &AppHandle, regular: bool) {
    let policy = match regular {
        true => tauri::ActivationPolicy::Regular,
        false => tauri::ActivationPolicy::Accessory,
    };
    app.set_activation_policy(policy).ok();
}

#[cfg(not(target_os = "macos"))]
fn set_policy(_: &AppHandle, _: bool) {}

pub fn main_destroyed(app: &AppHandle) {
    let regular = app
        .try_state::<Config>()
        .is_some_and(|config| config.show_in_dock());
    set_policy(app, regular);
}

// On macOS, switch between Accessory (menu-bar-only) when no library window is open and Regular when it is, unless the user chose to keep it in the Dock.
pub fn sync_activation_policy(app: &AppHandle) {
    let regular = app.get_webview_window(MAIN).is_some()
        || app
            .try_state::<Config>()
            .is_some_and(|config| config.show_in_dock());
    set_policy(app, regular);
}

pub fn open_main(
    app: &AppHandle,
    view: Option<&str>,
    pending: Option<Pending>,
) -> tauri::Result<()> {
    set_policy(app, true);
    let mut queued = pending.unwrap_or_default();
    if queued.view.is_none() {
        queued.view = view.map(ToOwned::to_owned);
    }
    let permissions = queued.permissions;
    let has_pending = queued.view.is_some()
        || queued.open_shot.is_some()
        || queued.failed.is_some()
        || queued.permissions;
    if has_pending {
        app.state::<MainState>().push(queued);
    }
    if let Some(main) = app.get_webview_window(MAIN) {
        if has_pending {
            app.emit_to(MAIN, "pending", ()).ok();
        }
        if permissions {
            app.emit_to(MAIN, "permissions", ()).ok();
        }
        main.unminimize().ok();
        main.show().ok();
        main.set_focus().ok();
        return Ok(());
    }
    let mut config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == MAIN)
        .ok_or_else(|| tauri::Error::InvalidWebviewUrl("the config declares the main window"))?
        .clone();
    if let Some(view) = view {
        config.url = WebviewUrl::App(format!("index.html#{view}").into());
    }
    let handle = app.clone();
    // Without a handler the webview drops downloads.
    // Links that open a new window, like the options page's footer, go to the default browser instead.
    let window = WebviewWindowBuilder::from_config(app, &config)?
        .on_download(|webview, event| {
            if let DownloadEvent::Requested { destination, .. } = event {
                download::place(webview.app_handle(), destination);
            }
            true
        })
        .on_new_window(move |url, _| {
            if let "http" | "https" = url.scheme() {
                handle.opener().open_url(url.as_str(), None::<&str>).ok();
            }
            NewWindowResponse::Deny
        })
        .build()?;
    window.set_focus().ok();
    Ok(())
}

#[tauri::command]
pub fn take_pending(state: State<'_, MainState>) -> Option<Pending> {
    state.take()
}

// Creating a webview from a sync command deadlocks on Windows (wry#583), so commands that may open main are async.
#[tauri::command]
pub async fn open_shot(app: AppHandle, id: String, view: String) -> Result<(), String> {
    open_main(
        &app,
        Some("library"),
        Some(Pending {
            open_shot: Some(OpenShot { id, view }),
            ..Default::default()
        }),
    )
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn open_options(app: AppHandle, view: String) -> Result<(), String> {
    open_main(&app, Some(&view), None).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn autostart_enabled(app: AppHandle) -> Result<bool, String> {
    app.autolaunch()
        .is_enabled()
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    let autolaunch = app.autolaunch();
    match enabled {
        true => autolaunch.enable(),
        false => autolaunch.disable(),
    }
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn is_macos() -> bool {
    cfg!(target_os = "macos")
}
