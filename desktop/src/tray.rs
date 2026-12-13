use crate::config::Config;
use crate::{i18n, platform};
use std::collections::BTreeMap;
use tauri::menu::{Menu, MenuBuilder, MenuItem, MenuItemBuilder};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};

pub const TRAY_ID: &str = "pointshot";

// Menu ids double as the shortcut actions, so an item shows the accelerator recorded for its action.
const SECTIONS: [&[(&str, &str)]; 3] = [
    &[
        ("element", "commandPick"),
        ("area", "commandSelection"),
        ("visible", "commandVisible"),
        ("page", "commandPage"),
    ],
    &[("popup", "commandToggle"), ("library", "libraryTitle")],
    &[("quit", "quit")],
];

fn item(
    app: &AppHandle,
    shortcuts: &BTreeMap<String, String>,
    (id, key): (&str, &str),
) -> tauri::Result<MenuItem<Wry>> {
    let builder = MenuItemBuilder::with_id(id, i18n::message(key));
    match shortcuts.get(id) {
        Some(accelerator) if !accelerator.is_empty() => builder.accelerator(accelerator),
        _ => builder,
    }
    .build(app)
}

fn build_menu(app: &AppHandle, shortcuts: &BTreeMap<String, String>) -> tauri::Result<Menu<Wry>> {
    let sections = SECTIONS
        .iter()
        .map(|section| {
            section
                .iter()
                .map(|&entry| item(app, shortcuts, entry))
                .collect::<tauri::Result<Vec<_>>>()
        })
        .collect::<tauri::Result<Vec<_>>>()?;
    sections
        .iter()
        .enumerate()
        .fold(MenuBuilder::new(app), |builder, (index, section)| {
            let builder = match index {
                0 => builder,
                _ => builder.separator(),
            };
            section
                .iter()
                .fold(builder, |builder, item| builder.item(item))
        })
        .build()
}

pub fn setup(app: &AppHandle) -> tauri::Result<()> {
    if !platform::tray_supported() {
        return Ok(());
    }
    let menu = build_menu(app, &app.state::<Config>().shortcuts())?;
    let builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Pointshot")
        .show_menu_on_left_click(true)
        .menu(&menu);
    match app.default_window_icon().cloned() {
        Some(icon) => builder.icon(icon),
        None => builder,
    }
    .on_menu_event(|app, event| match event.id().0.as_str() {
        mode @ ("element" | "area" | "visible" | "page") => {
            tauri::async_runtime::spawn(crate::stage::start(app.clone(), mode.to_string()));
        }
        "popup" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move { crate::popup::toggle(&app).ok() });
        }
        "library" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                crate::window::open_main(&app, Some("library"), None).ok();
            });
        }
        "quit" => app.exit(0),
        _ => {}
    })
    .build(app)?;
    Ok(())
}

pub fn refresh(app: &AppHandle) -> tauri::Result<()> {
    if !platform::tray_supported() {
        return Ok(());
    }
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        tray.set_menu(Some(build_menu(app, &app.state::<Config>().shortcuts())?))?;
    }
    Ok(())
}
