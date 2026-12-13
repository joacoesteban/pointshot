use crate::capture::{self, CaptureRequest, CapturedImage, FreezeBuffer};
use crate::clipboard;
use crate::config::Config;
use crate::i18n;
use crate::picker::{Aimed, Picker, Source, Target};
use crate::platform;
use crate::popup::POPUP;
use crate::store::{NewShotMeta, ShotStore};
use crate::tree::{Frame, Point, Step};
use crate::window::{self, Pending};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{
    AppHandle, Emitter, Manager, Monitor, PhysicalPosition, PhysicalSize, State, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder,
};
use tokio::sync::oneshot;

pub const MAIN: &str = "main";
const TOAST_PREFIX: &str = "toast-";
// Room for the extension's toast at the bottom of a display, in points, and how long it stays: the toast's own two seconds and its exit.
const TOAST_SIZE: (f64, f64) = (480., 96.);
const TOAST_FOR: Duration = Duration::from_millis(2600);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Screen {
    pub origin: PhysicalPosition<i32>,
    pub size: PhysicalSize<u32>,
    pub scale: f64,
}

// An overlay measures in CSS pixels from its own corner, which the scale turns into physical pixels on its display.
impl Screen {
    fn of(monitor: &Monitor) -> Self {
        Self {
            origin: *monitor.position(),
            size: *monitor.size(),
            scale: monitor.scale_factor(),
        }
    }

    fn unit(&self) -> f64 {
        platform::pixels_per_unit(self.scale)
    }

    fn native(&self, Point { x, y }: Point) -> Point {
        Point {
            x: (f64::from(self.origin.x) + x * self.scale) / self.unit(),
            y: (f64::from(self.origin.y) + y * self.scale) / self.unit(),
        }
    }

    fn client(&self, Point { x, y }: Point) -> Point {
        Point {
            x: (x * self.unit() - f64::from(self.origin.x)) / self.scale,
            y: (y * self.unit() - f64::from(self.origin.y)) / self.scale,
        }
    }

    // A native point on this display, in its CSS pixels.
    fn holds(&self, point: Point) -> Option<Point> {
        let client = self.client(point);
        let tauri::LogicalSize { width, height } = self.size.to_logical::<f64>(self.scale);
        Frame {
            x: 0.,
            y: 0.,
            width,
            height,
        }
        .contains(client)
        .then_some(client)
    }

    fn native_frame(&self) -> Frame {
        let tauri::LogicalSize { width, height } = self.size.to_logical::<f64>(self.scale);
        self.reframe(
            Frame {
                x: 0.,
                y: 0.,
                width,
                height,
            },
            |point| self.native(point),
        )
    }

    fn reframe(&self, frame: Frame, convert: impl Fn(Point) -> Point) -> Frame {
        let Point { x, y } = convert(Point {
            x: frame.x,
            y: frame.y,
        });
        let Point {
            x: right,
            y: bottom,
        } = convert(Point {
            x: frame.x + frame.width,
            y: frame.y + frame.height,
        });
        Frame {
            x,
            y,
            width: right - x,
            height: bottom - y,
        }
    }
}

// The options page's resolution: the display's pixels, or one image pixel per point, as the extension's one per CSS pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    Device,
    Css,
}

#[derive(Clone, Copy, Debug)]
struct Picked {
    frame: Frame,
    scale: f64,
    window_mode: bool,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Walk {
    Up,
    Down,
    Previous,
    Next,
}

#[derive(Default)]
pub struct Stage {
    screens: Mutex<HashMap<String, Screen>>,
    aimed: Mutex<Option<Option<Aimed>>>,
    ending: Mutex<Option<oneshot::Sender<Option<Picked>>>>,
    running: tokio::sync::Mutex<()>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Stage {
    fn screen(&self, label: &str) -> Result<Screen, String> {
        locked(&self.screens)
            .get(label)
            .copied()
            .ok_or_else(|| format!("{label} is not an overlay"))
    }

    fn open(
        &self,
        app: &AppHandle,
        screens: HashMap<String, Screen>,
        home: Option<Screen>,
        mode: &str,
        freeze_nonce: Option<&str>,
        warm_up: bool,
    ) -> tauri::Result<()> {
        *locked(&self.screens) = screens.clone();
        *locked(&self.aimed) = None;
        platform::grab(app, warm_up)?;
        let overlays = screens
            .iter()
            .map(|(label, screen)| {
                let url = match freeze_nonce {
                    Some(nonce) => format!("overlay.html?mode={mode}&freeze={nonce}"),
                    None => format!("overlay.html?mode={mode}"),
                };
                let window = WebviewWindowBuilder::new(app, label, WebviewUrl::App(url.into()))
                    .title("Pointshot")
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
                platform::overlay(&window)?;
                platform::place(&window, screen)?;
                window.show()?;
                Ok((*screen, window))
            })
            .collect::<tauri::Result<Vec<_>>>()?;
        *locked(&self.aimed) = None;
        overlays
            .iter()
            .find(|(screen, _)| Some(*screen) == home)
            .map_or(Ok(()), |(_, window)| platform::focus(window))
    }

    // The overlay on the display at a point in native units, and the point in its CSS pixels.
    #[cfg(target_os = "macos")]
    pub fn under(&self, point: Point) -> Option<(String, Point)> {
        locked(&self.screens)
            .iter()
            .find_map(|(label, screen)| screen.holds(point).map(|client| (label.clone(), client)))
    }

    fn close(&self, app: &AppHandle) {
        platform::ungrab(app).ok();
        app.state::<FreezeBuffer>().clear();
        *locked(&self.aimed) = None;
        locked(&self.screens).drain().for_each(|(label, _)| {
            app.get_webview_window(&label)
                .map(|window| window.destroy());
        });
    }

    fn end(&self, picked: Option<Picked>) {
        if let Some(ending) = locked(&self.ending).take() {
            ending.send(picked).ok();
        }
    }

    // An overlay closed from outside, with Command+W or Alt+F4, cancels the session, which would otherwise wait for it forever.
    pub fn closed(&self, label: &str) {
        if locked(&self.screens).contains_key(label) {
            self.end(None);
        }
    }

    pub fn show(&self, app: &AppHandle, aimed: Option<Aimed>) -> tauri::Result<()> {
        {
            let mut shown = locked(&self.aimed);
            if shown.as_ref() == Some(&aimed) {
                return Ok(());
            }
            *shown = Some(aimed.clone());
        }
        locked(&self.screens)
            .iter()
            .try_for_each(|(label, screen)| {
                let local = |Target { frame, label }: Target| Target {
                    frame: screen.reframe(frame, |point| screen.client(point)),
                    label,
                };
                let local = aimed.clone().map(|Aimed { node, window }| Aimed {
                    node: local(node),
                    window: window.map(local),
                });
                app.emit_to(label, "aim", local)
            })
    }

    async fn session(
        &self,
        app: &AppHandle,
        picker: &Picker,
        mode: &str,
        hid_window: bool,
    ) -> anyhow::Result<Option<String>> {
        picker.connect().await?;
        let warm_up = picker.prepare().await;
        let screens: HashMap<String, Screen> = app
            .available_monitors()?
            .iter()
            .enumerate()
            .map(|(index, monitor)| (format!("overlay-{index}"), Screen::of(monitor)))
            .collect();
        let freeze_nonce = match app.state::<Config>().freeze_frame() {
            true => {
                if hid_window {
                    let delay = platform::offstage_delay();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
                let slices = picker.capture_displays().await?;
                let coord_is_points = cfg!(target_os = "macos");
                let screen_frames = screens
                    .iter()
                    .map(|(label, screen)| (label.clone(), screen.native_frame()))
                    .collect();
                app.state::<FreezeBuffer>()
                    .set(slices, screen_frames, coord_is_points);
                Some(uuid::Uuid::new_v4().to_string())
            }
            false => None,
        };
        let (ending, ended) = oneshot::channel();
        *locked(&self.ending) = Some(ending);
        self.open(
            app,
            screens,
            home(app),
            mode,
            freeze_nonce.as_deref(),
            warm_up,
        )?;
        let picked = ended.await.ok().flatten();
        let frozen =
            picked.and_then(|Picked { frame, .. }| app.state::<FreezeBuffer>().crop(frame));
        self.close(app);
        let (source, window_id) = picker
            .finish(
                picked.map(|Picked { frame, .. }| frame),
                picked.is_some_and(|Picked { window_mode, .. }| window_mode),
            )
            .await;
        let Some(Picked {
            frame,
            scale,
            window_mode,
        }) = picked
        else {
            return Ok(None);
        };
        let captured = match (window_mode, window_id, frozen) {
            (true, Some(id), fallback) => {
                let delay = platform::offstage_delay();
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                match (
                    picker
                        .capture(CaptureRequest {
                            frame,
                            window_id: Some(id),
                        })
                        .await,
                    fallback,
                ) {
                    (Ok(captured), _) | (Err(_), Some(Ok(captured))) => captured,
                    (Err(error), _) => return Err(error),
                }
            }
            (_, _, Some(captured)) => captured?,
            (_, _, None) => {
                let delay = platform::offstage_delay();
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                picker
                    .capture(CaptureRequest {
                        frame,
                        window_id: None,
                    })
                    .await?
            }
        };
        Ok(Some(keep(app, captured, scale, source)?))
    }
}

// tao's monitor_from_point takes the pointer in the primary display's pixels but compares it with bounds in points on macOS, so it misses there.
pub fn monitor(app: &AppHandle) -> Option<Monitor> {
    let point = platform::cursor(app)?;
    app.available_monitors()
        .ok()?
        .into_iter()
        .find(|monitor| Screen::of(monitor).holds(point).is_some())
}

// The overlay under the pointer takes the keys first.
fn home(app: &AppHandle) -> Option<Screen> {
    monitor(app).as_ref().map(Screen::of)
}

fn encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => {
                encoded.push('%');
                let hex = b"0123456789ABCDEF";
                encoded.push(char::from(hex[usize::from(byte >> 4)]));
                encoded.push(char::from(hex[usize::from(byte & 0x0f)]));
            }
        }
    }
    encoded
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

// The library sizes a capture in points, the desktop's CSS pixels.
fn keep(
    app: &AppHandle,
    captured: CapturedImage,
    fallback_scale: f64,
    source: Source,
) -> anyhow::Result<String> {
    let config = app.state::<Config>();
    let scale = captured.scale.unwrap_or(fallback_scale).max(1.);
    let points = |pixels: u32| (f64::from(pixels) / scale).round().max(1.) as u32;
    let (width, height) = captured.image.dimensions();
    let (width, height) = (points(width), points(height));
    let (image, effective_scale) = match config.density() {
        Density::Device => (captured.image, scale),
        Density::Css => (
            image::imageops::resize(
                &captured.image,
                width,
                height,
                image::imageops::FilterType::Lanczos3,
            ),
            1.0,
        ),
    };
    let png = capture::encode_png(&image, effective_scale, captured.icc_profile.as_deref())?;
    clipboard::write_capture(app, &image, &png).map_err(|error| anyhow::anyhow!(error))?;
    let app_name = match source.app.as_str() {
        "" => i18n::message("screen"),
        name => name.to_string(),
    };
    let saved = app.state::<ShotStore>().save_rgba(
        &image,
        &png,
        NewShotMeta {
            created_at: now_millis(),
            url: format!("app:{}", encode_component(&app_name)),
            title: source.title,
            width,
            height,
        },
        config.shot_limit(),
    )?;
    config.bump_shots_revision(app);
    Ok(saved.shot.id)
}

// A capture made while the library stays closed or hidden would end in silence, so the extension's toast shows on the display under the pointer.
// It takes no focus, so the app just captured keeps it, and a click on it opens the capture in the editor.
fn toast(app: &AppHandle, shot_id: &str) -> tauri::Result<()> {
    let Some(screen) = home(app) else {
        return Ok(());
    };
    for (label, existing) in app.webview_windows() {
        if label.starts_with(TOAST_PREFIX) {
            existing.destroy().ok();
        }
    }
    let (width, height) = TOAST_SIZE;
    let size = PhysicalSize::new(
        (width * screen.scale).round() as u32,
        (height * screen.scale).round() as u32,
    );
    let place = Screen {
        origin: PhysicalPosition::new(
            screen.origin.x + (screen.size.width.saturating_sub(size.width) / 2) as i32,
            screen.origin.y + screen.size.height.saturating_sub(size.height) as i32,
        ),
        size,
        scale: screen.scale,
    };
    // GTK keeps a fixed-size window at least as large as it was built, and places it on showing, so the builder gets both.
    let window = WebviewWindowBuilder::new(
        app,
        format!("{TOAST_PREFIX}{shot_id}"),
        WebviewUrl::App(format!("toast.html?id={shot_id}").into()),
    )
    .title("Pointshot")
    .inner_size(width, height)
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
    .focusable(false)
    .visible(false)
    .build()?;
    platform::place(&window, &place)?;
    window.show()?;
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(TOAST_FOR).await;
        window.destroy().ok();
    });
    Ok(())
}

// The overlay starts pinned to the mode, as the extension's commands start its picker.
pub async fn start(app: AppHandle, mode: String) {
    let stage = app.state::<Stage>();
    let picker = app.state::<Picker>();
    let Ok(_running) = stage.running.try_lock() else {
        return;
    };
    // Without them the overlay finds nothing and captures come out blank, so the library asks for them instead.
    if !platform::permissions().granted() {
        window::open_main(&app, None, None).ok();
        app.emit_to(MAIN, "permissions", ()).ok();
        return;
    }
    let main = app.get_webview_window(MAIN);
    let shown = main
        .as_ref()
        .is_some_and(|main| main.is_visible().unwrap_or(false));
    main.iter().for_each(|main| {
        main.hide().ok();
    });
    let popup = app
        .get_webview_window(POPUP)
        .filter(|popup| popup.is_visible().unwrap_or(false));
    popup.iter().for_each(|popup| {
        popup.hide().ok();
    });
    let captured = stage
        .session(&app, &picker, &mode, shown || popup.is_some())
        .await;
    popup.iter().for_each(|popup| {
        popup.show().ok();
    });
    if captured.is_err() {
        stage.close(&app);
        picker.finish(None, false).await;
    }
    match (shown, captured) {
        (false, Ok(Some(id))) => {
            toast(&app, &id).ok();
        }
        (true, Ok(Some(id))) => {
            main.iter().for_each(|main| {
                main.show().ok();
                main.set_focus().ok();
            });
            app.emit_to(MAIN, "captured", id).ok();
        }
        (true, Ok(None)) => {
            main.iter().for_each(|main| {
                main.show().ok();
                main.set_focus().ok();
            });
        }
        (_, Err(error)) => {
            window::open_main(
                &app,
                Some("library"),
                Some(Pending {
                    failed: Some(format!("{error:#}")),
                    ..Default::default()
                }),
            )
            .ok();
        }
        (false, Ok(None)) => {}
    }
}

#[tauri::command]
pub fn capture(app: AppHandle, mode: String) {
    tauri::async_runtime::spawn(start(app, mode));
}

#[tauri::command]
pub async fn aim(
    window: WebviewWindow,
    app: AppHandle,
    picker: State<'_, Picker>,
    stage: State<'_, Stage>,
    x: f64,
    y: f64,
) -> Result<(), String> {
    let screen = stage.screen(window.label())?;
    let aimed = picker
        .step(Step::Point(screen.native(Point { x, y })))
        .await
        .aimed;
    stage.show(&app, aimed).map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn walk(
    app: AppHandle,
    picker: State<'_, Picker>,
    stage: State<'_, Stage>,
    direction: Walk,
) -> Result<(), String> {
    let step = match direction {
        Walk::Up => Step::Up,
        Walk::Down => Step::Down,
        Walk::Previous => Step::Previous,
        Walk::Next => Step::Next,
    };
    let aimed = picker.step(step).await.aimed;
    stage.show(&app, aimed).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn pick(
    window: WebviewWindow,
    stage: State<'_, Stage>,
    frame: Frame,
    mode: Option<String>,
) -> Result<(), String> {
    let screen = stage.screen(window.label())?;
    stage.end(Some(Picked {
        frame: screen.reframe(frame, |point| screen.native(point)),
        scale: screen.scale,
        window_mode: mode.as_deref() == Some("page"),
    }));
    Ok(())
}

#[tauri::command]
pub fn focus(window: WebviewWindow, stage: State<'_, Stage>) -> Result<(), String> {
    stage.screen(window.label())?;
    platform::focus(&window).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn cancel(stage: State<'_, Stage>) {
    stage.end(None);
}

#[cfg(test)]
mod tests {
    use super::encode_component;

    #[test]
    fn percent_encodes_app_names_like_encode_uri_component() {
        assert_eq!(encode_component("Finder"), "Finder");
        assert_eq!(encode_component("Google Chrome"), "Google%20Chrome");
        assert_eq!(encode_component("App/1:2?3"), "App%2F1%3A2%3F3");
    }
}
