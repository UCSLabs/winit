//! A window shown by a thread that isn't in the foreground gets the keyboard focus of its thread.
//!
//! Runs in a window station of its own, so that no window reaches the desktop in use and the thread
//! is never in the foreground. In a test binary of its own, because the station is the process's.
#![cfg(all(target_os = "windows", feature = "rwh_06"))]

use std::ptr;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetFocus};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::windows::EventLoopBuilderExtWindows;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

#[link(name = "user32")]
extern "system" {
    fn CreateWindowStationW(name: *const u16, flags: u32, access: u32, sa: *const u8) -> isize;
    fn SetProcessWindowStation(station: isize) -> i32;
    fn CreateDesktopW(
        name: *const u16,
        device: *const u16,
        mode: *const u8,
        flags: u32,
        access: u32,
        sa: *const u8,
    ) -> isize;
    fn SetThreadDesktop(desktop: isize) -> i32;
    fn GetThreadDesktop(thread: u32) -> isize;
}

const WINSTA_ALL_ACCESS: u32 = 0x37f;
const GENERIC_ALL: u32 = 0x1000_0000;

fn leave_the_desktop() {
    let name: Vec<u16> = "winit-focus".encode_utf16().chain([0]).collect();
    unsafe {
        let station = CreateWindowStationW(ptr::null(), 0, WINSTA_ALL_ACCESS, ptr::null());
        assert!(station != 0 && SetProcessWindowStation(station) != 0);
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

/// The thread's active window and its focus.
fn state() -> (HWND, HWND) {
    unsafe { (GetActiveWindow(), GetFocus()) }
}

#[derive(Default)]
struct App {
    checked: bool,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let hidden = || {
            let attributes = Window::default_attributes().with_visible(false);
            event_loop.create_window(attributes).unwrap()
        };

        let plain = hidden();
        plain.set_visible(true);
        let expected = (hwnd(&plain), hwnd(&plain));
        assert_eq!(state(), expected, "created hidden, then shown");
        plain.set_visible(false);
        plain.set_visible(true);
        assert_eq!(state(), expected, "hidden and shown again");
        drop(plain);

        let maximized = hidden();
        maximized.set_maximized(true);
        maximized.set_visible(true);
        let expected = (hwnd(&maximized), hwnd(&maximized));
        assert_eq!(state(), expected, "maximized while hidden, then shown");

        // One that is shown without being activated takes nothing from it.
        let attributes = Window::default_attributes().with_visible(false).with_active(false);
        let behind = event_loop.create_window(attributes).unwrap();
        behind.set_visible(true);
        assert_eq!(state(), expected, "another shown without being activated");

        self.checked = true;
        event_loop.exit();
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

#[test]
fn a_window_shown_in_the_background_gets_the_focus_of_its_thread() {
    leave_the_desktop();
    let event_loop = EventLoop::builder().with_any_thread(true).build().unwrap();
    let mut app = App::default();
    event_loop.run_app(&mut app).unwrap();
    assert!(app.checked);
}
