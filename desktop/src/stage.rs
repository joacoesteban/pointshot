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
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{
    AppHandle, Emitter, Manager, Monitor, PhysicalPosition, PhysicalSize, State, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder,
};
use tokio::sync::oneshot;

pub const MAIN: &str = "main";
const OVERLAY_PREFIX: &str = "overlay-";
// How long the overlays get to paint the new session before they show; a warm one takes a few milliseconds, a booting one is not waited for.
const READY_WAIT: Duration = Duration::from_millis(60);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Screen {
    pub origin: PhysicalPosition<i32>,
    pub size: PhysicalSize<u32>,
    pub scale: f64,
}

// An overlay measures in CSS pixels from its own corner, which the scale turns into physical pixels on its display.
impl Screen {
    pub(crate) fn of(monitor: &Monitor) -> Self {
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

    pub(crate) fn native_frame(&self) -> Frame {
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

// What an overlay needs to start a session: the mode it is pinned to, the frozen backdrop if any, and the modifiers already held.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPayload {
    pub id: u64,
    pub mode: String,
    pub freeze_nonce: Option<String>,
    pub held: platform::Modifiers,
}

// The pixels around the pointer for Area mode's loupe.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoupePatch {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

// Overlays stay built and hidden between sessions, one per display, so a capture opens without waiting for a webview to load.
#[derive(Default)]
pub struct Stage {
    pool: Mutex<HashMap<String, Screen>>,
    screens: Mutex<HashMap<String, Screen>>,
    session_state: Mutex<Option<SessionPayload>>,
    aimed: Mutex<Option<Option<Aimed>>>,
    ending: Mutex<Option<oneshot::Sender<Option<Picked>>>>,
    running: tokio::sync::Mutex<()>,
    // Held while the overlays are synced, so a warm-up and a session take turns instead of one dropping the other.
    syncing: tokio::sync::Mutex<()>,
    in_session: AtomicBool,
    area_overlays: Mutex<HashSet<String>>,
    sessions: AtomicU64,
    // The session the overlays are painting, the overlays yet to say they have, and who waits for them.
    ready: Mutex<Option<Ready>>,
}

struct Ready {
    session: u64,
    remaining: HashSet<String>,
    notify: oneshot::Sender<()>,
}

// Marks a session as running for as long as it lives.
struct InSession<'a>(&'a AtomicBool);

impl<'a> InSession<'a> {
    fn mark(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for InSession<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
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

    async fn sync_overlays(&self, app: &AppHandle) -> tauri::Result<HashMap<String, Screen>> {
        let _syncing = self.syncing.lock().await;
        self.sync_overlays_locked(app)
    }

    // One hidden overlay per display, placed on it: new displays get one, gone ones lose theirs, and moved ones are placed again.
    fn sync_overlays_locked(&self, app: &AppHandle) -> tauri::Result<HashMap<String, Screen>> {
        let target: HashMap<String, Screen> = app
            .available_monitors()?
            .iter()
            .enumerate()
            .map(|(index, monitor)| (format!("{OVERLAY_PREFIX}{index}"), Screen::of(monitor)))
            .collect();
        let pooled = locked(&self.pool).clone();
        pooled
            .keys()
            .filter(|label| !target.contains_key(*label))
            .for_each(|label| {
                app.get_webview_window(label).map(|window| window.destroy());
            });
        for (label, screen) in &target {
            match app.get_webview_window(label) {
                Some(window) => {
                    if pooled.get(label) != Some(screen) {
                        platform::place(&window, screen)?;
                    }
                }
                None => {
                    let size = screen.size.to_logical::<f64>(screen.scale);
                    let window = WebviewWindowBuilder::new(
                        app,
                        label,
                        WebviewUrl::App("overlay.html".into()),
                    )
                    .title("Pointshot")
                    .inner_size(size.width, size.height)
                    .position(
                        f64::from(screen.origin.x) / screen.scale,
                        f64::from(screen.origin.y) / screen.scale,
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
                    platform::overlay(&window)?;
                    platform::place(&window, screen)?;
                }
            }
        }
        *locked(&self.pool) = target.clone();
        Ok(target)
    }

    // Readies the overlays while no session is running, so one that is never disturbs its own.
    // A session that starts meanwhile waits for the sync rather than being dropped.
    pub async fn warm(&self, app: &AppHandle) {
        if self.in_session.load(Ordering::Acquire) {
            return;
        }
        let _syncing = self.syncing.lock().await;
        if !self.in_session.load(Ordering::Acquire) {
            self.sync_overlays_locked(app).ok();
        }
    }

    pub fn set_area_mode(&self, label: &str, active: bool) {
        let mut overlays = locked(&self.area_overlays);
        match active {
            true => {
                overlays.insert(label.to_owned());
            }
            false => {
                overlays.remove(label);
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub fn is_area_mode(&self, label: &str) -> bool {
        locked(&self.area_overlays).contains(label)
    }

    // Ends the session without a pick; does nothing when none is running.
    pub fn cancel(&self) {
        self.end(None);
    }

    // An overlay has painted the session, and the last one lets them all show.
    fn ready(&self, label: &str, id: u64) {
        let mut ready = locked(&self.ready);
        let done = match ready.as_mut() {
            Some(Ready {
                session, remaining, ..
            }) if *session == id => {
                remaining.remove(label);
                remaining.is_empty()
            }
            _ => false,
        };
        if done && let Some(Ready { notify, .. }) = ready.take() {
            notify.send(()).ok();
        }
    }

    pub fn destroy_all(&self, app: &AppHandle) {
        locked(&self.screens).clear();
        locked(&self.pool).drain().for_each(|(label, _)| {
            app.get_webview_window(&label)
                .map(|window| window.destroy());
        });
    }

    // The overlays paint the session while still hidden, so none shows the last session's frame.
    #[allow(clippy::too_many_arguments)]
    async fn open(
        &self,
        app: &AppHandle,
        screens: HashMap<String, Screen>,
        home: Option<Screen>,
        mode: &str,
        freeze_nonce: Option<&str>,
        warm_up: bool,
        mask: platform::Modifiers,
    ) -> tauri::Result<()> {
        // The shortcut that started the session is still held, and its own modifiers would pick a mode it did not ask for.
        let live = platform::modifiers();
        let held = platform::Modifiers {
            shift: live.shift && !mask.shift,
            command: live.command && !mask.command,
        };
        let payload = SessionPayload {
            id: self.sessions.fetch_add(1, Ordering::AcqRel) + 1,
            mode: mode.to_owned(),
            freeze_nonce: freeze_nonce.map(ToOwned::to_owned),
            held,
        };
        {
            let mut overlays = locked(&self.area_overlays);
            overlays.clear();
            if !held.command && (held.shift || mode == "area") {
                overlays.extend(screens.keys().cloned());
            }
        }
        *locked(&self.session_state) = Some(payload.clone());
        *locked(&self.screens) = screens.clone();
        *locked(&self.aimed) = None;
        platform::grab(app, warm_up)?;
        let (notify, painted) = oneshot::channel();
        *locked(&self.ready) = Some(Ready {
            session: payload.id,
            remaining: screens.keys().cloned().collect(),
            notify,
        });
        for label in screens.keys() {
            app.emit_to(label.as_str(), "session", &payload)?;
        }
        if !screens.is_empty() {
            tokio::time::timeout(READY_WAIT, painted).await.ok();
        }
        *locked(&self.ready) = None;
        let mut focused = None;
        for (label, screen) in &screens {
            let Some(window) = app.get_webview_window(label) else {
                continue;
            };
            window.show()?;
            if Some(*screen) == home {
                focused = Some(window);
            }
        }
        focused.map_or(Ok(()), |window| platform::focus(&window))
    }

    // The overlay on the display at a point in native units, and the point in its CSS pixels.
    #[cfg(target_os = "macos")]
    pub fn under(&self, point: Point) -> Option<(String, Point)> {
        locked(&self.screens)
            .iter()
            .find_map(|(label, screen)| screen.holds(point).map(|client| (label.clone(), client)))
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub fn overlays(&self) -> Vec<String> {
        locked(&self.screens).keys().cloned().collect()
    }

    async fn close(&self, app: &AppHandle) {
        platform::ungrab(app).ok();
        locked(&self.area_overlays).clear();
        *locked(&self.ready) = None;
        app.state::<FreezeBuffer>().clear();
        *locked(&self.aimed) = None;
        *locked(&self.session_state) = None;
        let screens: Vec<String> = locked(&self.screens)
            .drain()
            .map(|(label, _)| label)
            .collect();
        if screens.is_empty() {
            return;
        }
        // Let each visible overlay paint the cleared layer before hiding, so the next session never flashes the old frame.
        let reset_id = self.sessions.fetch_add(1, Ordering::AcqRel) + 1;
        let (notify, painted) = oneshot::channel();
        *locked(&self.ready) = Some(Ready {
            session: reset_id,
            remaining: screens.iter().cloned().collect(),
            notify,
        });
        for label in &screens {
            app.emit_to(label.as_str(), "reset", reset_id).ok();
        }
        tokio::time::timeout(READY_WAIT, painted).await.ok();
        *locked(&self.ready) = None;
        for label in screens {
            if let Some(window) = app.get_webview_window(&label) {
                window.hide().ok();
            }
        }
    }

    fn end(&self, picked: Option<Picked>) {
        if let Some(ending) = locked(&self.ending).take() {
            ending.send(picked).ok();
        }
    }

    // An overlay closed from outside, with Command+W or Alt+F4, cancels the session, which would otherwise wait for it forever.
    pub fn closed(&self, label: &str) {
        locked(&self.pool).remove(label);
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
        mask: platform::Modifiers,
    ) -> anyhow::Result<Option<String>> {
        picker.connect().await?;
        let warm_up = picker.prepare().await;
        // Synced before the freeze, so the frozen displays are the overlays'.
        let screens = self.sync_overlays(app).await?;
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
            mask,
        )
        .await?;
        let picked = ended.await.ok().flatten();
        let frozen =
            picked.and_then(|Picked { frame, .. }| app.state::<FreezeBuffer>().crop(frame));
        self.close(app).await;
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
pub(crate) fn home(app: &AppHandle) -> Option<Screen> {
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

// The overlay starts pinned to the mode, as the extension's commands start its picker.
pub async fn start(app: AppHandle, mode: String) {
    start_with_mask(app, mode, platform::Modifiers::default()).await;
}

// A shortcut's own modifiers, still held as it fires, are masked out of the ones the overlay opens with.
pub async fn start_with_mask(app: AppHandle, mode: String, mask: platform::Modifiers) {
    let stage = app.state::<Stage>();
    let picker = app.state::<Picker>();
    let Ok(_running) = stage.running.try_lock() else {
        return;
    };
    let _in_session = InSession::mark(&stage.in_session);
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
    let hid_toast = crate::toast::hide(&app);
    let popup = app
        .get_webview_window(POPUP)
        .filter(|popup| popup.is_visible().unwrap_or(false));
    popup.iter().for_each(|popup| {
        popup.hide().ok();
    });
    let captured = stage
        .session(
            &app,
            &picker,
            &mode,
            shown || popup.is_some() || hid_toast,
            mask,
        )
        .await;
    popup.iter().for_each(|popup| {
        popup.show().ok();
    });
    if captured.is_err() {
        stage.close(&app).await;
        picker.finish(None, false).await;
    }
    match (shown, captured) {
        (false, Ok(Some(id))) => {
            crate::toast::show(&app, &id).await.ok();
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
    stage.cancel();
}

// An overlay has painted the session it was sent and can show.
#[tauri::command]
pub fn overlay_ready(window: WebviewWindow, stage: State<'_, Stage>, id: u64) {
    stage.ready(window.label(), id);
}

// The overlay switched into or out of Area mode, which takes the pointer instead of the aim on its display.
#[tauri::command]
pub fn set_area_mode(window: WebviewWindow, stage: State<'_, Stage>, active: bool) {
    stage.set_area_mode(window.label(), active);
}

// An overlay that loads after the session event went out asks for it instead.
#[tauri::command]
pub fn overlay_state(stage: State<'_, Stage>) -> Option<SessionPayload> {
    locked(&stage.session_state).clone()
}

// Only ScreenCaptureKit leaves the overlays out of a live capture, so elsewhere the loupe shows nothing.
#[cfg(not(target_os = "macos"))]
#[tauri::command]
pub async fn sample_loupe(
    _window: WebviewWindow,
    _stage: State<'_, Stage>,
    _x: f64,
    _y: f64,
    _size: u32,
) -> Result<Option<LoupePatch>, String> {
    Ok(None)
}

// A square of CSS points centred on the pointer, from the frozen backdrop when there is one.
#[cfg(target_os = "macos")]
#[tauri::command]
pub async fn sample_loupe(
    window: WebviewWindow,
    stage: State<'_, Stage>,
    x: f64,
    y: f64,
    size: u32,
) -> Result<Option<LoupePatch>, String> {
    let screen = stage.screen(window.label())?;
    let side = f64::from(size.clamp(5, 31));
    let frame = screen.reframe(
        Frame {
            x: x - side / 2.,
            y: y - side / 2.,
            width: side,
            height: side,
        },
        |point| screen.native(point),
    );
    let frozen = window.state::<FreezeBuffer>().crop(frame);
    // A live sample runs off the picker's thread, which the aim keeps busy.
    let captured = match frozen {
        Some(captured) => captured,
        None => tauri::async_runtime::spawn_blocking(move || platform::capture_loupe(frame))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|captured| captured),
    }
    .map_err(|error| format!("{error:#}"))?;
    let (width, height) = captured.image.dimensions();
    Ok(Some(LoupePatch {
        width,
        height,
        rgba: captured.image.into_raw(),
    }))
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
