use tauri::window::{Effect, EffectState, EffectsBuilder};
use tauri::{AppHandle, Manager, PhysicalPosition, WebviewUrl, WebviewWindowBuilder};

pub const POPUP: &str = "popup";
// The extension's popup: 420 points wide, 24 from the top right corner, and the bg-blur radius. The window fits its height to the popup.
const WIDTH: f64 = 420.;
const MARGIN: f64 = 24.;
const RADIUS: f64 = 16.;

// The window lives on hidden once opened, so it keeps where it was dragged until the app quits.
pub fn toggle(app: &AppHandle) -> tauri::Result<()> {
    match app.get_webview_window(POPUP) {
        Some(popup) if popup.is_visible()? => popup.hide(),
        Some(popup) => {
            popup.show()?;
            popup.set_focus()
        }
        None => open(app),
    }
}

// It shows itself once it has measured the popup.
fn open(app: &AppHandle) -> tauri::Result<()> {
    let builder = WebviewWindowBuilder::new(app, POPUP, WebviewUrl::App("popup.html".into()))
        .title("Pointshot")
        .inner_size(WIDTH, WIDTH)
        .transparent(true)
        .decorations(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .resizable(false)
        .effects(
            EffectsBuilder::new()
                .effect(Effect::Popover)
                .state(EffectState::Active)
                .radius(RADIUS)
                .build(),
        )
        .visible(false);
    match corner(app) {
        Some((x, y)) => builder.position(x, y),
        None => builder.center(),
    }
    .build()
    .map(|_| ())
}

fn corner(app: &AppHandle) -> Option<(f64, f64)> {
    let PhysicalPosition { x, y } = app.cursor_position().ok()?;
    let monitor = app.monitor_from_point(x, y).ok().flatten()?;
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    Some((
        f64::from(area.position.x + area.size.width as i32) / scale - WIDTH - MARGIN,
        f64::from(area.position.y) / scale + MARGIN,
    ))
}

#[tauri::command]
pub async fn toggle_popup(app: AppHandle) -> Result<(), String> {
    toggle(&app).map_err(|error| error.to_string())
}
