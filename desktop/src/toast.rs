use crate::stage::Screen;
use crate::store::{ShotStore, is_valid_id};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tauri::{
    AppHandle, Emitter, EventTarget, Manager, PhysicalPosition, PhysicalSize, State, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder,
};

pub const TOAST: &str = "toast";
const PIN_PREFIX: &str = "pin-";
const TOAST_SIZE: (f64, f64) = (368., 144.);
const TOAST_MARGIN: f64 = 20.;
const DISMISS_AFTER: Duration = Duration::from_millis(5000);
const RESUME_AFTER: Duration = Duration::from_millis(2500);
// A pinned shot fits in this share of its display, and its shorter side is at least this many points.
const PIN_SHARE: f64 = 0.6;
const PIN_MIN_SIDE: f64 = 160.;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToastShot {
    pub id: String,
    pub created_at: i64,
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub thumbnail: String,
    pub full: String,
}

#[derive(Default)]
struct Inner {
    current: Option<ToastShot>,
    generation: u64,
    hovered: bool,
}

// Every change bumps the generation, so a timer armed before it finds it stale and leaves the toast alone.
#[derive(Default)]
pub struct ToastState(Mutex<Inner>);

impl ToastState {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn present(&self, shot: ToastShot) -> u64 {
        let mut inner = self.inner();
        inner.current = Some(shot);
        inner.hovered = false;
        inner.generation += 1;
        inner.generation
    }

    pub fn current(&self) -> Option<ToastShot> {
        self.inner().current.clone()
    }

    pub fn set_hovered(&self, hovered: bool) -> Option<u64> {
        let mut inner = self.inner();
        inner.hovered = hovered;
        match (hovered, inner.current.is_some()) {
            (true, _) => {
                inner.generation += 1;
                None
            }
            (false, true) => {
                inner.generation += 1;
                Some(inner.generation)
            }
            (false, false) => None,
        }
    }

    pub fn dismiss(&self) {
        let mut inner = self.inner();
        inner.generation += 1;
        inner.current = None;
        inner.hovered = false;
    }

    pub fn should_dismiss(&self, generation: u64) -> bool {
        let mut inner = self.inner();
        let due = inner.generation == generation && !inner.hovered && inner.current.is_some();
        if due {
            inner.current = None;
        }
        due
    }
}

fn schedule_dismiss(app: AppHandle, generation: u64, delay: Duration) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(delay).await;
        if app.state::<ToastState>().should_dismiss(generation) {
            app.get_webview_window(TOAST).map(|window| window.hide());
        }
    });
}

fn points(value: f64, scale: f64) -> i32 {
    (value * scale).round() as i32
}

fn toast_placement(screen: &Screen) -> Screen {
    let Screen {
        origin,
        size,
        scale,
    } = *screen;
    let width = points(TOAST_SIZE.0, scale);
    let height = points(TOAST_SIZE.1, scale);
    let inset = points(TOAST_MARGIN, scale);
    Screen {
        origin: PhysicalPosition::new(
            origin.x + size.width as i32 - width - inset,
            origin.y + size.height as i32 - height - inset,
        ),
        size: PhysicalSize::new(width.max(1) as u32, height.max(1) as u32),
        scale,
    }
}

// Scales down to fit the display's share and up to the minimum side, but never past either bound, so the aspect ratio holds.
fn pin_size(width: u32, height: u32, screen_width: f64, screen_height: f64) -> (f64, f64) {
    let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let fit = (screen_width * PIN_SHARE / width).min(screen_height * PIN_SHARE / height);
    let scale = (PIN_MIN_SIDE / width.min(height)).max(1.).min(fit);
    (width * scale, height * scale)
}

fn pin_placement(screen: &Screen, (width, height): (f64, f64)) -> Screen {
    let size = PhysicalSize::new(
        points(width, screen.scale).max(1) as u32,
        points(height, screen.scale).max(1) as u32,
    );
    Screen {
        origin: PhysicalPosition::new(
            screen.origin.x + (screen.size.width as i32 - size.width as i32) / 2,
            screen.origin.y + (screen.size.height as i32 - size.height as i32) / 2,
        ),
        size,
        scale: screen.scale,
    }
}

// Only the last segment survives, without characters any platform refuses in a file name.
fn sanitize_drag_name(filename: &str) -> String {
    let last = filename.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned = last
        .chars()
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect::<String>();
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let stem = match trimmed.to_ascii_lowercase().ends_with(".png") {
        true => {
            trimmed[..trimmed.len() - 4].trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        }
        false => trimmed,
    };
    let stem = match stem.is_empty() {
        true => "Pointshot".to_string(),
        false => stem.chars().take(200).collect(),
    };
    format!("{stem}.png")
}

fn active_screen(app: &AppHandle) -> Option<Screen> {
    crate::stage::monitor(app)
        .or_else(|| app.primary_monitor().ok().flatten())
        .map(|monitor| Screen {
            origin: *monitor.position(),
            size: *monitor.size(),
            scale: monitor.scale_factor(),
        })
}

fn full_png(app: &AppHandle, id: &str) -> Result<Vec<u8>, String> {
    app.state::<ShotStore>()
        .read_asset("full", id)
        .map(|(bytes, _)| bytes)
        .ok_or_else(|| format!("shot {id} not found"))
}

pub fn show(app: &AppHandle, shot_id: &str) -> tauri::Result<()> {
    let Some(dto) = app.state::<ShotStore>().get(shot_id) else {
        return Ok(());
    };
    let shot = ToastShot {
        full: crate::store::protocol_url("full", &dto.id),
        id: dto.id,
        created_at: dto.created_at,
        url: dto.url,
        title: dto.title,
        width: dto.width,
        height: dto.height,
        thumbnail: dto.thumbnail,
    };
    let Some(screen) = active_screen(app) else {
        return Ok(());
    };
    let place = toast_placement(&screen);
    let generation = app.state::<ToastState>().present(shot.clone());
    match app.get_webview_window(TOAST) {
        Some(existing) => {
            crate::platform::place(&existing, &place)?;
            crate::platform::floating(&existing).ok();
            app.emit_to(EventTarget::webview_window(TOAST), "toast-shot", &shot)?;
            existing.show()?;
        }
        None => {
            let window =
                WebviewWindowBuilder::new(app, TOAST, WebviewUrl::App("toast.html".into()))
                    .title("Pointshot")
                    .inner_size(TOAST_SIZE.0, TOAST_SIZE.1)
                    .position(
                        f64::from(place.origin.x) / screen.scale,
                        f64::from(place.origin.y) / screen.scale,
                    )
                    .transparent(true)
                    .decorations(false)
                    .shadow(false)
                    .always_on_top(true)
                    .visible_on_all_workspaces(true)
                    .skip_taskbar(true)
                    .resizable(false)
                    .focused(false)
                    .visible(false)
                    .build()?;
            crate::platform::floating(&window)?;
            crate::platform::place(&window, &place)?;
            window.show()?;
        }
    }
    schedule_dismiss(app.clone(), generation, DISMISS_AFTER);
    Ok(())
}

pub fn hide(app: &AppHandle) {
    app.state::<ToastState>().dismiss();
    app.get_webview_window(TOAST).map(|window| window.hide());
}

#[tauri::command]
pub fn toast_current(state: State<'_, ToastState>) -> Option<ToastShot> {
    state.current()
}

#[tauri::command]
pub fn toast_hover(app: AppHandle, state: State<'_, ToastState>, hovered: bool) {
    if let Some(generation) = state.set_hovered(hovered) {
        schedule_dismiss(app, generation, RESUME_AFTER);
    }
}

#[tauri::command]
pub fn toast_dismiss(app: AppHandle) {
    hide(&app);
}

#[tauri::command]
pub async fn toast_copy(app: AppHandle, id: String) -> Result<(), String> {
    let bytes = full_png(&app, &id)?;
    crate::clipboard::write_png(&app, &bytes)
}

#[tauri::command]
pub async fn toast_save(
    app: AppHandle,
    id: String,
    filename: String,
    save_as: bool,
) -> Result<bool, String> {
    let bytes = full_png(&app, &id)?;
    crate::download::save_bytes(&app, &bytes, &filename, save_as)
        .map_err(|error| format!("{error:#}"))
}

// The drag carries a copy under the shot's file name, since the store names its files by ID.
#[tauri::command]
pub async fn toast_drag(
    window: WebviewWindow,
    app: AppHandle,
    id: String,
    filename: String,
) -> Result<(), String> {
    let source = app
        .state::<ShotStore>()
        .full_path(&id)
        .ok_or_else(|| format!("shot {id} not found"))?;
    let staged = || -> anyhow::Result<PathBuf> {
        let folder = app.path().app_cache_dir()?.join("drag");
        std::fs::create_dir_all(&folder)?;
        let path = folder.join(sanitize_drag_name(&filename));
        std::fs::copy(&source, &path)?;
        Ok(path)
    };
    let staged = staged().map_err(|error| format!("{error:#}"))?;
    crate::platform::start_drag(&window, &staged)
}

// Async, because creating a webview from a synchronous command deadlocks on Windows (wry#583).
#[tauri::command]
pub async fn pin_shot(app: AppHandle, id: String) -> Result<(), String> {
    let failed = |error: tauri::Error| error.to_string();
    let shot = is_valid_id(&id)
        .then(|| app.state::<ShotStore>().get(&id))
        .flatten()
        .ok_or_else(|| format!("shot {id} not found"))?;
    let label = format!("{PIN_PREFIX}{id}");
    if let Some(existing) = app.get_webview_window(&label) {
        existing.unminimize().map_err(failed)?;
        return existing.show().map_err(failed);
    }
    let screen = active_screen(&app).ok_or("no display to pin to")?;
    let size = pin_size(
        shot.width,
        shot.height,
        f64::from(screen.size.width) / screen.scale,
        f64::from(screen.size.height) / screen.scale,
    );
    let place = pin_placement(&screen, size);
    let window = WebviewWindowBuilder::new(
        &app,
        &label,
        WebviewUrl::App(format!("pin.html?id={id}").into()),
    )
    .title(shot.title.as_str())
    .inner_size(size.0, size.1)
    .position(
        f64::from(place.origin.x) / screen.scale,
        f64::from(place.origin.y) / screen.scale,
    )
    .transparent(true)
    .decorations(false)
    .shadow(true)
    .always_on_top(true)
    .visible_on_all_workspaces(true)
    .skip_taskbar(true)
    .resizable(true)
    .focused(false)
    .visible(false)
    .build()
    .map_err(failed)?;
    crate::platform::floating(&window).map_err(failed)?;
    crate::platform::place(&window, &place).map_err(failed)?;
    window.show().map_err(failed)?;
    hide(&app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(id: &str) -> ToastShot {
        ToastShot {
            id: id.into(),
            created_at: 1,
            url: "app:Finder".into(),
            title: "Finder".into(),
            width: 4,
            height: 2,
            thumbnail: format!("shot://localhost/thumb/{id}"),
            full: format!("shot://localhost/full/{id}"),
        }
    }

    fn screen(x: i32, y: i32, width: u32, height: u32, scale: f64) -> Screen {
        Screen {
            origin: PhysicalPosition::new(x, y),
            size: PhysicalSize::new(width, height),
            scale,
        }
    }

    #[test]
    fn a_new_shot_outlives_the_earlier_timer() {
        let state = ToastState::default();
        let first = state.present(shot("a"));
        let second = state.present(shot("b"));
        assert_ne!(first, second);
        assert!(!state.should_dismiss(first));
        assert_eq!(state.current(), Some(shot("b")));
        assert!(state.should_dismiss(second));
        assert_eq!(state.current(), None);
        assert!(!state.should_dismiss(second));
    }

    #[test]
    fn hovering_holds_the_toast() {
        let state = ToastState::default();
        let generation = state.present(shot("a"));
        assert_eq!(state.set_hovered(true), None);
        assert!(!state.should_dismiss(generation));
        assert_eq!(state.current(), Some(shot("a")));
    }

    #[test]
    fn leaving_rearms_a_fresh_timer() {
        let state = ToastState::default();
        let generation = state.present(shot("a"));
        state.set_hovered(true);
        let resumed = state.set_hovered(false).unwrap();
        assert!(!state.should_dismiss(generation));
        assert!(state.should_dismiss(resumed));
        assert_eq!(state.current(), None);
        assert_eq!(state.set_hovered(false), None);
    }

    #[test]
    fn dismissing_clears_and_disarms() {
        let state = ToastState::default();
        let generation = state.present(shot("a"));
        state.set_hovered(true);
        state.dismiss();
        assert_eq!(state.current(), None);
        assert!(!state.should_dismiss(generation));
        assert_eq!(state.set_hovered(false), None);
    }

    #[test]
    fn places_the_toast_bottom_right() {
        assert_eq!(
            toast_placement(&screen(0, 0, 1920, 1080, 1.)),
            screen(1532, 916, 368, 144, 1.)
        );
        assert_eq!(
            toast_placement(&screen(0, 0, 2880, 1800, 2.)),
            screen(2104, 1472, 736, 288, 2.)
        );
        assert_eq!(
            toast_placement(&screen(-1920, 200, 1920, 1080, 1.)),
            screen(-388, 1116, 368, 144, 1.)
        );
        assert_eq!(
            toast_placement(&screen(2880, -400, 3024, 1964, 2.)),
            screen(5128, 1236, 736, 288, 2.)
        );
    }

    #[test]
    fn pins_keep_the_aspect_ratio_within_the_display() {
        let (width, height) = pin_size(4000, 1000, 1920., 1080.);
        assert_eq!(width, 1152.);
        assert_eq!(height, 288.);
        let (width, height) = pin_size(1000, 3000, 1920., 1080.);
        assert_eq!((width, height), (216., 648.));
    }

    #[test]
    fn pins_grow_tiny_shots_to_the_minimum() {
        assert_eq!(pin_size(50, 40, 1920., 1080.), (200., 160.));
        assert_eq!(pin_size(0, 0, 1920., 1080.), (160., 160.));
    }

    #[test]
    fn pins_keep_medium_shots_at_their_size() {
        assert_eq!(pin_size(800, 600, 1920., 1080.), (800., 600.));
        assert_eq!(pin_size(160, 400, 1920., 1080.), (160., 400.));
    }

    #[test]
    fn centers_pins_on_the_display() {
        assert_eq!(
            pin_placement(&screen(100, 50, 2880, 1800, 2.), (800., 600.)),
            screen(740, 350, 1600, 1200, 2.)
        );
    }

    #[test]
    fn drag_names_stay_in_their_folder() {
        assert_eq!(sanitize_drag_name("Finder.png"), "Finder.png");
        assert_eq!(sanitize_drag_name("Finder"), "Finder.png");
        assert_eq!(sanitize_drag_name("shot.PNG"), "shot.png");
        assert_eq!(sanitize_drag_name("../../etc/passwd"), "passwd.png");
        assert_eq!(sanitize_drag_name("..\\..\\boot.ini"), "boot.ini.png");
        assert_eq!(
            sanitize_drag_name("a:b*c?\"<>|\u{7}.png"),
            "a_b_c______.png"
        );
        assert_eq!(sanitize_drag_name(".."), "Pointshot.png");
        assert_eq!(sanitize_drag_name("folder/"), "Pointshot.png");
        assert_eq!(sanitize_drag_name("  .hidden.png. "), "hidden.png");
        assert_eq!(sanitize_drag_name(""), "Pointshot.png");
        assert_eq!(sanitize_drag_name("café"), "café.png");
    }
}
