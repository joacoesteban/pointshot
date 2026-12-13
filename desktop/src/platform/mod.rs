#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod macos_capture;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{Accessibility, floating, focus, tray_supported, ungrab};
#[cfg(target_os = "macos")]
pub use macos::{
    Accessibility, capture_loupe, cursor, floating, grab, grant, logical_code, modifiers,
    offstage_delay, overlay, permissions, physical_code, pin_window, pixels_per_unit, place,
    reposition, start_drag, ungrab, watch_layout, watch_screens,
};
#[cfg(target_os = "macos")]
pub use macos_capture::write_clipboard_png;
#[cfg(target_os = "windows")]
pub use windows::{Accessibility, floating, focus, grab, modifiers, overlay, ungrab};

// The modifiers held when a session starts, so the overlay opens in the mode they pick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Modifiers {
    pub shift: bool,
    pub command: bool,
}

#[cfg(target_os = "linux")]
pub fn modifiers() -> Modifiers {
    Modifiers::default()
}

#[cfg(not(target_os = "macos"))]
pub fn watch_screens(_: &tauri::AppHandle) {}

// Elsewhere a pinned capture floats as a toast does.
#[cfg(not(target_os = "macos"))]
pub fn pin_window(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    floating(window)
}

// Without a native drag-out, the file shows in its folder for the user to drag from there.
#[cfg(not(target_os = "macos"))]
pub fn start_drag(window: &tauri::WebviewWindow, path: &std::path::Path) -> Result<(), String> {
    use tauri::Manager;
    use tauri_plugin_opener::OpenerExt;
    window
        .app_handle()
        .opener()
        .reveal_item_in_dir(path)
        .map_err(|error| error.to_string())
}

#[cfg(not(target_os = "macos"))]
pub fn cursor(app: &tauri::AppHandle) -> Option<crate::tree::Point> {
    let tauri::PhysicalPosition { x, y } = app.cursor_position().ok()?;
    Some(crate::tree::Point { x, y })
}

// Only macOS asks for permissions to read other apps and the screen.
#[cfg(not(target_os = "macos"))]
pub fn permissions() -> crate::permissions::Permissions {
    crate::permissions::Permissions {
        accessibility: true,
        screen: true,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn grant(_: crate::permissions::Permission) {}

#[cfg(not(target_os = "linux"))]
pub fn tray_supported() -> bool {
    true
}

#[cfg(not(target_os = "macos"))]
pub fn pixels_per_unit(_: f64) -> f64 {
    1.
}

#[cfg(not(target_os = "macos"))]
pub fn physical_code(
    _: &tauri::AppHandle,
    code: tauri_plugin_global_shortcut::Code,
) -> tauri_plugin_global_shortcut::Code {
    code
}

#[cfg(not(target_os = "macos"))]
pub fn logical_code(
    _: &tauri::AppHandle,
    code: tauri_plugin_global_shortcut::Code,
) -> tauri_plugin_global_shortcut::Code {
    code
}

#[cfg(not(target_os = "macos"))]
pub fn watch_layout(_: &tauri::AppHandle) {}

#[cfg(not(target_os = "macos"))]
pub fn place(window: &tauri::WebviewWindow, screen: &crate::stage::Screen) -> tauri::Result<()> {
    reposition(window, screen)
}

#[cfg(not(target_os = "macos"))]
pub fn reposition(
    window: &tauri::WebviewWindow,
    screen: &crate::stage::Screen,
) -> tauri::Result<()> {
    window.set_position(screen.origin)?;
    window.set_size(screen.size)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn overlay(_: &tauri::WebviewWindow) -> tauri::Result<()> {
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn grab(_: &tauri::AppHandle, _: bool) -> tauri::Result<()> {
    Ok(())
}

// macOS routes the keys to the overlay under the pointer itself.
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn focus(_: &tauri::WebviewWindow) -> tauri::Result<()> {
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Key {
    #[serde(rename = "type")]
    kind: &'static str,
    key: &'static str,
    code: &'static str,
    shift_key: bool,
    ctrl_key: bool,
    alt_key: bool,
    meta_key: bool,
}

// Long enough for the window server to take the overlays off screen before the capture.
#[cfg(not(target_os = "macos"))]
pub fn offstage_delay() -> std::time::Duration {
    std::time::Duration::from_millis(200)
}

#[cfg(not(target_os = "macos"))]
pub fn write_clipboard_rgba(
    app: &tauri::AppHandle,
    image: &image::RgbaImage,
) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard()
        .write_image(&tauri::image::Image::new(
            image.as_raw(),
            image.width(),
            image.height(),
        ))
        .map_err(|error| error.to_string())
}

#[cfg(not(target_os = "macos"))]
pub fn write_clipboard_png(app: &tauri::AppHandle, png_bytes: &[u8]) -> Result<(), String> {
    let image = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
        .map_err(|error| error.to_string())?
        .to_rgba8();
    write_clipboard_rgba(app, &image)
}

// xcap measures monitors in physical pixels, the units Windows frames are in, so each slice maps one to one onto the frame.
#[cfg(target_os = "windows")]
fn xcap_slice(
    monitor: &xcap::Monitor,
    area: crate::tree::Frame,
) -> anyhow::Result<crate::capture::DisplaySlice> {
    let round = |value: f64| value.round() as i32;
    let (left, top) = (round(area.x) - monitor.x()?, round(area.y) - monitor.y()?);
    let right = (left + round(area.width)).min(i32::try_from(monitor.width()?)?);
    let bottom = (top + round(area.height)).min(i32::try_from(monitor.height()?)?);
    let (left, top) = (left.max(0), top.max(0));
    Ok(crate::capture::DisplaySlice {
        frame: area,
        scale: f64::from(monitor.scale_factor()?),
        image: monitor.capture_region(
            u32::try_from(left)?,
            u32::try_from(top)?,
            u32::try_from(right - left)?,
            u32::try_from(bottom - top)?,
        )?,
        icc_profile: None,
    })
}

#[cfg(target_os = "windows")]
fn xcap_frame(monitor: &xcap::Monitor) -> anyhow::Result<crate::tree::Frame> {
    Ok(crate::tree::Frame {
        x: f64::from(monitor.x()?),
        y: f64::from(monitor.y()?),
        width: f64::from(monitor.width()?),
        height: f64::from(monitor.height()?),
    })
}

#[cfg(target_os = "windows")]
fn xcap_capture(frame: crate::tree::Frame) -> anyhow::Result<crate::capture::CapturedImage> {
    let slices = xcap::Monitor::all()?
        .iter()
        .map(|monitor| Ok((monitor, xcap_frame(monitor)?)))
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(monitor, bounds)| {
            crate::capture::intersect(frame, bounds).map(|area| xcap_slice(monitor, area))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    crate::capture::composite_slices(frame, &slices, false)
}

#[cfg(target_os = "windows")]
fn xcap_capture_displays() -> anyhow::Result<Vec<crate::capture::DisplaySlice>> {
    xcap::Monitor::all()?
        .iter()
        .map(|monitor| xcap_slice(monitor, xcap_frame(monitor)?))
        .collect()
}
