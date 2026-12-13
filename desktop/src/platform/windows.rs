use crate::capture::{CaptureRequest, CapturedImage, DisplaySlice};
use crate::picker::Source;
use crate::platform::Key;
use crate::tree::{Frame, Point, Tree};
use std::cell::{Cell, RefCell};
use tauri::{AppHandle, Emitter, WebviewWindow};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTreeWalker,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_DOWN, VK_ESCAPE, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT,
    VK_LWIN, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GW_HWNDNEXT, GetTopWindow, GetWindow, GetWindowRect, GetWindowThreadProcessId,
    HC_ACTION, HHOOK, IsWindowVisible, KBDLLHOOKSTRUCT, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

// A low-level hook runs on the thread that installed it, the main thread, and as a plain function reaches the overlay only through a static.
thread_local! {
    static HOOK: Cell<Option<HHOOK>> = const { Cell::new(None) };
    static KEYS: RefCell<Option<WebviewWindow>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub struct Node {
    element: IUIAutomationElement,
    automation: IUIAutomation,
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        unsafe {
            self.automation
                .CompareElements(&self.element, &other.element)
        }
        .is_ok_and(|same| same.as_bool())
    }
}

pub struct Accessibility {
    automation: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    pid: u32,
}

impl Accessibility {
    pub fn connect() -> anyhow::Result<Self> {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)? };
        let walker = unsafe { automation.ControlViewWalker()? };
        Ok(Self {
            automation,
            walker,
            pid: std::process::id(),
        })
    }

    fn node(&self, element: IUIAutomationElement) -> Node {
        Node {
            element,
            automation: self.automation.clone(),
        }
    }

    fn foreign(&self, window: HWND, point: Point) -> bool {
        let mut pid = 0;
        let mut rect = RECT::default();
        let mut cloaked = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut pid));
            let _ = GetWindowRect(window, &mut rect);
            let _ = DwmGetWindowAttribute(
                window,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            );
        }
        unsafe { IsWindowVisible(window) }.as_bool()
            && cloaked == 0
            && pid != self.pid
            && frame_of(rect).contains(point)
    }

    fn window_at(&self, point: Point) -> Option<HWND> {
        std::iter::successors(unsafe { GetTopWindow(None) }.ok(), |window| unsafe {
            GetWindow(*window, GW_HWNDNEXT).ok()
        })
        .find(|window| self.foreign(*window, point))
    }

    fn deepest(&self, node: Node, point: Point) -> Node {
        let inside = self
            .children(&node)
            .into_iter()
            .rev()
            .find(|child| self.frame(child).is_some_and(|frame| frame.contains(point)));
        match inside {
            Some(child) => self.deepest(child, point),
            None => node,
        }
    }

    pub fn source(&self, node: &Node) -> Source {
        Source {
            app: unsafe { node.element.CurrentProcessId() }
                .ok()
                .and_then(|pid| u32::try_from(pid).ok())
                .and_then(process_name)
                .unwrap_or_default(),
            title: unsafe { self.window(node).element.CurrentName() }
                .ok()
                .map(|name| name.to_string())
                .unwrap_or_default(),
        }
    }

    pub fn release(&self) {}

    pub fn clear_cache(&self) {}

    pub fn prepare(&self) -> bool {
        false
    }

    pub fn take_newly_exposed(&self) -> bool {
        false
    }

    pub fn capture(
        &self,
        CaptureRequest { frame, .. }: CaptureRequest,
    ) -> anyhow::Result<CapturedImage> {
        crate::platform::xcap_capture(frame)
    }

    pub fn capture_displays(&self) -> anyhow::Result<Vec<DisplaySlice>> {
        crate::platform::xcap_capture_displays()
    }

    pub fn window_id(&self, _: &Node) -> Option<u32> {
        None
    }
}

// Clicks and hover reach a window that never activates, so the app the user is in stays active.
pub fn overlay(window: &WebviewWindow) -> tauri::Result<()> {
    window.set_focusable(false)
}

pub fn focus(window: &WebviewWindow) -> tauri::Result<()> {
    let target = window.clone();
    window.run_on_main_thread(move || KEYS.set(Some(target)))
}

// A window that never activates gets no keys, so a low-level hook hands them to the overlay.
pub fn grab(app: &AppHandle, _warm_up: bool) -> tauri::Result<()> {
    app.run_on_main_thread(|| {
        HOOK.set(unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), None, 0) }.ok());
    })
}

pub fn ungrab(app: &AppHandle) -> tauri::Result<()> {
    app.run_on_main_thread(|| {
        KEYS.take();
        HOOK.take().into_iter().for_each(|hook| {
            unsafe { UnhookWindowsHookEx(hook) }.ok();
        });
    })
}

// The overlay acts on the arrows, Enter and Escape, so the app underneath never sees them. Shift and Control pass through, and reach the overlay only for its mode.
unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let forwarded = match u32::try_from(code) {
        Ok(HC_ACTION) => forward(wparam, unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) }),
        _ => None,
    };
    match forwarded {
        Some("Shift" | "Control") | None => unsafe { CallNextHookEx(None, code, wparam, lparam) },
        Some(_) => LRESULT(1),
    }
}

fn forward(
    wparam: WPARAM,
    &KBDLLHOOKSTRUCT {
        vkCode: virtual_key,
        ..
    }: &KBDLLHOOKSTRUCT,
) -> Option<&'static str> {
    let pressed = VIRTUAL_KEY(u16::try_from(virtual_key).ok()?);
    let (key, code) = named(pressed)?;
    let window = KEYS.with_borrow(Option::clone)?;
    let down = matches!(u32::try_from(wparam.0), Ok(WM_KEYDOWN | WM_SYSKEYDOWN));
    // The hook runs before the key's own state changes, so the pressed key counts as the event says.
    let held = |keys: [VIRTUAL_KEY; 2]| match keys.contains(&pressed) {
        true => down,
        false => keys
            .iter()
            .any(|key| unsafe { GetAsyncKeyState(key.0.into()) } < 0),
    };
    let kind = match down {
        true => "keydown",
        false => "keyup",
    };
    window
        .emit_to(
            window.label(),
            "key",
            Key {
                kind,
                key,
                code,
                shift_key: held([VK_LSHIFT, VK_RSHIFT]),
                ctrl_key: held([VK_LCONTROL, VK_RCONTROL]),
                alt_key: held([VK_LMENU, VK_RMENU]),
                meta_key: held([VK_LWIN, VK_RWIN]),
            },
        )
        .ok();
    Some(key)
}

fn named(key: VIRTUAL_KEY) -> Option<(&'static str, &'static str)> {
    match key {
        VK_UP => Some(("ArrowUp", "ArrowUp")),
        VK_DOWN => Some(("ArrowDown", "ArrowDown")),
        VK_LEFT => Some(("ArrowLeft", "ArrowLeft")),
        VK_RIGHT => Some(("ArrowRight", "ArrowRight")),
        VK_RETURN => Some(("Enter", "Enter")),
        VK_ESCAPE => Some(("Escape", "Escape")),
        VK_LSHIFT => Some(("Shift", "ShiftLeft")),
        VK_RSHIFT => Some(("Shift", "ShiftRight")),
        VK_LCONTROL => Some(("Control", "ControlLeft")),
        VK_RCONTROL => Some(("Control", "ControlRight")),
        _ => None,
    }
}

fn process_name(pid: u32) -> Option<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    let named = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(path.as_mut_ptr()),
            &mut length,
        )
    };
    unsafe { CloseHandle(process) }.ok();
    named.ok()?;
    std::path::Path::new(&String::from_utf16_lossy(&path[..length as usize]))
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
}

fn frame_of(
    RECT {
        left,
        top,
        right,
        bottom,
    }: RECT,
) -> Frame {
    Frame {
        x: left.into(),
        y: top.into(),
        width: (right - left).into(),
        height: (bottom - top).into(),
    }
}

impl Tree for Accessibility {
    type Node = Node;

    fn at(&self, point: Point) -> Option<Node> {
        let window = self.window_at(point)?;
        let root = unsafe { self.automation.ElementFromHandle(window) }.ok()?;
        Some(self.deepest(self.node(root), point))
    }

    fn parent(&self, node: &Node) -> Option<Node> {
        let parent = unsafe { self.walker.GetParentElement(&node.element) }.ok()?;
        let root = unsafe { self.automation.GetRootElement() }.ok()?;
        match unsafe { self.automation.CompareElements(&parent, &root) }
            .is_ok_and(|same| same.as_bool())
        {
            true => None,
            false => Some(self.node(parent)),
        }
    }

    fn children(&self, node: &Node) -> Vec<Node> {
        std::iter::successors(
            unsafe { self.walker.GetFirstChildElement(&node.element) }.ok(),
            |child| unsafe { self.walker.GetNextSiblingElement(child) }.ok(),
        )
        .map(|element| self.node(element))
        .collect()
    }

    fn frame(&self, node: &Node) -> Option<Frame> {
        unsafe { node.element.CurrentBoundingRectangle() }
            .ok()
            .map(frame_of)
    }

    fn label(&self, node: &Node) -> String {
        let read = |text: windows::core::Result<windows::core::BSTR>| {
            text.map(|text| text.to_string()).unwrap_or_default()
        };
        [
            read(unsafe { node.element.CurrentLocalizedControlType() }),
            read(unsafe { node.element.CurrentName() }),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
    }
}
