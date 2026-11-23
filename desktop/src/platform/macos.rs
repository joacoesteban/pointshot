use crate::permissions::{Permission, Permissions};
use crate::picker::{Picker, Source};
use crate::platform::Key;
use crate::stage::{Screen, Stage};
use crate::tree::{Frame, Point, Step, Tree};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::mach_port::{CFMachPort, CFMachPortRef};
use core_foundation::number::CFNumber;
use core_foundation::runloop::{CFRunLoop, kCFRunLoopCommonModes};
use core_foundation::string::{CFString, CFStringRef};
use core_foundation::{declare_TCFType, impl_TCFType};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CGKeyCode, CallbackResult, EventField, KeyCode,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use core_graphics::window::{
    kCGNullWindowID, kCGWindowBounds, kCGWindowListExcludeDesktopElements,
    kCGWindowListOptionOnScreenOnly, kCGWindowOwnerPID,
};
use image::RgbaImage;
use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::{NSApplication, NSRunningApplication, NSWindow, NSWindowCollectionBehavior};
use serde::Serialize;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;
use tauri::{AppHandle, Emitter, LogicalPosition, Manager, WebviewWindow};
use tokio::sync::watch;

#[repr(C)]
pub struct OpaqueElement(c_void);
type ElementRef = *const OpaqueElement;

declare_TCFType!(Element, ElementRef);
impl_TCFType!(Element, ElementRef, AXUIElementGetTypeID);

// AXValueType constants from HIServices' AXValue.h.
const CG_POINT: u32 = 1;
const CG_SIZE: u32 = 2;
const SUCCESS: i32 = 0;
// The menu bar sits at kCGMainMenuWindowLevel (24), above Tauri's always-on-top level, so the overlay takes the pop-up menu level.
const OVER_MENU_BAR: isize = 101;
const TAPPED: [CGEventType; 10] = [
    CGEventType::KeyDown,
    CGEventType::KeyUp,
    CGEventType::FlagsChanged,
    CGEventType::MouseMoved,
    CGEventType::LeftMouseDown,
    CGEventType::LeftMouseDragged,
    CGEventType::LeftMouseUp,
    CGEventType::RightMouseDown,
    CGEventType::RightMouseUp,
    CGEventType::RightMouseDragged,
];

// The run loop of the session's event tap, which stopping ends the tap.
static TAP: Mutex<Option<CFRunLoop>> = Mutex::new(None);

#[derive(Clone, Serialize)]
struct Pointer {
    #[serde(rename = "type")]
    kind: &'static str,
    x: f64,
    y: f64,
    button: u8,
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementGetTypeID() -> core_foundation::base::CFTypeID;
    fn AXUIElementCreateApplication(pid: i32) -> ElementRef;
    fn AXUIElementCreateSystemWide() -> ElementRef;
    fn AXUIElementGetPid(element: ElementRef, pid: *mut i32) -> i32;
    fn AXUIElementCopyElementAtPosition(
        application: ElementRef,
        x: f32,
        y: f32,
        element: *mut ElementRef,
    ) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: ElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: ElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> i32;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> bool;
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(options: u32, relative_to: u32) -> CFArrayRef;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
}

pub struct Accessibility {
    pid: i32,
    exposed: RefCell<HashSet<i32>>,
}

// Lists Pointshot in the Accessibility pane, and prompts the first time.
fn trusted() -> bool {
    let prompt = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
    let options = CFDictionary::from_CFType_pairs(&[(prompt, CFBoolean::true_value())]);
    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) }
}

pub fn permissions() -> Permissions {
    Permissions {
        accessibility: unsafe { AXIsProcessTrusted() },
        screen: unsafe { CGPreflightScreenCaptureAccess() },
    }
}

// A request prompts only the first time, so the pane opens too.
pub fn grant(permission: Permission) {
    let pane = match permission {
        Permission::Accessibility => {
            trusted();
            "Privacy_Accessibility"
        }
        Permission::Screen => {
            unsafe { CGRequestScreenCaptureAccess() };
            "Privacy_ScreenCapture"
        }
    };
    std::process::Command::new("open")
        .arg(format!(
            "x-apple.systempreferences:com.apple.preference.security?{pane}"
        ))
        .spawn()
        .ok();
}

impl Accessibility {
    pub fn connect() -> anyhow::Result<Self> {
        match trusted() {
            true => Ok(Self {
                pid: std::process::id() as i32,
                exposed: RefCell::default(),
            }),
            false => anyhow::bail!(
                "Pointshot needs the Accessibility permission. Allow it in System Settings, Privacy & Security, Accessibility, then try again."
            ),
        }
    }

    fn owner_at(&self, point: Point) -> Option<i32> {
        let windows: CFArray<CFDictionary<CFString, CFType>> = unsafe {
            CFArray::wrap_under_create_rule(CGWindowListCopyWindowInfo(
                kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
                kCGNullWindowID,
            ))
        };
        let owner_key = unsafe { CFString::wrap_under_get_rule(kCGWindowOwnerPID) };
        let bounds_key = unsafe { CFString::wrap_under_get_rule(kCGWindowBounds) };
        windows.iter().find_map(|window| {
            let pid = window.find(&owner_key)?.downcast::<CFNumber>()?.to_i32()?;
            let bounds = CGRect::from_dict_representation(
                &window.find(&bounds_key)?.downcast::<CFDictionary>()?,
            )?;
            match (pid == self.pid, frame_of(bounds).contains(point)) {
                (false, true) => Some(pid),
                _ => None,
            }
        })
    }

    // Electron builds its accessibility tree only for a client that sets this on the application, about a second after it does.
    fn expose(&self, application: &Element, pid: i32) {
        if self.exposed.borrow_mut().insert(pid) {
            manual(application, CFBoolean::true_value());
        }
    }

    // Electron's getter does not report the flag, so an app that had it on before the pick loses it too.
    pub fn release(&self) {
        self.exposed.take().into_iter().for_each(|pid| {
            manual(&application(pid), CFBoolean::false_value());
        });
    }

    fn attribute(&self, node: &Element, name: &'static str) -> Option<CFType> {
        let mut value: CFTypeRef = std::ptr::null();
        let name = CFString::from_static_string(name);
        match unsafe {
            AXUIElementCopyAttributeValue(
                node.as_concrete_TypeRef(),
                name.as_concrete_TypeRef(),
                &mut value,
            )
        } {
            SUCCESS if !value.is_null() => Some(unsafe { CFType::wrap_under_create_rule(value) }),
            _ => None,
        }
    }

    fn value<T>(&self, node: &Element, name: &'static str, kind: u32) -> Option<T> {
        let attribute = self.attribute(node, name)?;
        let mut out = MaybeUninit::<T>::uninit();
        match unsafe { AXValueGetValue(attribute.as_CFTypeRef(), kind, out.as_mut_ptr().cast()) } {
            true => Some(unsafe { out.assume_init() }),
            false => None,
        }
    }

    fn text(&self, node: &Element, name: &'static str) -> String {
        self.attribute(node, name)
            .and_then(|value| value.downcast::<CFString>())
            .map(|value| value.to_string())
            .unwrap_or_default()
    }

    fn application(&self, node: &Element) -> Option<Retained<NSRunningApplication>> {
        pid_of(node).and_then(NSRunningApplication::runningApplicationWithProcessIdentifier)
    }

    pub fn source(&self, node: &Element) -> Source {
        Source {
            app: self
                .application(node)
                .and_then(|application| application.localizedName())
                .map(|name| name.to_string())
                .unwrap_or_default(),
            title: self
                .attribute(node, "AXWindow")
                .and_then(|window| window.downcast::<Element>())
                .map(|window| self.text(&window, "AXTitle"))
                .unwrap_or_default(),
        }
    }

    pub fn capture(&self, frame: Frame) -> anyhow::Result<RgbaImage> {
        crate::platform::xcap_capture(frame)
    }
}

fn application(pid: i32) -> Element {
    unsafe { Element::wrap_under_create_rule(AXUIElementCreateApplication(pid)) }
}

fn pid_of(node: &Element) -> Option<i32> {
    let mut pid = 0;
    match unsafe { AXUIElementGetPid(node.as_concrete_TypeRef(), &mut pid) } {
        SUCCESS => Some(pid),
        _ => None,
    }
}

fn hit(scope: &Element, Point { x, y }: Point) -> Option<Element> {
    let mut element: ElementRef = std::ptr::null();
    match unsafe {
        AXUIElementCopyElementAtPosition(
            scope.as_concrete_TypeRef(),
            x as f32,
            y as f32,
            &mut element,
        )
    } {
        SUCCESS if !element.is_null() => Some(unsafe { Element::wrap_under_create_rule(element) }),
        _ => None,
    }
}

fn manual(application: &Element, value: CFBoolean) {
    let name = CFString::from_static_string("AXManualAccessibility");
    unsafe {
        AXUIElementSetAttributeValue(
            application.as_concrete_TypeRef(),
            name.as_concrete_TypeRef(),
            value.as_CFTypeRef(),
        )
    };
}

pub fn pixels_per_unit(scale: f64) -> f64 {
    scale
}

fn native(
    window: &WebviewWindow,
    task: impl FnOnce(&NSWindow) + Send + 'static,
) -> tauri::Result<()> {
    let target = window.clone();
    window.run_on_main_thread(move || {
        if let Ok(native) = target.ns_window() {
            task(unsafe { &*native.cast::<NSWindow>() });
        }
    })
}

pub fn place(window: &WebviewWindow, screen: &Screen) -> tauri::Result<()> {
    window.set_position(LogicalPosition::new(
        f64::from(screen.origin.x) / screen.scale,
        f64::from(screen.origin.y) / screen.scale,
    ))?;
    window.set_size(screen.size.to_logical::<f64>(screen.scale))?;
    native(window, |window| window.setLevel(OVER_MENU_BAR))
}

// The private flag NSPanel sets for its non-activating style, so the overlay never activates Pointshot.
// Turning the window into a panel instead breaks the key-value observers WebKit has already put on it.
// The event tap hands the overlay all its input, which the webview would otherwise also get while Pointshot is active.
pub fn overlay(window: &WebviewWindow) -> tauri::Result<()> {
    native(window, |window| {
        if window.respondsToSelector(sel!(_setPreventsActivation:)) {
            let () = unsafe { msg_send![window, _setPreventsActivation: true] };
        }
        window.setIgnoresMouseEvents(true);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
    })
}

// The library's or the popup's Capture button leaves Pointshot active, which would show the app the user was in inactive in the capture.
// WebKit tracks the mouse only in the key window of the active app, so the overlay takes its input from a session event tap instead, which the Accessibility permission allows.
// Hover moves aim straight in Rust through a coalesced watch channel so they never flood the webview with evaluateJavaScript.
pub fn grab(app: &AppHandle) -> tauri::Result<()> {
    app.run_on_main_thread(|| {
        MainThreadMarker::new()
            .map(NSApplication::sharedApplication)
            .filter(|application| application.isActive())
            .iter()
            .for_each(|application| application.deactivate());
    })?;
    let (aim_tx, mut aim_rx) = watch::channel::<Option<Point>>(None);
    let (drag_tx, mut drag_rx) = watch::channel::<Option<(String, Point)>>(None);
    let aim_app = app.clone();
    tauri::async_runtime::spawn(async move {
        while aim_rx.changed().await.is_ok() {
            let Some(point) = *aim_rx.borrow_and_update() else {
                continue;
            };
            let aimed = aim_app.state::<Picker>().step(Step::Point(point)).await;
            aim_app.state::<Stage>().show(&aim_app, aimed).ok();
        }
    });
    let drag_app = app.clone();
    tauri::async_runtime::spawn(async move {
        while drag_rx.changed().await.is_ok() {
            let Some((label, Point { x, y })) = drag_rx.borrow_and_update().clone() else {
                continue;
            };
            drag_app
                .emit_to(
                    label,
                    "pointer",
                    Pointer {
                        kind: "move",
                        x,
                        y,
                        button: 0,
                    },
                )
                .ok();
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
    });
    let app = app.clone();
    let (started, start) = mpsc::channel();
    std::thread::spawn(move || {
        let port = OnceCell::new();
        let dragging = Cell::new(false);
        // SAFETY: `tap` lives on this thread for the duration of `CFRunLoop::run_current()` and is dropped before returning.
        let tap = unsafe {
            CGEventTap::new_unchecked(
                CGEventTapLocation::Session,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                TAPPED.to_vec(),
                |_, kind, event| tapped(&app, &port, &aim_tx, &drag_tx, &dragging, kind, event),
            )
        };
        let run_loop = CFRunLoop::get_current();
        let source = tap.as_ref().ok().and_then(|tap| {
            port.set(tap.mach_port().clone()).ok();
            tap.mach_port().create_runloop_source(0).ok()
        });
        if let Some(source) = &source {
            run_loop.add_source(source, unsafe { kCFRunLoopCommonModes });
            tap.iter().for_each(CGEventTap::enable);
        }
        started.send(source.as_ref().map(|_| run_loop)).ok();
        if source.is_some() {
            CFRunLoop::run_current();
        }
        drop(tap);
    });
    let run_loop =
        start.recv().ok().flatten().ok_or_else(|| {
            anyhow::anyhow!("Pointshot could not watch the keyboard and the pointer")
        })?;
    *TAP.lock().unwrap_or_else(PoisonError::into_inner) = Some(run_loop);
    Ok(())
}

// A run loop stopped before it runs returns as soon as it does.
pub fn ungrab(_: &AppHandle) -> tauri::Result<()> {
    if let Some(run_loop) = TAP.lock().unwrap_or_else(PoisonError::into_inner).take() {
        run_loop.stop();
    }
    Ok(())
}

fn enable(port: &CFMachPort, enabled: bool) {
    unsafe { CGEventTapEnable(port.as_concrete_TypeRef(), enabled) };
}

fn tapped(
    app: &AppHandle,
    port: &OnceCell<CFMachPort>,
    aim: &watch::Sender<Option<Point>>,
    drag: &watch::Sender<Option<(String, Point)>>,
    dragging: &Cell<bool>,
    kind: CGEventType,
    event: &CGEvent,
) -> CallbackResult {
    match kind {
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
            port.get().iter().for_each(|port| enable(port, true));
            CallbackResult::Keep
        }
        CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged => {
            key(app, kind, event)
        }
        _ => pointer(app, aim, drag, dragging, kind, event),
    }
}

// A key event's location is not documented, so a new event reads where the pointer is.
// tao reports the pointer in the primary display's pixels, which on macOS no display's bounds are measured in.
pub fn cursor(_: &AppHandle) -> Option<Point> {
    let CGPoint { x, y } = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
        .and_then(CGEvent::new)
        .ok()?
        .location();
    Some(Point { x, y })
}

// The overlay acts on the arrows, Enter and Escape, so the app underneath never sees them. Shift and Command pass through, and reach the overlay only for its mode.
fn key(app: &AppHandle, kind: CGEventType, event: &CGEvent) -> CallbackResult {
    let Ok(code) =
        CGKeyCode::try_from(event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE))
    else {
        return CallbackResult::Keep;
    };
    let Some((key, code)) = named(code) else {
        return CallbackResult::Keep;
    };
    let Some((label, _)) = cursor(app).and_then(|point| app.state::<Stage>().under(point)) else {
        return CallbackResult::Keep;
    };
    let flags = event.get_flags();
    let down = match (kind, key) {
        (CGEventType::KeyDown, _) => true,
        (CGEventType::FlagsChanged, "Shift") => flags.contains(CGEventFlags::CGEventFlagShift),
        (CGEventType::FlagsChanged, _) => flags.contains(CGEventFlags::CGEventFlagCommand),
        _ => false,
    };
    app.emit_to(
        label,
        "key",
        Key {
            kind: match down {
                true => "keydown",
                false => "keyup",
            },
            key,
            code,
            shift_key: flags.contains(CGEventFlags::CGEventFlagShift),
            ctrl_key: flags.contains(CGEventFlags::CGEventFlagControl),
            alt_key: flags.contains(CGEventFlags::CGEventFlagAlternate),
            meta_key: flags.contains(CGEventFlags::CGEventFlagCommand),
        },
    )
    .ok();
    match key {
        "Shift" | "Meta" => CallbackResult::Keep,
        _ => CallbackResult::Drop,
    }
}

fn named(code: CGKeyCode) -> Option<(&'static str, &'static str)> {
    match code {
        KeyCode::UP_ARROW => Some(("ArrowUp", "ArrowUp")),
        KeyCode::DOWN_ARROW => Some(("ArrowDown", "ArrowDown")),
        KeyCode::LEFT_ARROW => Some(("ArrowLeft", "ArrowLeft")),
        KeyCode::RIGHT_ARROW => Some(("ArrowRight", "ArrowRight")),
        KeyCode::RETURN => Some(("Enter", "Enter")),
        KeyCode::ESCAPE => Some(("Escape", "Escape")),
        KeyCode::SHIFT => Some(("Shift", "ShiftLeft")),
        KeyCode::RIGHT_SHIFT => Some(("Shift", "ShiftRight")),
        KeyCode::COMMAND => Some(("Meta", "MetaLeft")),
        KeyCode::RIGHT_COMMAND => Some(("Meta", "MetaRight")),
        _ => None,
    }
}

// Mouse moves aim directly in Rust and pass through (WindowServer ignores dropping them for hardware cursors anyway).
// Clicks and drags are swallowed so the app underneath never reacts, with drags coalesced before reaching the webview.
fn pointer(
    app: &AppHandle,
    aim: &watch::Sender<Option<Point>>,
    drag: &watch::Sender<Option<(String, Point)>>,
    dragging: &Cell<bool>,
    kind: CGEventType,
    event: &CGEvent,
) -> CallbackResult {
    let CGPoint { x, y } = event.location();
    let point = Point { x, y };
    match kind {
        CGEventType::MouseMoved => {
            aim.send_replace(Some(point));
            CallbackResult::Keep
        }
        CGEventType::LeftMouseDragged | CGEventType::RightMouseDragged => {
            if let Some(target) = app.state::<Stage>().under(point) {
                dragging.set(true);
                drag.send_replace(Some(target));
            }
            CallbackResult::Drop
        }
        _ => {
            let (name, button) = match kind {
                CGEventType::LeftMouseDown => ("down", 0),
                CGEventType::LeftMouseUp => ("up", 0),
                CGEventType::RightMouseDown => ("down", 2),
                CGEventType::RightMouseUp => ("up", 2),
                _ => return CallbackResult::Keep,
            };
            if let Some((label, Point { x, y })) = app.state::<Stage>().under(point) {
                if matches!(kind, CGEventType::LeftMouseUp | CGEventType::RightMouseUp) {
                    drag.send_replace(None);
                    if dragging.replace(false) {
                        app.emit_to(
                            &label,
                            "pointer",
                            Pointer {
                                kind: "move",
                                x,
                                y,
                                button: 0,
                            },
                        )
                        .ok();
                    }
                }
                app.emit_to(
                    label,
                    "pointer",
                    Pointer {
                        kind: name,
                        x,
                        y,
                        button,
                    },
                )
                .ok();
            }
            CallbackResult::Drop
        }
    }
}

fn frame_of(
    CGRect {
        origin,
        size: extent,
    }: CGRect,
) -> Frame {
    Frame {
        x: origin.x,
        y: origin.y,
        width: extent.width,
        height: extent.height,
    }
}

impl Tree for Accessibility {
    type Node = Element;

    // The system-wide hit test asks the window server, which skips click-through windows that the window list reports on top, such as a notch utility's transparent strip across the top of the display.
    // The overlays are click-through too, so the window list is only the fallback for a hit that lands on Pointshot.
    fn at(&self, point: Point) -> Option<Element> {
        let system = unsafe { Element::wrap_under_create_rule(AXUIElementCreateSystemWide()) };
        match hit(&system, point).and_then(|node| pid_of(&node).map(|pid| (node, pid))) {
            Some((node, pid)) if pid != self.pid => {
                self.expose(&application(pid), pid);
                Some(node)
            }
            _ => {
                let pid = self.owner_at(point)?;
                let application = application(pid);
                self.expose(&application, pid);
                hit(&application, point)
            }
        }
    }

    fn parent(&self, node: &Element) -> Option<Element> {
        let parent = self.attribute(node, "AXParent")?.downcast::<Element>()?;
        match self.text(&parent, "AXRole").as_str() {
            "AXApplication" => None,
            _ => Some(parent),
        }
    }

    fn children(&self, node: &Element) -> Vec<Element> {
        self.attribute(node, "AXChildren")
            .and_then(|children| children.downcast::<CFArray>())
            .map(|children| {
                children
                    .iter()
                    .map(|child| unsafe { Element::wrap_under_get_rule(*child as ElementRef) })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn frame(&self, node: &Element) -> Option<Frame> {
        let origin: CGPoint = self.value(node, "AXPosition", CG_POINT)?;
        let extent: CGSize = self.value(node, "AXSize", CG_SIZE)?;
        Some(frame_of(CGRect::new(&origin, &extent)))
    }

    fn label(&self, node: &Element) -> String {
        [
            self.text(node, "AXRoleDescription"),
            self.text(node, "AXTitle"),
            self.text(node, "AXDescription"),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
    }
}
