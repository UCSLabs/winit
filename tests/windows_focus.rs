//! A window shown by a thread that isn't in the foreground gets the keyboard focus of its thread.
//!
//! Runs in a window station of its own, so that no window reaches the desktop in use and the thread
//! is never in the foreground. In a test binary of its own, because the station is the process's.
#![cfg(all(target_os = "windows", feature = "rwh_06"))]

use std::fmt::Debug;
use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GENERIC_ALL, HWND};
use windows_sys::Win32::System::StationsAndDesktops::{
    CreateDesktopW, CreateWindowStationW, GetThreadDesktop, SetProcessWindowStation,
    SetThreadDesktop,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetActiveWindow, GetFocus, SetFocus, VK_RETURN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, IsIconic, PostMessageW, SendMessageW, WM_NCACTIVATE, WM_SYSCHAR, WS_CHILD,
    WS_VISIBLE,
};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::windows::EventLoopBuilderExtWindows;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

const WINSTA_ALL_ACCESS: u32 = 0x37f;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn leave_the_desktop() {
    unsafe {
        let station = CreateWindowStationW(ptr::null(), 0, WINSTA_ALL_ACCESS, ptr::null());
        assert!(station != 0 && SetProcessWindowStation(station) != 0);
        let name = wide("winit-focus");
        let desktop =
            CreateDesktopW(name.as_ptr(), ptr::null(), ptr::null(), 0, GENERIC_ALL, ptr::null());
        assert!(desktop != 0 && SetThreadDesktop(desktop) != 0);
        assert_eq!(GetThreadDesktop(GetCurrentThreadId()), desktop);
    }
}

fn hwnd(window: &Window) -> HWND {
    match window.window_handle().unwrap().as_raw() {
        RawWindowHandle::Win32(handle) => handle.hwnd.get(),
        other => panic!("not a Win32 window: {other:?}"),
    }
}

/// A control inside `parent`, as a program with native controls has.
fn child_of(parent: HWND) -> HWND {
    let class = wide("STATIC");
    let style = WS_CHILD | WS_VISIBLE;
    let child = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            ptr::null(),
            style,
            0,
            0,
            9,
            9,
            parent,
            0,
            0,
            ptr::null(),
        )
    };
    assert_ne!(child, 0);
    child
}

/// The thread's active window and its focus.
fn state() -> (HWND, HWND) {
    unsafe { (GetActiveWindow(), GetFocus()) }
}

/// What the system tells the active window when its program is brought to the foreground.
fn brought_to_the_foreground(window: &Window) {
    unsafe { SendMessageW(hwnd(window), WM_NCACTIVATE, 1, 0) };
}

#[derive(Default)]
struct App {
    windows: Option<Windows>,
    focused: Vec<(WindowId, bool)>,
    /// What is wrong. Told once the loop has ended, as a panic inside it can hang.
    wrong: Vec<String>,
}

/// Kept until the loop has ended, so that none is destroyed while it runs.
struct Windows {
    minimized: Window,
    plain: Window,
    maximized: Window,
    behind: Window,
    deadline: Instant,
}

impl App {
    fn check<T: PartialEq + Debug>(&mut self, what: &str, found: T, expected: T) {
        if found != expected {
            self.wrong.push(format!("{what}: {found:?}, not {expected:?}"));
        }
    }

    fn focused(&self, id: WindowId) -> Vec<bool> {
        self.focused.iter().filter(|(of, _)| *of == id).map(|(_, focused)| *focused).collect()
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let hidden = || {
            let attributes = Window::default_attributes().with_visible(false);
            event_loop.create_window(attributes).unwrap()
        };

        // A minimized window shows no focus, and is given none.
        let minimized = hidden();
        minimized.set_minimized(true);
        minimized.set_visible(true);
        self.check("minimized while hidden, then shown", state(), (hwnd(&minimized), 0));

        let plain = hidden();
        plain.set_visible(true);
        let expected = (hwnd(&plain), hwnd(&plain));
        self.check("created hidden, then shown", state(), expected);
        brought_to_the_foreground(&plain);
        plain.set_visible(false);
        plain.set_visible(true);
        self.check("hidden and shown again", state(), expected);

        // A focus that something else of the thread has is left where it is.
        plain.set_visible(false);
        let child = child_of(hwnd(&plain));
        unsafe { SetFocus(child) };
        let expected = (hwnd(&plain), child);
        self.check("the focus put in a child of the hidden window", state(), expected);
        plain.set_visible(true);
        self.check("shown while its child has the focus", state(), expected);

        let maximized = hidden();
        maximized.set_maximized(true);
        maximized.set_visible(true);
        let expected = (hwnd(&maximized), hwnd(&maximized));
        self.check("maximized while hidden, then shown", state(), expected);

        // One that is shown without being activated takes nothing from it.
        let attributes = Window::default_attributes().with_visible(false).with_active(false);
        let behind = event_loop.create_window(attributes).unwrap();
        behind.set_visible(true);
        self.check("another shown without being activated", state(), expected);
        brought_to_the_foreground(&maximized);

        // Enter restores a minimized window, also where it comes as a WM_SYSCHAR without Alt.
        maximized.set_minimized(true);
        self.check("minimized", unsafe { IsIconic(hwnd(&maximized)) } != 0, true);
        unsafe { PostMessageW(hwnd(&maximized), WM_SYSCHAR, usize::from(VK_RETURN), 1) };

        let deadline = Instant::now() + Duration::from_secs(10);
        self.windows = Some(Windows { minimized, plain, maximized, behind, deadline });
        event_loop.set_control_flow(ControlFlow::Poll);
    }

    fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let WindowEvent::Focused(focused) = event {
            self.focused.push((id, focused));
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(windows) = &self.windows else { return };
        let minimized = unsafe { IsIconic(hwnd(&windows.maximized)) } != 0;
        if !minimized || Instant::now() > windows.deadline {
            self.check("minimized after Enter", minimized, false);
            event_loop.exit();
        }
    }
}

#[test]
fn a_window_shown_in_the_background_gets_the_focus_of_its_thread() {
    leave_the_desktop();
    let event_loop = EventLoop::builder().with_any_thread(true).build().unwrap();
    let mut app = App::default();
    event_loop.run_app(&mut app).unwrap();

    let windows = app.windows.take().expect("resumed");
    app.check("focus of the minimized", app.focused(windows.minimized.id()), vec![]);
    // Told only once the program is in the foreground, and then for each time it was shown.
    let shown_twice = vec![true, false, true, false];
    app.check("focus of the first", app.focused(windows.plain.id()), shown_twice);
    app.check("focus of the maximized", app.focused(windows.maximized.id()), vec![true, false]);
    app.check("focus of the one behind", app.focused(windows.behind.id()), vec![]);
    assert!(app.wrong.is_empty(), "{:#?}", app.wrong);
}
