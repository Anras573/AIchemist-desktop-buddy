//! Hiding the buddy while an app is fullscreen
//! (`system.hideInFullscreen`, off by default).
//!
//! "Fullscreen" means: the frontmost ordinary window on the buddy's monitor
//! covers the whole monitor. A maximized window with a title bar does not
//! count, and neither does a fullscreen window on another monitor.
//!
//! Reminders break through: while a bubble is up (or the upcoming popover is
//! open, which the user asked for) the buddy is shown on top of the
//! fullscreen app, and hides again when it closes. Only the window is ever
//! hidden; reminders, the queue and the chime are unaffected.
//!
//! Neither OS reports this reliably for other processes' windows, so a
//! background thread checks on a timer. It runs only while the setting is on;
//! otherwise it sleeps until woken.
//!
//! - **Windows**: walks the top-level windows in z-order.
//! - **macOS**: `CGWindowListCopyWindowInfo` (window bounds need no Screen
//!   Recording permission), for borderless fullscreen apps and games. Native
//!   fullscreen Spaces do not show the buddy anyway, so for a reminder to
//!   break through there it gets `FullScreenAuxiliary` while the bubble is up.
//! - **Linux**: not supported; the setting does nothing.
//!
//! The window is hidden and shown with native calls: Tauri's `show()` would
//! activate it and take focus from the fullscreen app.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use tauri::{AppHandle, Manager, Runtime};

use crate::reminders::Reminders;
use crate::BUDDY_WINDOW_LABEL;

/// How often to check while the setting is on. macOS has to fetch the whole
/// window list, so it checks less often.
const POLL: Duration = Duration::from_millis(if cfg!(target_os = "macos") {
    2000
} else {
    1000
});

/// Managed state.
struct Fullscreen {
    enabled: AtomicBool,
    /// The [`Mode`] last applied. Only the main thread writes it.
    mode: AtomicU8,
    wake: Sender<()>,
}

/// Starts the watcher and follows the setting. Call once during setup, after
/// the settings service and the buddy window.
pub fn init<R: Runtime>(app: &AppHandle<R>) {
    let (wake, woken) = mpsc::channel();
    app.manage(Fullscreen {
        enabled: AtomicBool::new(
            crate::settings_service::current(app)
                .system
                .hide_in_fullscreen,
        ),
        mode: AtomicU8::new(Mode::Normal as u8),
        wake,
    });

    let handle = app.clone();
    crate::settings_service::on_settings_changed(app, move |old, new| {
        let enabled = new.system.hide_in_fullscreen;
        if old.system.hide_in_fullscreen == enabled {
            return;
        }
        if let Some(state) = handle.try_state::<Fullscreen>() {
            state.enabled.store(enabled, Ordering::SeqCst);
        }
        refresh(&handle);
    });

    let handle = app.clone();
    let spawned = std::thread::Builder::new()
        .name("fullscreen-watch".into())
        .spawn(move || watch(&handle, &woken));
    if let Err(e) = spawned {
        log::warn!("cannot watch for fullscreen apps: {e}");
    }
}

/// Re-checks now (the setting, popover or bubble changed). Safe from any
/// thread.
pub fn refresh<R: Runtime>(app: &AppHandle<R>) {
    if let Some(state) = app.try_state::<Fullscreen>() {
        let _ = state.wake.send(());
    }
}

fn watch<R: Runtime>(app: &AppHandle<R>, woken: &Receiver<()>) {
    loop {
        let enabled = app
            .try_state::<Fullscreen>()
            .is_some_and(|s| s.enabled.load(Ordering::SeqCst));
        // Asked here, not on the main thread, which must not wait for the
        // scheduler's lock.
        let bubble = enabled
            && app
                .try_state::<Reminders>()
                .is_some_and(|r| r.current_bubble().is_some());
        let handle = app.clone();
        // Window calls belong on the main thread.
        if app
            .run_on_main_thread(move || update(&handle, bubble))
            .is_err()
        {
            return;
        }
        let alive = if enabled {
            !matches!(
                woken.recv_timeout(POLL),
                Err(RecvTimeoutError::Disconnected)
            )
        } else {
            woken.recv().is_ok()
        };
        if !alive {
            return;
        }
    }
}

/// What the buddy window should be doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// As without this feature.
    Normal,
    /// Hidden because of a fullscreen app.
    Hidden,
    /// Shown over everything, fullscreen apps included: it has something to
    /// say.
    BreakThrough,
}

/// `fullscreen` is only asked when the answer can matter.
fn mode(enabled: bool, wanted: bool, fullscreen: impl FnOnce() -> bool) -> Mode {
    if !enabled {
        Mode::Normal
    } else if wanted {
        Mode::BreakThrough
    } else if fullscreen() {
        Mode::Hidden
    } else {
        Mode::Normal
    }
}

/// Brings the buddy window in line with the current situation.
fn update<R: Runtime>(app: &AppHandle<R>, bubble: bool) {
    let Some(state) = app.try_state::<Fullscreen>() else {
        return;
    };
    let Some(window) = app.get_webview_window(BUDDY_WINDOW_LABEL) else {
        return;
    };
    let previous = state.mode.load(Ordering::SeqCst);
    let next = mode(
        state.enabled.load(Ordering::SeqCst),
        bubble || crate::popover_window::is_open(app),
        || platform::is_fullscreen(&window),
    );
    let entering = previous != next as u8;
    let applied = match next {
        // Repeated on every check, in case something else showed the window
        // or a fullscreen app put itself on top of it.
        Mode::Hidden => platform::hide(&window),
        Mode::BreakThrough => platform::show_over(&window, entering),
        Mode::Normal => !entering || platform::restore(&window),
    };
    if applied {
        state.mode.store(next as u8, Ordering::SeqCst);
    }
}

/// A screen rectangle, in whatever units the platform reports windows in.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq)]
struct Bounds {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
impl Bounds {
    fn covers(&self, other: &Bounds) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }

    fn intersects(&self, other: &Bounds) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }
}

/// One other-process window, front to back.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
struct Candidate {
    bounds: Bounds,
    /// Stays above ordinary windows.
    topmost: bool,
    /// Maximized with a title bar: fills the monitor when the taskbar
    /// auto-hides, but is not fullscreen.
    maximized: bool,
}

/// What `candidate` says about `monitor`: `Some(answer)` settles it, `None`
/// means look at the window behind.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn verdict(candidate: &Candidate, monitor: &Bounds) -> Option<bool> {
    if !candidate.bounds.intersects(monitor) {
        None
    } else if candidate.bounds.covers(monitor) && !candidate.maximized {
        Some(true)
    } else if candidate.topmost {
        None // A small always-on-top widget says nothing about what is behind.
    } else {
        Some(false)
    }
}

#[cfg(windows)]
mod platform {
    use tauri::{Runtime, WebviewWindow};
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
        IsIconic, IsWindowVisible, IsZoomed, SetWindowPos, ShowWindow, GWL_EXSTYLE, GWL_STYLE,
        HWND_TOPMOST, SHOW_WINDOW_CMD, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SW_HIDE, SW_SHOWNA, WS_CAPTION, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
    };

    use super::{verdict, Bounds, Candidate};

    /// Desktop and taskbar windows: the desktop covers every monitor.
    const SHELL_CLASSES: [&str; 4] = [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
    ];

    struct Search {
        monitor: Bounds,
        fullscreen: bool,
    }

    fn bounds(r: RECT) -> Bounds {
        Bounds {
            left: f64::from(r.left),
            top: f64::from(r.top),
            right: f64::from(r.right),
            bottom: f64::from(r.bottom),
        }
    }

    pub fn is_fullscreen<R: Runtime>(window: &WebviewWindow<R>) -> bool {
        let Ok(hwnd) = window.hwnd() else {
            return false;
        };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: a valid HWND of this process and a correctly sized struct.
        let found = unsafe {
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            GetMonitorInfoW(monitor, &mut info).as_bool()
        };
        if !found {
            return false;
        }
        let mut search = Search {
            monitor: bounds(info.rcMonitor),
            fullscreen: false,
        };
        // SAFETY: `search` outlives the call, which runs the callback
        // synchronously. The error when the callback stops early is expected.
        let _ = unsafe { EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize)) };
        search.fullscreen
    }

    /// Called for each top-level window, front to back.
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the `Search` passed to `EnumWindows` above.
        let search = unsafe { &mut *(data.0 as *mut Search) };
        match candidate(hwnd).and_then(|c| verdict(&c, &search.monitor)) {
            Some(answer) => {
                search.fullscreen = answer;
                false.into()
            }
            None => true.into(),
        }
    }

    /// `hwnd` as a candidate, or `None` if it is not an app window the user
    /// sees: hidden, minimized, on another virtual desktop, an overlay, part
    /// of the shell or our own.
    fn candidate(hwnd: HWND) -> Option<Candidate> {
        // SAFETY: read-only queries; a window that vanishes meanwhile makes
        // them fail, which skips it.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return None;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == GetCurrentProcessId() {
                return None;
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let overlay = WS_EX_TRANSPARENT.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0;
            if ex & overlay != 0 {
                return None;
            }
            // Cloaked: "visible" but not shown (other virtual desktop,
            // suspended Store apps).
            let mut cloaked = 0u32;
            let queried = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            if queried.is_ok() && cloaked != 0 {
                return None;
            }
            let mut class = [0u16; 64];
            let len = GetClassNameW(hwnd, &mut class).max(0) as usize;
            let class = String::from_utf16_lossy(&class[..len]);
            if SHELL_CLASSES.contains(&class.as_str()) {
                return None;
            }
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect).ok()?;
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            Some(Candidate {
                bounds: bounds(rect),
                topmost: ex & WS_EX_TOPMOST.0 != 0,
                maximized: IsZoomed(hwnd).as_bool() && style & WS_CAPTION.0 == WS_CAPTION.0,
            })
        }
    }

    fn show_window<R: Runtime>(window: &WebviewWindow<R>, command: SHOW_WINDOW_CMD) -> bool {
        let Ok(hwnd) = window.hwnd() else {
            return false;
        };
        // SAFETY: a valid HWND owned by this thread.
        let _ = unsafe { ShowWindow(hwnd, command) };
        true
    }

    pub fn hide<R: Runtime>(window: &WebviewWindow<R>) -> bool {
        show_window(window, SW_HIDE)
    }

    /// `SW_SHOWNA` shows without activating.
    pub fn restore<R: Runtime>(window: &WebviewWindow<R>) -> bool {
        show_window(window, SW_SHOWNA)
    }

    /// Shows the window at the front of the topmost windows, without
    /// activating it. Exclusive-fullscreen games still draw over it.
    pub fn show_over<R: Runtime>(window: &WebviewWindow<R>, _entering: bool) -> bool {
        let Ok(hwnd) = window.hwnd() else {
            return false;
        };
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
        // SAFETY: a valid HWND owned by this thread.
        unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) }.is_ok()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior};
    use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};
    use tauri::{Runtime, WebviewWindow};

    use super::{verdict, Bounds, Candidate};

    /// `kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements`.
    const ON_SCREEN_APP_WINDOWS: u32 = (1 << 0) | (1 << 4);

    type Info = NSDictionary<NSString, AnyObject>;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        /// Returns a `CFArray` of `CFDictionary`, front to back, which are
        /// toll-free bridged to the Foundation types. The caller owns it.
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *mut NSArray<Info>;
    }

    fn value(info: &Info, key: &str) -> Option<Retained<AnyObject>> {
        info.objectForKey(&NSString::from_str(key))
    }

    fn number(info: &Info, key: &str) -> Option<f64> {
        let number = value(info, key)?.downcast::<NSNumber>().ok()?;
        Some(number.doubleValue())
    }

    fn bounds(info: &Info) -> Option<Bounds> {
        let dict = value(info, "kCGWindowBounds")?
            .downcast::<NSDictionary>()
            .ok()?;
        // SAFETY: a CGRect dictionary representation has string keys.
        let dict: Retained<Info> = unsafe { Retained::cast_unchecked(dict) };
        let (left, top) = (number(&dict, "X")?, number(&dict, "Y")?);
        Some(Bounds {
            left,
            top,
            right: left + number(&dict, "Width")?,
            bottom: top + number(&dict, "Height")?,
        })
    }

    /// The buddy's monitor in global points, origin top left (as window
    /// bounds are). Found from the window's position, which a hidden window
    /// keeps.
    fn monitor_bounds<R: Runtime>(window: &WebviewWindow<R>) -> Option<Bounds> {
        let scale = window.scale_factor().ok()?;
        let pos = window.outer_position().ok()?.to_logical::<f64>(scale);
        let size = window.outer_size().ok()?.to_logical::<f64>(scale);
        let (x, y) = (pos.x + size.width / 2.0, pos.y + size.height / 2.0);
        window.available_monitors().ok()?.iter().find_map(|m| {
            let origin = m.position().to_logical::<f64>(m.scale_factor());
            let size = m.size().to_logical::<f64>(m.scale_factor());
            let b = Bounds {
                left: origin.x,
                top: origin.y,
                right: origin.x + size.width,
                bottom: origin.y + size.height,
            };
            (x >= b.left && x < b.right && y >= b.top && y < b.bottom).then_some(b)
        })
    }

    pub fn is_fullscreen<R: Runtime>(window: &WebviewWindow<R>) -> bool {
        let Some(monitor) = monitor_bounds(window) else {
            return false;
        };
        // SAFETY: no preconditions; 0 is `kCGNullWindowID`. The result is +1
        // (Copy rule), so `from_raw` takes over that reference.
        let list =
            unsafe { Retained::from_raw(CGWindowListCopyWindowInfo(ON_SCREEN_APP_WINDOWS, 0)) };
        let Some(list) = list else {
            return false;
        };
        let own_pid = f64::from(std::process::id());
        for i in 0..list.count() {
            let info = list.objectAtIndex(i);
            // Layer 0 holds ordinary app windows. Higher layers are menu bar,
            // Dock and overlays, some of them screen-sized.
            if number(&info, "kCGWindowLayer") != Some(0.0)
                || number(&info, "kCGWindowOwnerPID") == Some(own_pid)
                || number(&info, "kCGWindowAlpha") == Some(0.0)
            {
                continue;
            }
            let Some(bounds) = bounds(&info) else {
                continue;
            };
            let candidate = Candidate {
                bounds,
                topmost: false,
                // A zoomed window stops below the menu bar, so it never
                // covers the monitor.
                maximized: false,
            };
            if let Some(answer) = verdict(&candidate, &monitor) {
                return answer;
            }
        }
        false
    }

    fn ns_window<R: Runtime>(window: &WebviewWindow<R>) -> Option<&NSWindow> {
        let ptr = window.ns_window().ok()?;
        // SAFETY: the window's live NSWindow, used on the main thread.
        unsafe { ptr.cast::<NSWindow>().as_ref() }
    }

    /// Whether the window may appear in other apps' fullscreen Spaces.
    fn set_over_fullscreen(window: &NSWindow, over: bool) {
        let mut behavior = window.collectionBehavior();
        behavior.set(NSWindowCollectionBehavior::FullScreenAuxiliary, over);
        window.setCollectionBehavior(behavior);
    }

    pub fn hide<R: Runtime>(window: &WebviewWindow<R>) -> bool {
        let Some(window) = ns_window(window) else {
            return false;
        };
        set_over_fullscreen(window, false);
        window.orderOut(None);
        true
    }

    /// `orderFrontRegardless` shows without activating the app or making the
    /// window key.
    pub fn show_over<R: Runtime>(window: &WebviewWindow<R>, entering: bool) -> bool {
        let Some(window) = ns_window(window) else {
            return false;
        };
        if entering {
            set_over_fullscreen(window, true);
            // Ordering it in again is what moves it to the current Space. Not
            // done if it is already there, where it may have keyboard focus.
            if !window.isOnActiveSpace() {
                window.orderOut(None);
            }
        }
        window.orderFrontRegardless();
        true
    }

    pub fn restore<R: Runtime>(window: &WebviewWindow<R>) -> bool {
        let Some(window) = ns_window(window) else {
            return false;
        };
        set_over_fullscreen(window, false);
        // Ordered out and in, so it leaves a fullscreen Space it joined.
        window.orderOut(None);
        window.orderFrontRegardless();
        true
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    //! Linux is best effort (spec section 2): never hides.

    use tauri::{Runtime, WebviewWindow};

    pub fn is_fullscreen<R: Runtime>(_window: &WebviewWindow<R>) -> bool {
        false
    }

    pub fn hide<R: Runtime>(_window: &WebviewWindow<R>) -> bool {
        false
    }

    pub fn show_over<R: Runtime>(_window: &WebviewWindow<R>, _entering: bool) -> bool {
        false
    }

    pub fn restore<R: Runtime>(_window: &WebviewWindow<R>) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITOR: Bounds = Bounds {
        left: 0.0,
        top: 0.0,
        right: 1920.0,
        bottom: 1080.0,
    };

    fn window(left: f64, top: f64, right: f64, bottom: f64) -> Candidate {
        Candidate {
            bounds: Bounds {
                left,
                top,
                right,
                bottom,
            },
            topmost: false,
            maximized: false,
        }
    }

    #[test]
    fn reminders_break_through_a_fullscreen_app() {
        assert_eq!(mode(true, true, || true), Mode::BreakThrough);
        assert_eq!(mode(true, false, || true), Mode::Hidden);
        assert_eq!(mode(true, false, || false), Mode::Normal);
        // Off: nothing changes, whatever is going on.
        assert_eq!(mode(false, true, || true), Mode::Normal);
    }

    #[test]
    fn a_window_covering_the_monitor_is_fullscreen() {
        let exact = window(0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(verdict(&exact, &MONITOR), Some(true));
        let spanning = window(-1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!(verdict(&spanning, &MONITOR), Some(true));
        let topmost = Candidate {
            topmost: true,
            ..exact
        };
        assert_eq!(verdict(&topmost, &MONITOR), Some(true));
    }

    #[test]
    fn a_smaller_or_maximized_window_in_front_is_not() {
        let below_menu_bar = window(0.0, 25.0, 1920.0, 1080.0);
        assert_eq!(verdict(&below_menu_bar, &MONITOR), Some(false));
        let maximized = Candidate {
            maximized: true,
            ..window(-8.0, -8.0, 1928.0, 1088.0)
        };
        assert_eq!(verdict(&maximized, &MONITOR), Some(false));
    }

    #[test]
    fn other_monitors_and_small_topmost_windows_are_looked_past() {
        let next_monitor = window(1920.0, 0.0, 3840.0, 1080.0);
        assert_eq!(verdict(&next_monitor, &MONITOR), None);
        let widget = Candidate {
            topmost: true,
            ..window(10.0, 10.0, 200.0, 200.0)
        };
        assert_eq!(verdict(&widget, &MONITOR), None);
    }
}
