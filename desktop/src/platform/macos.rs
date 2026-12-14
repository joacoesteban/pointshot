use crate::capture::{CaptureRequest, CapturedImage, DisplaySlice};
use crate::permissions::{Permission, Permissions};
use crate::picker::{Picker, Source};
use crate::platform::macos_capture;
use crate::platform::{Key, Modifiers};
use crate::shortcut::Hotkey;
use crate::stage::{Screen, Stage};
use crate::tree::{Bounds, Frame, Point, Step, Tree};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::{CFData, CFDataRef};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::mach_port::{CFMachPort, CFMachPortRef};
use core_foundation::number::CFNumber;
use core_foundation::runloop::{CFRunLoop, kCFRunLoopCommonModes};
use core_foundation::string::{CFString, CFStringRef};
use core_foundation::{declare_TCFType, impl_TCFType};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CGKeyCode, CallbackResult, EventField, KeyCode,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use core_graphics::window::{
    kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowListExcludeDesktopElements,
    kCGWindowListOptionOnScreenOnly, kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession,
    NSDraggingSource, NSEvent, NSEventType, NSImage, NSRunningApplication, NSWindow,
    NSWindowCollectionBehavior,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString, NSURL};
use serde::Serialize;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use tauri_plugin_global_shortcut::Code;
use tokio::sync::watch;
use tokio::time::Instant;

#[repr(C)]
pub struct OpaqueElement(c_void);
type ElementRef = *const OpaqueElement;

declare_TCFType!(Element, ElementRef);
impl_TCFType!(Element, ElementRef, AXUIElementGetTypeID);

// AXValueType and AXError constants from HIServices' AXValue.h and AXError.h.
const CG_POINT: u32 = 1;
const CG_SIZE: u32 = 2;
const CG_RECT: u32 = 3;
const SUCCESS: i32 = 0;
const ILLEGAL_ARGUMENT: i32 = -25201;
const INVALID_UI_ELEMENT: i32 = -25202;
const CANNOT_COMPLETE: i32 = -25204;
const ATTRIBUTE_UNSUPPORTED: i32 = -25205;
const NOT_IMPLEMENTED: i32 = -25208;
const NO_VALUE: i32 = -25212;
// Short enough that an app that stops answering, or a remote one, stalls the aim only briefly.
const AX_TIMEOUT_SECS: f32 = 0.15;
const MAX_CLIP_DEPTH: usize = 64;
// How far into a window the probe for an Electron app with no tree yet looks.
const PROBE_NODES: usize = 24;
const PROBE_DEPTH: usize = 3;
const PROBE_CHILDREN: usize = 8;
// About how long Electron takes to build its tree once asked, so a still pointer aims again after it.
const REAIM_DELAY: Duration = Duration::from_millis(750);
// AppKit posts NSApplicationDidChangeScreenParametersNotification at refresh rate during HDR headroom ramps, so rapid bursts coalesce into one warm-up.
const SCREENS_DEBOUNCE: Duration = Duration::from_millis(250);
// The menu bar sits at kCGMainMenuWindowLevel (24), above Tauri's always-on-top level, so the overlay takes the pop-up menu level.
const OVER_MENU_BAR: isize = 101;
// NSFloatingWindowLevel: a pinned capture stays above normal windows but under the menu bar and the Dock.
const FLOATING_LEVEL: isize = 3;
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
static LAYOUT_APP: OnceLock<AppHandle> = OnceLock::new();
static SCREENS_TX: OnceLock<watch::Sender<u64>> = OnceLock::new();
// kCGEventSourceStateCombinedSessionState.
const COMBINED_SESSION_STATE: i32 = 0;
// The longer side of the image under the pointer while a capture is dragged out, in points.
const DRAG_PREVIEW: f64 = 120.;

thread_local! {
    // AppKit holds the dragging source weakly, so the latest one lives here until the next drag.
    static DRAG_SOURCE: RefCell<Option<Retained<DragSource>>> = const { RefCell::new(None) };
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and DragSource does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn source_operation_mask(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            NSDragOperation::Copy
        }
    }
);

impl DragSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

// Carbon UnicodeUtilities constants (kUCKeyActionDisplay, kUCKeyTranslateNoDeadKeysMask, shiftKey >> 8)
// and CFNotificationSuspensionBehaviorCoalesce.
const KEY_ACTION_DISPLAY: u16 = 3;
const NO_DEAD_KEYS: u32 = 1;
const SHIFT_MODIFIER: u32 = 2;
const COALESCE: isize = 2;

// ANSI hardware keycodes matching global-hotkey's macOS scancode table.
const LAYOUT_KEYS: [(Code, u16, char); 47] = [
    (Code::KeyA, 0x00, 'a'),
    (Code::KeyS, 0x01, 's'),
    (Code::KeyD, 0x02, 'd'),
    (Code::KeyF, 0x03, 'f'),
    (Code::KeyH, 0x04, 'h'),
    (Code::KeyG, 0x05, 'g'),
    (Code::KeyZ, 0x06, 'z'),
    (Code::KeyX, 0x07, 'x'),
    (Code::KeyC, 0x08, 'c'),
    (Code::KeyV, 0x09, 'v'),
    (Code::KeyB, 0x0b, 'b'),
    (Code::KeyQ, 0x0c, 'q'),
    (Code::KeyW, 0x0d, 'w'),
    (Code::KeyE, 0x0e, 'e'),
    (Code::KeyR, 0x0f, 'r'),
    (Code::KeyY, 0x10, 'y'),
    (Code::KeyT, 0x11, 't'),
    (Code::Digit1, 0x12, '1'),
    (Code::Digit2, 0x13, '2'),
    (Code::Digit3, 0x14, '3'),
    (Code::Digit4, 0x15, '4'),
    (Code::Digit6, 0x16, '6'),
    (Code::Digit5, 0x17, '5'),
    (Code::Equal, 0x18, '='),
    (Code::Digit9, 0x19, '9'),
    (Code::Digit7, 0x1a, '7'),
    (Code::Minus, 0x1b, '-'),
    (Code::Digit8, 0x1c, '8'),
    (Code::Digit0, 0x1d, '0'),
    (Code::BracketRight, 0x1e, ']'),
    (Code::KeyO, 0x1f, 'o'),
    (Code::KeyU, 0x20, 'u'),
    (Code::BracketLeft, 0x21, '['),
    (Code::KeyI, 0x22, 'i'),
    (Code::KeyP, 0x23, 'p'),
    (Code::KeyL, 0x25, 'l'),
    (Code::KeyJ, 0x26, 'j'),
    (Code::Quote, 0x27, '\''),
    (Code::KeyK, 0x28, 'k'),
    (Code::Semicolon, 0x29, ';'),
    (Code::Backslash, 0x2a, '\\'),
    (Code::Comma, 0x2b, ','),
    (Code::Slash, 0x2c, '/'),
    (Code::KeyN, 0x2d, 'n'),
    (Code::KeyM, 0x2e, 'm'),
    (Code::Period, 0x2f, '.'),
    (Code::Backquote, 0x32, '`'),
];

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
    fn AXUIElementCopyMultipleAttributeValues(
        element: ElementRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> i32;
    fn AXUIElementSetMessagingTimeout(element: ElementRef, timeout_in_seconds: f32) -> i32;
    fn AXUIElementSetAttributeValue(
        element: ElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> i32;
    fn AXValueGetTypeID() -> core_foundation::base::CFTypeID;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> bool;
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    // Private, but the only way from an AX window to its window server ID, which every screenshot utility relies on.
    fn _AXUIElementGetWindow(element: ElementRef, out: *mut u32) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(options: u32, relative_to: u32) -> CFArrayRef;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISGetInputSourceProperty(source: CFTypeRef, property_key: CFStringRef) -> CFTypeRef;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        key_layout_ptr: *const c_void,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> i32;
    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    static kTISNotifySelectedKeyboardInputSourceChanged: CFStringRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFNotificationCenterGetDistributedCenter() -> *mut c_void;
    fn CFNotificationCenterGetLocalCenter() -> *mut c_void;
    fn CFNotificationCenterAddObserver(
        center: *mut c_void,
        observer: *const c_void,
        call_back: extern "C" fn(
            *mut c_void,
            *mut c_void,
            CFStringRef,
            *const c_void,
            CFDictionaryRef,
        ),
        name: CFStringRef,
        object: *const c_void,
        suspension_behavior: isize,
    );
}

pub struct Accessibility {
    pid: i32,
    system: Element,
    clips: RefCell<Vec<(Element, Clip)>>,
    roles: RefCell<Vec<(Element, String)>>,
    checked: RefCell<HashSet<i32>>,
    exposed: RefCell<HashSet<i32>>,
    just_exposed: Cell<bool>,
}

// The area of the screen a node's content can show in, as its scroll areas and window cut it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Clip {
    Unbounded,
    Empty,
    Bounds(Frame),
}

impl Clip {
    // A rectangle with no area is taken as unreported, not as hiding everything inside it.
    fn intersect(self, rect: Frame) -> Self {
        match (self, rect.rendered()) {
            (_, false) => self,
            (Self::Unbounded, true) => Self::Bounds(rect),
            (Self::Empty, true) => Self::Empty,
            (Self::Bounds(bounds), true) => {
                bounds.intersect(&rect).map_or(Self::Empty, Self::Bounds)
            }
        }
    }

    fn apply(self, frame: Frame) -> Option<Frame> {
        match self {
            Self::Unbounded => Some(frame),
            Self::Empty => None,
            Self::Bounds(bounds) => bounds.intersect(&frame),
        }
    }
}

// Surfaces that float over their owner, so their owner's window or scroll area never cuts them.
fn is_surface(role: &str) -> bool {
    matches!(
        role,
        "AXWindow" | "AXApplication" | "AXMenu" | "AXPopover" | "AXSheet" | "AXHelpTag"
    )
}

// Containers that expose AXVisibleChildren for virtualized or scrolled content, avoiding a wasted query on every other node.
fn supports_visible_children(role: &str) -> bool {
    matches!(
        role,
        "AXTable"
            | "AXOutline"
            | "AXList"
            | "AXBrowser"
            | "AXGrid"
            | "AXScrollArea"
            | "AXWebArea"
            | "AXLayoutArea"
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Probe {
    Populated,
    Unpopulated,
    Unresponsive,
}

// Sets the messaging timeout for calls on the element; on the system-wide element, for every call.
fn set_timeout(element: &Element) {
    unsafe { AXUIElementSetMessagingTimeout(element.as_concrete_TypeRef(), AX_TIMEOUT_SECS) };
}

fn decode<T>(value: &CFType, kind: u32) -> Option<T> {
    if value.type_of() != unsafe { AXValueGetTypeID() } {
        return None;
    }
    let mut out = MaybeUninit::<T>::uninit();
    match unsafe { AXValueGetValue(value.as_CFTypeRef(), kind, out.as_mut_ptr().cast()) } {
        true => Some(unsafe { out.assume_init() }),
        false => None,
    }
}

// A visible frame with no area is treated as unreported, matching Clip::intersect.
fn apply_visible(frame: Frame, visible: Option<Frame>) -> Option<Frame> {
    match visible {
        Some(visible) if visible.rendered() => frame.intersect(&visible),
        _ => Some(frame),
    }
}

fn text_of(value: Option<CFType>) -> String {
    value
        .and_then(|value| value.downcast::<CFString>())
        .map(|value| value.to_string())
        .unwrap_or_default()
}

fn element_of(value: Option<CFType>) -> Option<Element> {
    value?.downcast::<Element>()
}

fn elements_of(value: Option<CFType>) -> Vec<Element> {
    value
        .and_then(|value| value.downcast::<CFArray>())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    (!item.is_null())
                        .then(|| unsafe { CFType::wrap_under_get_rule(*item) })
                        .and_then(|value| value.downcast::<Element>())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn rect_of(position: Option<&CFType>, size: Option<&CFType>) -> Option<Frame> {
    let origin: CGPoint = decode(position?, CG_POINT)?;
    let extent: CGSize = decode(size?, CG_SIZE)?;
    Some(frame_of(CGRect::new(&origin, &extent)))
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
            true => {
                let system =
                    unsafe { Element::wrap_under_create_rule(AXUIElementCreateSystemWide()) };
                set_timeout(&system);
                Ok(Self {
                    pid: std::process::id() as i32,
                    system,
                    clips: RefCell::default(),
                    roles: RefCell::default(),
                    checked: RefCell::default(),
                    exposed: RefCell::default(),
                    just_exposed: Cell::default(),
                })
            }
            false => anyhow::bail!(
                "Pointshot needs the Accessibility permission. Allow it in System Settings, Privacy & Security, Accessibility, then try again."
            ),
        }
    }

    fn owner_at(&self, point: Point) -> Option<i32> {
        on_screen_windows()
            .into_iter()
            .find_map(|OnScreen { pid, frame, .. }| {
                match (pid == self.pid, frame.contains(point)) {
                    (false, true) => Some(pid),
                    _ => None,
                }
            })
    }

    fn at_owner(&self, point: Point) -> Option<Element> {
        let pid = self.owner_at(point)?;
        let application = application(pid);
        match hit(&application, point) {
            Ok(node) => {
                self.expose(&application, pid, Some(&node));
                Some(node)
            }
            Err(CANNOT_COMPLETE) => None,
            Err(_) => {
                self.expose(&application, pid, None);
                None
            }
        }
    }

    // The window server's ID of the node's window, which ScreenCaptureKit captures on its own, shadow and all.
    pub fn window_id(&self, node: &Element) -> Option<u32> {
        let window = self
            .attribute(node, "AXWindow")
            .and_then(|window| window.downcast::<Element>())
            .unwrap_or_else(|| self.window(node));
        let mut id = 0;
        match unsafe { _AXUIElementGetWindow(window.as_concrete_TypeRef(), &mut id) } {
            SUCCESS if id != 0 => Some(id),
            _ => {
                let (pid, bounds) = (pid_of(&window)?, self.raw_frame(&window)?);
                on_screen_windows()
                    .into_iter()
                    .find(|candidate| {
                        candidate.pid == pid && rounded(candidate.frame) == rounded(bounds)
                    })
                    .map(|OnScreen { id, .. }| id)
            }
        }
    }

    fn raw_frame(&self, node: &Element) -> Option<Frame> {
        let [position, size] = self.read(node, ["AXPosition", "AXSize"]);
        rect_of(position.as_ref(), size.as_ref())
    }

    // Electron builds its accessibility tree only for a client that sets this on the application, about a second after it does.
    // An app whose tree is already there is left alone; an unresponsive probe is not cached so a busy or App-Napped app can be probed again.
    fn expose(&self, application: &Element, pid: i32, hit_node: Option<&Element>) {
        if self.checked.borrow().contains(&pid) {
            return;
        }
        match self.probe(application, hit_node) {
            Probe::Unresponsive => {}
            Probe::Populated => {
                self.checked.borrow_mut().insert(pid);
            }
            Probe::Unpopulated => {
                self.checked.borrow_mut().insert(pid);
                if manual(application, CFBoolean::true_value()) == SUCCESS {
                    self.exposed.borrow_mut().insert(pid);
                    self.just_exposed.set(true);
                }
            }
        }
    }

    fn record_role(&self, node: &Element, role: &str) {
        if role.is_empty() {
            return;
        }
        let mut roles = self.roles.borrow_mut();
        if !roles.iter().any(|(element, _)| element == node) {
            roles.push((node.clone(), role.to_owned()));
        }
    }

    // Before Electron builds its tree, a hit lands on its window or a bare group in it, and the window holds no more than a few empty levels.
    fn probe(&self, application: &Element, hit_node: Option<&Element>) -> Probe {
        let top = |role: &str| matches!(role, "AXWindow" | "AXApplication");
        if let Some(node) = hit_node {
            let Ok([role, parent]) = self.read_checked(node, ["AXRole", "AXParent"]) else {
                return Probe::Unresponsive;
            };
            let role = text_of(role);
            self.record_role(node, &role);
            if role == "AXWebArea" {
                return Probe::Populated;
            }
            if !top(&role)
                && let Some(parent) = element_of(parent)
            {
                match self.attribute_raw(&parent, "AXRole") {
                    Err(CANNOT_COMPLETE) => return Probe::Unresponsive,
                    Ok(role) => {
                        let role = text_of(Some(role));
                        self.record_role(&parent, &role);
                        if !top(&role) {
                            return Probe::Populated;
                        }
                    }
                    Err(_) => {}
                }
            }
        }
        let Ok([manual_flag, focused, main, windows]) = self.read_checked(
            application,
            [
                "AXManualAccessibility",
                "AXFocusedWindow",
                "AXMainWindow",
                "AXWindows",
            ],
        ) else {
            return Probe::Unresponsive;
        };
        if manual_flag
            .and_then(|value| value.downcast::<CFBoolean>())
            .is_some_and(bool::from)
        {
            return Probe::Populated;
        }
        let Some(window) = element_of(focused)
            .or_else(|| element_of(main))
            .or_else(|| elements_of(windows).into_iter().next())
        else {
            return Probe::Unpopulated;
        };
        self.record_role(&window, "AXWindow");
        let mut queue = VecDeque::from([(window, 0)]);
        let mut visited = 0;
        while let Some((node, depth)) = queue.pop_front() {
            if visited == PROBE_NODES {
                return Probe::Populated;
            }
            visited += 1;
            let role = match depth > 0 {
                true => match self.attribute_raw(&node, "AXRole") {
                    Err(CANNOT_COMPLETE) => return Probe::Unresponsive,
                    Ok(role) => {
                        let role = text_of(Some(role));
                        self.record_role(&node, &role);
                        Some(role)
                    }
                    Err(_) => None,
                },
                false => None,
            };
            let children = match self.children_raw(&node) {
                Ok(children) => children,
                Err(CANNOT_COMPLETE) => return Probe::Unresponsive,
                Err(_) => Vec::new(),
            };
            if !children.is_empty()
                && (depth + 1 >= PROBE_DEPTH || role.as_deref() == Some("AXWebArea"))
            {
                return Probe::Populated;
            }
            queue.extend(
                children
                    .into_iter()
                    .take(PROBE_CHILDREN)
                    .map(|child| (child, depth + 1)),
            );
        }
        Probe::Unpopulated
    }

    // Exposes the frontmost app before the overlays open, so its tree is building while they do.
    pub fn prepare(&self) -> bool {
        let front = on_screen_windows().into_iter().find_map(
            |OnScreen {
                 pid, layer, frame, ..
             }| {
                (pid != self.pid && layer == 0 && frame.width > 1. && frame.height > 1.)
                    .then_some(pid)
            },
        );
        if let Some(pid) = front {
            self.expose(&application(pid), pid, None);
        }
        self.take_newly_exposed()
    }

    pub fn take_newly_exposed(&self) -> bool {
        self.just_exposed.replace(false)
    }

    pub fn clear_cache(&self) {
        self.clips.borrow_mut().clear();
        self.roles.borrow_mut().clear();
    }

    pub fn release(&self) {
        self.clear_cache();
        self.checked.take();
        self.just_exposed.set(false);
        self.exposed.take().into_iter().for_each(|pid| {
            manual(&application(pid), CFBoolean::false_value());
        });
    }

    // Unbounded where no scroll area or window above cuts the node's content.
    fn clip_bounds(&self, node: &Element, depth: usize) -> Clip {
        if depth > MAX_CLIP_DEPTH {
            return Clip::Unbounded;
        }
        let known = self
            .clips
            .borrow()
            .iter()
            .find_map(|(element, clip)| (element == node).then_some(*clip));
        if let Some(clip) = known {
            return clip;
        }
        let [role, position, size, parent] =
            self.read(node, ["AXRole", "AXPosition", "AXSize", "AXParent"]);
        let role = text_of(role);
        self.record_role(node, &role);
        let raw_frame = rect_of(position.as_ref(), size.as_ref());
        let above = |parent: Option<CFType>| {
            element_of(parent).map_or(Clip::Unbounded, |parent| {
                self.clip_bounds(&parent, depth + 1)
            })
        };
        let clip = match role.as_str() {
            "AXApplication" | "AXHelpTag" => Clip::Unbounded,
            "AXWindow" | "AXMenu" | "AXPopover" | "AXSheet" => {
                raw_frame.map_or(Clip::Unbounded, |rect| Clip::Unbounded.intersect(rect))
            }
            "AXScrollArea" => {
                let above = above(parent);
                raw_frame.map_or(above, |rect| above.intersect(rect))
            }
            _ => above(parent),
        };
        self.clips.borrow_mut().push((node.clone(), clip));
        clip
    }

    fn attribute_raw(&self, node: &Element, name: &'static str) -> Result<CFType, i32> {
        let mut value: CFTypeRef = std::ptr::null();
        let name = CFString::from_static_string(name);
        match unsafe {
            AXUIElementCopyAttributeValue(
                node.as_concrete_TypeRef(),
                name.as_concrete_TypeRef(),
                &mut value,
            )
        } {
            SUCCESS if !value.is_null() => Ok(unsafe { CFType::wrap_under_create_rule(value) }),
            SUCCESS => Err(NO_VALUE),
            error => Err(error),
        }
    }

    fn attribute(&self, node: &Element, name: &'static str) -> Option<CFType> {
        self.attribute_raw(node, name).ok()
    }

    // Queries AXVisibleChildren only for containers that expose it (or whose role is not cached yet)
    // so regular nodes take a single IPC while huge tables and web areas never materialize off-screen AXChildren.
    fn children_raw(&self, node: &Element) -> Result<Vec<Element>, i32> {
        let try_visible = self
            .roles
            .borrow()
            .iter()
            .find(|(element, _)| element == node)
            .is_none_or(|(_, role)| supports_visible_children(role));
        if try_visible {
            match self.attribute_raw(node, "AXVisibleChildren") {
                Ok(value) => {
                    let visible = elements_of(Some(value));
                    if !visible.is_empty() {
                        return Ok(visible);
                    }
                }
                Err(error @ (CANNOT_COMPLETE | INVALID_UI_ELEMENT)) => return Err(error),
                Err(_) => {}
            }
        }
        match self.attribute_raw(node, "AXChildren") {
            Ok(value) => Ok(elements_of(Some(value))),
            Err(error @ (CANNOT_COMPLETE | INVALID_UI_ELEMENT)) => Err(error),
            Err(_) => Ok(Vec::new()),
        }
    }

    // Attributes the node lacks come back as AXError values, which decode as nothing, instead of failing the batch.
    fn attributes(
        &self,
        node: &Element,
        names: &[&'static str],
    ) -> Result<Vec<Option<CFType>>, i32> {
        let names = names
            .iter()
            .map(|name| CFString::from_static_string(name))
            .collect::<Vec<_>>();
        let names = CFArray::from_CFTypes(&names);
        let mut values: CFArrayRef = std::ptr::null();
        let status = unsafe {
            AXUIElementCopyMultipleAttributeValues(
                node.as_concrete_TypeRef(),
                names.as_concrete_TypeRef(),
                0,
                &mut values,
            )
        };
        match status {
            SUCCESS if !values.is_null() => {
                let values: CFArray = unsafe { CFArray::wrap_under_create_rule(values) };
                Ok(values
                    .iter()
                    .map(|value| {
                        (!value.is_null()).then(|| unsafe { CFType::wrap_under_get_rule(*value) })
                    })
                    .collect())
            }
            SUCCESS => Err(CANNOT_COMPLETE),
            error => Err(error),
        }
    }

    // Falls back to single reads only when batching is unsupported, so a timeout never multiplies by N+1.
    fn read_checked<const N: usize>(
        &self,
        node: &Element,
        names: [&'static str; N],
    ) -> Result<[Option<CFType>; N], i32> {
        match self.attributes(node, &names) {
            Ok(values) => match <[Option<CFType>; N]>::try_from(values) {
                Ok(values) => Ok(values),
                Err(_) => Ok(names.map(|name| self.attribute(node, name))),
            },
            Err(NOT_IMPLEMENTED | ILLEGAL_ARGUMENT | ATTRIBUTE_UNSUPPORTED) => {
                let mut out = [const { None }; N];
                for (slot, name) in out.iter_mut().zip(names) {
                    match self.attribute_raw(node, name) {
                        Ok(value) => *slot = Some(value),
                        Err(CANNOT_COMPLETE) => return Err(CANNOT_COMPLETE),
                        Err(_) => {}
                    }
                }
                Ok(out)
            }
            Err(error) => Err(error),
        }
    }

    fn read<const N: usize>(
        &self,
        node: &Element,
        names: [&'static str; N],
    ) -> [Option<CFType>; N] {
        self.read_checked(node, names)
            .unwrap_or([const { None }; N])
    }

    fn text(&self, node: &Element, name: &'static str) -> String {
        text_of(self.attribute(node, name))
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

    pub fn capture(
        &self,
        CaptureRequest { frame, window_id }: CaptureRequest,
    ) -> anyhow::Result<CapturedImage> {
        match window_id {
            Some(window_id) => macos_capture::capture_window(window_id)
                .or_else(|_| macos_capture::capture_frame(frame, self.pid)),
            None => macos_capture::capture_frame(frame, self.pid),
        }
    }

    pub fn capture_displays(&self) -> anyhow::Result<Vec<DisplaySlice>> {
        macos_capture::capture_displays(self.pid)
    }
}

// Samples the screen for Area mode's loupe without the picker's thread, which the aim needs.
pub fn capture_loupe(frame: Frame) -> anyhow::Result<CapturedImage> {
    macos_capture::capture_frame(frame, std::process::id() as i32)
}

// ScreenCaptureKit leaves Pointshot's own windows out, so the overlays need no time to leave the screen.
pub fn offstage_delay() -> Duration {
    Duration::ZERO
}

struct OnScreen {
    id: u32,
    pid: i32,
    layer: i32,
    frame: Frame,
}

fn rounded(
    Frame {
        x,
        y,
        width,
        height,
    }: Frame,
) -> [i64; 4] {
    [x, y, width, height].map(|value| value.round() as i64)
}

fn on_screen_windows() -> Vec<OnScreen> {
    let windows: CFArray<CFDictionary<CFString, CFType>> = unsafe {
        CFArray::wrap_under_create_rule(CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        ))
    };
    let number_key = unsafe { CFString::wrap_under_get_rule(kCGWindowNumber) };
    let owner_key = unsafe { CFString::wrap_under_get_rule(kCGWindowOwnerPID) };
    let bounds_key = unsafe { CFString::wrap_under_get_rule(kCGWindowBounds) };
    let layer_key = unsafe { CFString::wrap_under_get_rule(kCGWindowLayer) };
    windows
        .iter()
        .filter_map(|window| {
            let number = |key: &CFString| window.find(key)?.downcast::<CFNumber>();
            Some(OnScreen {
                id: u32::try_from(number(&number_key)?.to_i64()?).ok()?,
                pid: number(&owner_key)?.to_i32()?,
                layer: number(&layer_key)?.to_i32()?,
                frame: frame_of(CGRect::from_dict_representation(
                    &window.find(&bounds_key)?.downcast::<CFDictionary>()?,
                )?),
            })
        })
        .collect()
}

fn application(pid: i32) -> Element {
    let application = unsafe { Element::wrap_under_create_rule(AXUIElementCreateApplication(pid)) };
    set_timeout(&application);
    application
}

fn pid_of(node: &Element) -> Option<i32> {
    let mut pid = 0;
    match unsafe { AXUIElementGetPid(node.as_concrete_TypeRef(), &mut pid) } {
        SUCCESS => Some(pid),
        _ => None,
    }
}

fn hit(scope: &Element, Point { x, y }: Point) -> Result<Element, i32> {
    let mut element: ElementRef = std::ptr::null();
    match unsafe {
        AXUIElementCopyElementAtPosition(
            scope.as_concrete_TypeRef(),
            x as f32,
            y as f32,
            &mut element,
        )
    } {
        SUCCESS if !element.is_null() => Ok(unsafe { Element::wrap_under_create_rule(element) }),
        SUCCESS => Err(NO_VALUE),
        error => Err(error),
    }
}

fn manual(application: &Element, value: CFBoolean) -> i32 {
    let name = CFString::from_static_string("AXManualAccessibility");
    unsafe {
        AXUIElementSetAttributeValue(
            application.as_concrete_TypeRef(),
            name.as_concrete_TypeRef(),
            value.as_CFTypeRef(),
        )
    }
}

pub fn pixels_per_unit(scale: f64) -> f64 {
    scale
}

pub(crate) fn on_main<T: Send + 'static>(
    app: &AppHandle,
    task: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if MainThreadMarker::new().is_some() {
        return Some(task());
    }
    let (tx, rx) = mpsc::channel();
    app.run_on_main_thread(move || {
        tx.send(task()).ok();
    })
    .ok()?;
    rx.recv().ok()
}

fn translate(layout: &[u8], keycode: u16, modifiers: u32) -> Option<char> {
    let mut dead = 0u32;
    let mut chars = [0u16; 4];
    let mut len = 0usize;
    let status = unsafe {
        UCKeyTranslate(
            layout.as_ptr().cast(),
            keycode,
            KEY_ACTION_DISPLAY,
            modifiers,
            u32::from(LMGetKbdType()),
            NO_DEAD_KEYS,
            &mut dead,
            chars.len(),
            &mut len,
            chars.as_mut_ptr(),
        )
    };
    match (status, len) {
        (SUCCESS, 1) => char::from_u32(u32::from(chars[0])).map(|c| c.to_ascii_lowercase()),
        _ => None,
    }
}

fn with_source<T>(source: CFTypeRef, read: &impl Fn(&[u8]) -> Option<T>) -> Option<T> {
    if source.is_null() {
        return None;
    }
    let source = unsafe { CFType::wrap_under_create_rule(source) };
    let data = unsafe {
        TISGetInputSourceProperty(source.as_CFTypeRef(), kTISPropertyUnicodeKeyLayoutData)
    };
    if data.is_null() {
        return None;
    }
    let data = unsafe { CFData::wrap_under_get_rule(data as CFDataRef) };
    read(data.bytes())
}

// TIS APIs must run on the main thread; non-ASCII input sources fall back to the active ASCII-capable layout.
fn with_layout<T>(read: impl Fn(&[u8]) -> Option<T>) -> Option<T> {
    with_source(unsafe { TISCopyCurrentKeyboardLayoutInputSource() }, &read).or_else(|| {
        with_source(
            unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() },
            &read,
        )
    })
}

fn physical_for_layout(logical: Code) -> Code {
    let Some(target) = LAYOUT_KEYS
        .iter()
        .find_map(|&(code, _, ch)| (code == logical).then_some(ch))
    else {
        return logical;
    };
    with_layout(|layout| {
        [0, SHIFT_MODIFIER].into_iter().find_map(|modifiers| {
            LAYOUT_KEYS.iter().find_map(|&(physical, keycode, _)| {
                (translate(layout, keycode, modifiers) == Some(target)).then_some(physical)
            })
        })
    })
    .unwrap_or(logical)
}

fn logical_for_layout(physical: Code) -> Code {
    let Some(keycode) = LAYOUT_KEYS
        .iter()
        .find_map(|&(code, kc, _)| (code == physical).then_some(kc))
    else {
        return physical;
    };
    with_layout(|layout| {
        [0, SHIFT_MODIFIER].into_iter().find_map(|modifiers| {
            let translated = translate(layout, keycode, modifiers)?;
            LAYOUT_KEYS
                .iter()
                .find_map(|&(logical, _, ch)| (ch == translated).then_some(logical))
        })
    })
    .unwrap_or(physical)
}

// Carbon's RegisterEventHotKey takes physical ANSI keycodes, so global-hotkey's Code::KeyS binds the QWERTY S position unless mapped through the active layout.
pub fn physical_code(app: &AppHandle, logical: Code) -> Code {
    on_main(app, move || physical_for_layout(logical)).unwrap_or(logical)
}

pub fn logical_code(app: &AppHandle, physical: Code) -> Code {
    on_main(app, move || logical_for_layout(physical)).unwrap_or(physical)
}

extern "C" fn layout_changed(
    _: *mut c_void,
    _: *mut c_void,
    _: CFStringRef,
    _: *const c_void,
    _: CFDictionaryRef,
) {
    if let Some(app) = LAYOUT_APP.get().cloned() {
        tauri::async_runtime::spawn(async move {
            app.state::<Hotkey>().rebind(&app);
        });
    }
}

pub fn watch_layout(app: &AppHandle) {
    if LAYOUT_APP.set(app.clone()).is_ok() {
        unsafe {
            CFNotificationCenterAddObserver(
                CFNotificationCenterGetDistributedCenter(),
                (&raw const LAYOUT_APP).cast(),
                layout_changed,
                kTISNotifySelectedKeyboardInputSourceChanged,
                std::ptr::null(),
                COALESCE,
            );
        }
    }
}

async fn debounce<F, Fut>(mut rx: watch::Receiver<u64>, delay: Duration, mut run: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    while rx.changed().await.is_ok() {
        rx.borrow_and_update();
        loop {
            match tokio::time::timeout(delay, rx.changed()).await {
                Ok(Ok(())) => {
                    rx.borrow_and_update();
                }
                Ok(Err(_)) => return,
                Err(_) => break,
            }
        }
        run().await;
    }
}

extern "C" fn screens_changed(
    _: *mut c_void,
    _: *mut c_void,
    _: CFStringRef,
    _: *const c_void,
    _: CFDictionaryRef,
) {
    if let Some(tx) = SCREENS_TX.get() {
        tx.send_modify(|count| *count = count.wrapping_add(1));
    }
}

// Displays added, removed or rearranged get their overlays ready before the next capture.
pub fn watch_screens(app: &AppHandle) {
    let (tx, rx) = watch::channel(0u64);
    if SCREENS_TX.set(tx).is_ok() {
        let app = app.clone();
        tauri::async_runtime::spawn(debounce(rx, SCREENS_DEBOUNCE, move || {
            let app = app.clone();
            async move {
                app.state::<Stage>().warm(&app).await;
            }
        }));
        let name =
            CFString::from_static_string("NSApplicationDidChangeScreenParametersNotification");
        unsafe {
            CFNotificationCenterAddObserver(
                CFNotificationCenterGetLocalCenter(),
                (&raw const SCREENS_TX).cast(),
                screens_changed,
                name.as_concrete_TypeRef(),
                std::ptr::null(),
                COALESCE,
            );
        }
    }
}

pub fn modifiers() -> Modifiers {
    let flags = unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) };
    Modifiers {
        shift: flags & CGEventFlags::CGEventFlagShift.bits() != 0,
        command: flags & CGEventFlags::CGEventFlagCommand.bits() != 0,
    }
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

fn appkit_frame(screen: &Screen, primary_height: f64) -> NSRect {
    let x = f64::from(screen.origin.x) / screen.scale;
    let y = f64::from(screen.origin.y) / screen.scale;
    let width = f64::from(screen.size.width) / screen.scale;
    let height = f64::from(screen.size.height) / screen.scale;
    NSRect::new(
        NSPoint::new(x, primary_height - y - height),
        NSSize::new(width, height),
    )
}

pub fn place(window: &WebviewWindow, screen: &Screen) -> tauri::Result<()> {
    let frame = appkit_frame(screen, CGDisplay::main().pixels_high() as f64);
    native(window, move |window| {
        window.setLevel(OVER_MENU_BAR);
        window.setFrame_display(frame, true);
    })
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

// Like an overlay, a toast or a pinned capture never activates Pointshot, but it takes its own hover, clicks and drags.
pub fn floating(window: &WebviewWindow) -> tauri::Result<()> {
    native(window, |window| {
        if window.respondsToSelector(sel!(_setPreventsActivation:)) {
            let () = unsafe { msg_send![window, _setPreventsActivation: true] };
        }
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        window.setLevel(OVER_MENU_BAR);
    })
}

// A pinned capture floats like a toast, but at the floating level, so it never covers the menu bar or the Dock.
pub fn pin_window(window: &WebviewWindow) -> tauri::Result<()> {
    native(window, |window| {
        if window.respondsToSelector(sel!(_setPreventsActivation:)) {
            let () = unsafe { msg_send![window, _setPreventsActivation: true] };
        }
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        window.setLevel(FLOATING_LEVEL);
    })
}

// Sets position and size atomically: tao's set_size calls NSWindow.setContentSize:, which anchors the bottom-left and shifts taller windows upward.
pub fn reposition(window: &WebviewWindow, screen: &Screen) -> tauri::Result<()> {
    let frame = appkit_frame(screen, CGDisplay::main().pixels_high() as f64);
    native(window, move |window| {
        window.setFrame_display(frame, true);
    })
}

// Drags the file out of the window as Finder would, from the mouse-down that started it.
pub fn start_drag(window: &WebviewWindow, path: &std::path::Path) -> Result<(), String> {
    let path = path.to_string_lossy().into_owned();
    let target = window.clone();
    on_main(window.app_handle(), move || {
        let mtm = MainThreadMarker::new().ok_or("not on the main thread")?;
        let native = target.ns_window().map_err(|error| error.to_string())?;
        let ns_window = unsafe { &*native.cast::<NSWindow>() };
        let view = ns_window
            .contentView()
            .ok_or("the window has no content view")?;
        // Only a left button still down in this window can start a drag; a stale event would start one the user never made.
        let event = NSApplication::sharedApplication(mtm)
            .currentEvent()
            .filter(|event| {
                matches!(
                    event.r#type(),
                    NSEventType::LeftMouseDown | NSEventType::LeftMouseDragged
                ) && event.window(mtm).is_some_and(|window| {
                    std::ptr::eq(Retained::as_ptr(&window), ns_window as *const NSWindow)
                }) && NSEvent::pressedMouseButtons() & 1 != 0
            })
            .ok_or_else(|| "no active drag event".to_owned())?;
        let path = NSString::from_str(&path);
        let url = NSURL::fileURLWithPath(&path);
        let item = NSDraggingItem::initWithPasteboardWriter(
            NSDraggingItem::alloc(),
            ProtocolObject::from_ref(&*url),
        );
        let image = NSImage::initWithContentsOfFile(NSImage::alloc(), &path);
        let size = image
            .as_deref()
            .map_or(NSSize::new(DRAG_PREVIEW, DRAG_PREVIEW), |image| {
                let NSSize { width, height } = image.size();
                let fit = (DRAG_PREVIEW / width.max(height).max(1.)).min(1.);
                let size = NSSize::new((width * fit).max(1.), (height * fit).max(1.));
                image.setSize(size);
                size
            });
        let NSPoint { x, y } = view.convertPoint_fromView(event.locationInWindow(), None);
        let frame = NSRect::new(
            NSPoint::new(x - size.width / 2., y - size.height / 2.),
            size,
        );
        unsafe {
            item.setDraggingFrame_contents(
                frame,
                image.as_deref().map(|image| image as &AnyObject),
            );
        }
        let source = DragSource::new(mtm);
        view.beginDraggingSessionWithItems_event_source(
            &NSArray::from_retained_slice(&[item]),
            &event,
            ProtocolObject::from_ref(&*source),
        );
        DRAG_SOURCE.set(Some(source));
        Ok(())
    })
    .ok_or_else(|| "the main thread is gone".to_owned())?
}

// The library's or the popup's Capture button leaves Pointshot active, which would show the app the user was in inactive in the capture.
// WebKit tracks the mouse only in the key window of the active app, so the overlay takes its input from a session event tap instead, which the Accessibility permission allows.
// Hover moves aim straight in Rust through a coalesced watch channel so they never flood the webview with evaluateJavaScript.
// An app exposed by the aim, or by the warm-up before the overlays opened, builds its tree a moment later, so a still pointer aims again then.
pub fn grab(app: &AppHandle, warm_up: bool) -> tauri::Result<()> {
    app.run_on_main_thread(|| {
        MainThreadMarker::new()
            .map(NSApplication::sharedApplication)
            .filter(|application| application.isActive())
            .iter()
            .for_each(|application| application.deactivate());
    })?;
    let (aim_tx, mut aim_rx) = watch::channel::<Option<Point>>(None);
    let (move_tx, mut move_rx) = watch::channel::<Option<(String, Point)>>(None);
    let aim_app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut reaim_at = warm_up.then(|| Instant::now() + REAIM_DELAY);
        let mut last_point = warm_up.then(|| cursor(&aim_app)).flatten();
        loop {
            let changed = match reaim_at {
                Some(deadline) => tokio::time::timeout_at(deadline, aim_rx.changed())
                    .await
                    .ok(),
                None => Some(aim_rx.changed().await),
            };
            match changed {
                Some(Err(_)) => break,
                Some(Ok(())) => {
                    let Some(point) = *aim_rx.borrow_and_update() else {
                        continue;
                    };
                    last_point = Some(point);
                    let outcome = aim_app.state::<Picker>().step(Step::Point(point)).await;
                    aim_app.state::<Stage>().show(&aim_app, outcome.aimed).ok();
                    if outcome.reaim {
                        reaim_at = Some(Instant::now() + REAIM_DELAY);
                    }
                }
                None => {
                    reaim_at = None;
                    let Some(point) = cursor(&aim_app).or(last_point) else {
                        continue;
                    };
                    if let Some(outcome) = aim_app.state::<Picker>().reaim(point).await {
                        aim_app.state::<Stage>().show(&aim_app, outcome.aimed).ok();
                        if outcome.reaim {
                            reaim_at = Some(Instant::now() + REAIM_DELAY);
                        }
                    }
                }
            }
        }
    });
    let move_app = app.clone();
    tauri::async_runtime::spawn(async move {
        while move_rx.changed().await.is_ok() {
            let Some((label, Point { x, y })) = move_rx.borrow_and_update().clone() else {
                continue;
            };
            move_app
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
        let state = TapState::default();
        // SAFETY: `tap` lives on this thread for the duration of `CFRunLoop::run_current()` and is dropped before returning.
        let tap = unsafe {
            CGEventTap::new_unchecked(
                CGEventTapLocation::Session,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                TAPPED.to_vec(),
                |_, kind, event| tapped(&app, &port, &aim_tx, &move_tx, &state, kind, event),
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

#[derive(Default)]
struct TapState {
    dragging: Cell<bool>,
    swallowed: SwallowedKeys,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyDisposition {
    Pass,
    Drop,
    Forward,
}

#[derive(Default)]
struct SwallowedKeys(RefCell<HashSet<CGKeyCode>>);

impl SwallowedKeys {
    // Only drops a KeyUp whose matching KeyDown was swallowed during this session.
    // A key already held when the tap started—such as the capture shortcut itself—must pass its KeyUp through
    // so Carbon's RegisterEventHotKey sees the release and does not suppress the next shortcut press.
    fn decide(&self, kind: CGEventType, keycode: CGKeyCode, autorepeat: bool) -> KeyDisposition {
        match kind {
            CGEventType::FlagsChanged => KeyDisposition::Pass,
            CGEventType::KeyDown => {
                if !autorepeat {
                    self.0.borrow_mut().insert(keycode);
                    return KeyDisposition::Forward;
                }
                match self.0.borrow().contains(&keycode) {
                    true => KeyDisposition::Forward,
                    false => KeyDisposition::Drop,
                }
            }
            CGEventType::KeyUp => match self.0.borrow_mut().remove(&keycode) {
                true => KeyDisposition::Forward,
                false => KeyDisposition::Pass,
            },
            _ => KeyDisposition::Drop,
        }
    }
}

fn tapped(
    app: &AppHandle,
    port: &OnceCell<CFMachPort>,
    aim: &watch::Sender<Option<Point>>,
    moved: &watch::Sender<Option<(String, Point)>>,
    state: &TapState,
    kind: CGEventType,
    event: &CGEvent,
) -> CallbackResult {
    match kind {
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
            port.get().iter().for_each(|port| enable(port, true));
            CallbackResult::Keep
        }
        CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged => {
            key(app, &state.swallowed, kind, event)
        }
        _ => pointer(app, aim, moved, &state.dragging, kind, event),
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

// The overlay takes every key pressed during the session, so stray keystrokes never reach the app underneath, and acts on the ones it names.
// Modifier changes, Command+Tab, and releases of keys already held when the session opened (like the capture shortcut itself) pass through.
fn key(
    app: &AppHandle,
    swallowed: &SwallowedKeys,
    kind: CGEventType,
    event: &CGEvent,
) -> CallbackResult {
    let Ok(keycode) =
        CGKeyCode::try_from(event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE))
    else {
        return match kind {
            CGEventType::FlagsChanged | CGEventType::KeyUp => CallbackResult::Keep,
            _ => CallbackResult::Drop,
        };
    };
    let flags = event.get_flags();
    if keycode == KeyCode::TAB && flags.contains(CGEventFlags::CGEventFlagCommand) {
        return CallbackResult::Keep;
    }
    let autorepeat = event.get_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT) != 0;
    let pass = match (kind, swallowed.decide(kind, keycode, autorepeat)) {
        (CGEventType::FlagsChanged, _) => CallbackResult::Keep,
        (_, KeyDisposition::Pass) => return CallbackResult::Keep,
        (_, KeyDisposition::Drop) => return CallbackResult::Drop,
        (_, KeyDisposition::Forward) => CallbackResult::Drop,
    };
    let Some((key, code)) = named(keycode) else {
        return pass;
    };
    // Escape ends the session from Rust too, so an overlay whose webview stopped answering never traps the user.
    if matches!(kind, CGEventType::KeyDown) && keycode == KeyCode::ESCAPE {
        app.state::<Stage>().cancel();
    }
    let down = match (kind, key) {
        (CGEventType::KeyDown, _) => true,
        (CGEventType::FlagsChanged, "Shift") => flags.contains(CGEventFlags::CGEventFlagShift),
        (CGEventType::FlagsChanged, _) => flags.contains(CGEventFlags::CGEventFlagCommand),
        _ => false,
    };
    let payload = Key {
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
    };
    // Key releases and modifier changes go to every overlay so Space or Shift never sticks on a display the pointer left.
    if !down || matches!(kind, CGEventType::FlagsChanged) {
        for label in app.state::<Stage>().overlays() {
            app.emit_to(label, "key", &payload).ok();
        }
        return pass;
    }
    let Some((label, _)) = cursor(app).and_then(|point| app.state::<Stage>().under(point)) else {
        return pass;
    };
    app.emit_to(label, "key", &payload).ok();
    pass
}

fn named(code: CGKeyCode) -> Option<(&'static str, &'static str)> {
    match code {
        KeyCode::UP_ARROW => Some(("ArrowUp", "ArrowUp")),
        KeyCode::DOWN_ARROW => Some(("ArrowDown", "ArrowDown")),
        KeyCode::LEFT_ARROW => Some(("ArrowLeft", "ArrowLeft")),
        KeyCode::RIGHT_ARROW => Some(("ArrowRight", "ArrowRight")),
        KeyCode::RETURN => Some(("Enter", "Enter")),
        KeyCode::ESCAPE => Some(("Escape", "Escape")),
        KeyCode::SPACE => Some((" ", "Space")),
        0x12 => Some(("1", "Digit1")),
        0x13 => Some(("2", "Digit2")),
        0x14 => Some(("3", "Digit3")),
        0x15 => Some(("4", "Digit4")),
        KeyCode::SHIFT => Some(("Shift", "ShiftLeft")),
        KeyCode::RIGHT_SHIFT => Some(("Shift", "ShiftRight")),
        KeyCode::COMMAND => Some(("Meta", "MetaLeft")),
        KeyCode::RIGHT_COMMAND => Some(("Meta", "MetaRight")),
        _ => None,
    }
}

// Mouse moves pass through (WindowServer ignores dropping them for hardware cursors anyway) and either aim directly in Rust or, in Area mode, reach the overlay for its loupe.
// Clicks and drags are swallowed so the app underneath never reacts, with moves and drags coalesced before reaching the webview.
fn pointer(
    app: &AppHandle,
    aim: &watch::Sender<Option<Point>>,
    moved: &watch::Sender<Option<(String, Point)>>,
    dragging: &Cell<bool>,
    kind: CGEventType,
    event: &CGEvent,
) -> CallbackResult {
    let CGPoint { x, y } = event.location();
    let point = Point { x, y };
    match kind {
        // Area mode needs the pointer in the overlay for its selection and loupe, and the other modes only the aim.
        CGEventType::MouseMoved => {
            let stage = app.state::<Stage>();
            match stage.under(point) {
                Some((label, client)) if stage.is_area_mode(&label) => {
                    moved.send_replace(Some((label, client)));
                }
                _ => {
                    aim.send_replace(Some(point));
                }
            }
            CallbackResult::Keep
        }
        CGEventType::LeftMouseDragged | CGEventType::RightMouseDragged => {
            if let Some(target) = app.state::<Stage>().under(point) {
                dragging.set(true);
                moved.send_replace(Some(target));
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
            // A move still queued would reach the overlay after the press and drag a sliver.
            if matches!(
                kind,
                CGEventType::LeftMouseDown | CGEventType::RightMouseDown
            ) {
                moved.send_replace(None);
            }
            if let Some((label, Point { x, y })) = app.state::<Stage>().under(point) {
                if matches!(kind, CGEventType::LeftMouseUp | CGEventType::RightMouseUp) {
                    moved.send_replace(None);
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
        match hit(&self.system, point) {
            Ok(node) => match pid_of(&node) {
                Some(pid) if pid != self.pid => {
                    self.expose(&application(pid), pid, Some(&node));
                    Some(node)
                }
                _ => self.at_owner(point),
            },
            Err(CANNOT_COMPLETE) => None,
            Err(_) => self.at_owner(point),
        }
    }

    fn parent(&self, node: &Element) -> Option<Element> {
        let parent = self.attribute(node, "AXParent")?.downcast::<Element>()?;
        let role = self.text(&parent, "AXRole");
        self.record_role(&parent, &role);
        match role.as_str() {
            "AXApplication" => None,
            _ => Some(parent),
        }
    }

    // Lists and tables report only their rows on screen there, which spares reading thousands of rows.
    fn children(&self, node: &Element) -> Vec<Element> {
        self.children_raw(node).unwrap_or_default()
    }

    // The part of the node on screen, cut by its own visible frame and the scroll areas and window it sits in.
    fn bounds(&self, node: &Element) -> Bounds {
        let [position, size, visible, role, parent] = self.read(
            node,
            [
                "AXPosition",
                "AXSize",
                "AXVisibleFrame",
                "AXRole",
                "AXParent",
            ],
        );
        let role = text_of(role);
        self.record_role(node, &role);
        let Some(frame) = rect_of(position.as_ref(), size.as_ref()).filter(Frame::rendered) else {
            return Bounds::Empty;
        };
        let visible = visible
            .and_then(|visible| decode::<CGRect>(&visible, CG_RECT))
            .map(frame_of);
        let Some(frame) = apply_visible(frame, visible) else {
            return Bounds::Clipped;
        };
        match (is_surface(&role), element_of(parent)) {
            (false, Some(parent)) => match self.clip_bounds(&parent, 0).apply(frame) {
                Some(clipped) => Bounds::Visible(clipped),
                None => Bounds::Clipped,
            },
            _ => Bounds::Visible(frame),
        }
    }

    fn frame(&self, node: &Element) -> Option<Frame> {
        match self.bounds(node) {
            Bounds::Visible(frame) => Some(frame),
            Bounds::Empty | Bounds::Clipped => None,
        }
    }

    fn label(&self, node: &Element) -> String {
        self.read(node, ["AXRoleDescription", "AXTitle", "AXDescription"])
            .into_iter()
            .map(text_of)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_table_is_bijective() {
        let codes: HashSet<_> = LAYOUT_KEYS.iter().map(|&(code, _, _)| code).collect();
        let keycodes: HashSet<_> = LAYOUT_KEYS.iter().map(|&(_, kc, _)| kc).collect();
        let chars: HashSet<_> = LAYOUT_KEYS.iter().map(|&(_, _, ch)| ch).collect();
        assert_eq!(codes.len(), LAYOUT_KEYS.len());
        assert_eq!(keycodes.len(), LAYOUT_KEYS.len());
        assert_eq!(chars.len(), LAYOUT_KEYS.len());
    }

    #[test]
    fn non_layout_keys_pass_through() {
        assert_eq!(physical_for_layout(Code::Space), Code::Space);
        assert_eq!(logical_for_layout(Code::F5), Code::F5);
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Frame {
        Frame {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn clip_narrows_to_each_rectangle() {
        let window = rect(0., 0., 800., 600.);
        let scroll = rect(100., 100., 400., 300.);
        assert_eq!(Clip::Unbounded.intersect(window), Clip::Bounds(window));
        assert_eq!(Clip::Bounds(window).intersect(scroll), Clip::Bounds(scroll));
        assert_eq!(
            Clip::Bounds(scroll).intersect(rect(450., 0., 200., 200.)),
            Clip::Bounds(rect(450., 100., 50., 100.))
        );
        assert_eq!(
            Clip::Bounds(scroll).intersect(rect(900., 900., 10., 10.)),
            Clip::Empty
        );
        assert_eq!(Clip::Empty.intersect(window), Clip::Empty);
    }

    #[test]
    fn clip_ignores_rectangles_with_no_area() {
        let window = rect(0., 0., 800., 600.);
        assert_eq!(
            Clip::Unbounded.intersect(rect(10., 10., 0., 0.)),
            Clip::Unbounded
        );
        assert_eq!(
            Clip::Bounds(window).intersect(rect(10., 10., 0., 50.)),
            Clip::Bounds(window)
        );
    }

    #[test]
    fn clip_applies_to_frames() {
        let frame = rect(50., 50., 100., 100.);
        assert_eq!(Clip::Unbounded.apply(frame), Some(frame));
        assert_eq!(Clip::Empty.apply(frame), None);
        assert_eq!(
            Clip::Bounds(rect(0., 0., 800., 600.)).apply(frame),
            Some(frame)
        );
    }

    #[test]
    fn clip_cuts_a_row_scrolled_partly_out() {
        let scroll = Clip::Bounds(rect(0., 100., 400., 300.));
        assert_eq!(
            scroll.apply(rect(0., 80., 400., 40.)),
            Some(rect(0., 100., 400., 20.))
        );
    }

    #[test]
    fn clip_drops_a_row_scrolled_fully_out() {
        let scroll = Clip::Bounds(rect(0., 100., 400., 300.));
        assert_eq!(scroll.apply(rect(0., 20., 400., 40.)), None);
        assert_eq!(scroll.apply(rect(0., 400., 400., 40.)), None);
    }

    #[test]
    fn visible_frame_cuts_or_skips_zero_area() {
        let frame = rect(0., 80., 400., 40.);
        assert_eq!(apply_visible(frame, None), Some(frame));
        assert_eq!(
            apply_visible(frame, Some(rect(0., 0., 0., 0.))),
            Some(frame)
        );
        assert_eq!(
            apply_visible(frame, Some(rect(0., 100., 400., 300.))),
            Some(rect(0., 100., 400., 20.))
        );
        assert_eq!(apply_visible(frame, Some(rect(0., 200., 400., 300.))), None);
    }

    #[test]
    fn visible_children_targets_virtualized_containers() {
        for role in [
            "AXTable",
            "AXOutline",
            "AXList",
            "AXBrowser",
            "AXGrid",
            "AXScrollArea",
            "AXWebArea",
            "AXLayoutArea",
        ] {
            assert!(supports_visible_children(role), "{role}");
        }
        for role in ["AXWindow", "AXGroup", "AXButton", "AXRow", "AXToolbar", ""] {
            assert!(!supports_visible_children(role), "{role}");
        }
    }

    #[test]
    fn surfaces_float_over_their_owner() {
        for role in [
            "AXWindow",
            "AXApplication",
            "AXMenu",
            "AXPopover",
            "AXSheet",
            "AXHelpTag",
        ] {
            assert!(is_surface(role), "{role}");
        }
        for role in ["AXScrollArea", "AXGroup", "AXButton", "AXWebArea", ""] {
            assert!(!is_surface(role), "{role}");
        }
    }

    #[test]
    fn appkit_frame_flips_y_from_primary_display_bottom_left() {
        use tauri::{PhysicalPosition, PhysicalSize};

        let primary = Screen {
            origin: PhysicalPosition::new(0, 0),
            size: PhysicalSize::new(3024, 1964),
            scale: 2.0,
        };
        assert_eq!(
            appkit_frame(&primary, 982.0),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1512.0, 982.0))
        );

        let above = Screen {
            origin: PhysicalPosition::new(0, -1080),
            size: PhysicalSize::new(1920, 1080),
            scale: 1.0,
        };
        assert_eq!(
            appkit_frame(&above, 982.0),
            NSRect::new(NSPoint::new(0.0, 982.0), NSSize::new(1920.0, 1080.0))
        );

        let below = Screen {
            origin: PhysicalPosition::new(0, 982),
            size: PhysicalSize::new(1920, 1080),
            scale: 1.0,
        };
        assert_eq!(
            appkit_frame(&below, 982.0),
            NSRect::new(NSPoint::new(0.0, -1080.0), NSSize::new(1920.0, 1080.0))
        );

        let toast = Screen {
            origin: PhysicalPosition::new(2248, 1636),
            size: PhysicalSize::new(736, 288),
            scale: 2.0,
        };
        assert_eq!(
            appkit_frame(&toast, 982.0),
            NSRect::new(NSPoint::new(1124.0, 20.0), NSSize::new(368.0, 144.0))
        );
    }

    #[test]
    fn active_layout_round_trips_letters() {
        if MainThreadMarker::new().is_none() {
            return;
        }
        for &(code, _, ch) in &LAYOUT_KEYS {
            if ch.is_ascii_lowercase() {
                assert_eq!(logical_for_layout(physical_for_layout(code)), code);
            }
        }
    }

    #[test]
    fn swallowed_keys_passes_pre_session_keyup_and_drops_in_session_keys() {
        let swallowed = SwallowedKeys::default();
        // A shortcut key already held before the tap starts must pass its release through to Carbon.
        assert_eq!(
            swallowed.decide(CGEventType::KeyUp, 0x13, false),
            KeyDisposition::Pass
        );
        // Holding that pre-session key into autorepeat drops repeats without claiming its release.
        assert_eq!(
            swallowed.decide(CGEventType::KeyDown, 0x01, true),
            KeyDisposition::Drop
        );
        assert_eq!(
            swallowed.decide(CGEventType::KeyUp, 0x01, false),
            KeyDisposition::Pass
        );
        // A fresh key pressed during the session is forwarded and swallowed on down, repeat, and up.
        assert_eq!(
            swallowed.decide(CGEventType::KeyDown, KeyCode::UP_ARROW, false),
            KeyDisposition::Forward
        );
        assert_eq!(
            swallowed.decide(CGEventType::KeyDown, KeyCode::UP_ARROW, true),
            KeyDisposition::Forward
        );
        assert_eq!(
            swallowed.decide(CGEventType::KeyUp, KeyCode::UP_ARROW, false),
            KeyDisposition::Forward
        );
        // A stray second release after the key is no longer tracked passes through.
        assert_eq!(
            swallowed.decide(CGEventType::KeyUp, KeyCode::UP_ARROW, false),
            KeyDisposition::Pass
        );
        // Modifier changes always pass through.
        assert_eq!(
            swallowed.decide(CGEventType::FlagsChanged, KeyCode::SHIFT, false),
            KeyDisposition::Pass
        );
    }

    #[test]
    fn debounce_coalesces_burst_into_single_run() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        tauri::async_runtime::block_on(async {
            let (tx, rx) = watch::channel(0u64);
            let runs = Arc::new(AtomicUsize::new(0));
            let runs_ref = Arc::clone(&runs);
            let task =
                tauri::async_runtime::spawn(debounce(rx, Duration::from_millis(30), move || {
                    let runs = Arc::clone(&runs_ref);
                    async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                    }
                }));

            // Rapid burst within the debounce window should coalesce into one run.
            for _ in 0..10 {
                tx.send_modify(|count| *count = count.wrapping_add(1));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(70)).await;
            assert_eq!(runs.load(Ordering::SeqCst), 1);

            // A subsequent quiet notification triggers another run.
            tx.send_modify(|count| *count = count.wrapping_add(1));
            tokio::time::sleep(Duration::from_millis(70)).await;
            assert_eq!(runs.load(Ordering::SeqCst), 2);

            drop(tx);
            task.await.unwrap();
        });
    }
}
