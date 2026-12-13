use image::RgbaImage;
use tauri::AppHandle;
use tauri::ipc::{InvokeBody, Request};
use tauri_plugin_clipboard_manager::ClipboardExt;

pub fn write_png(app: &AppHandle, png_bytes: &[u8]) -> Result<(), String> {
    crate::platform::write_clipboard_png(app, png_bytes)
}

#[cfg(target_os = "macos")]
pub fn write_capture(app: &AppHandle, _: &RgbaImage, png_bytes: &[u8]) -> Result<(), String> {
    crate::platform::write_clipboard_png(app, png_bytes)
}

#[cfg(not(target_os = "macos"))]
pub fn write_capture(app: &AppHandle, image: &RgbaImage, _: &[u8]) -> Result<(), String> {
    crate::platform::write_clipboard_rgba(app, image)
}

// The library sends the PNG as the request's raw body, which spares encoding its bytes as a JSON array.
#[tauri::command]
pub fn copy(app: AppHandle, request: Request<'_>) -> Result<(), String> {
    let InvokeBody::Raw(png) = request.body() else {
        return Err("the clipboard takes a PNG".into());
    };
    write_png(&app, png)
}

#[tauri::command]
pub fn copy_text(app: AppHandle, text: String) -> Result<(), String> {
    app.clipboard()
        .write_text(text)
        .map_err(|error| error.to_string())
}
