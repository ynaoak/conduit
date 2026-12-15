//! Double-tap modifier key activation (e.g. Ctrl-Ctrl to open the launcher),
//! in the style of Listary / CLaunch.
//!
//! The global-shortcut plugin cannot express a bare modifier tap, let alone a
//! double tap, so on Windows we install a low-level keyboard hook
//! (WH_KEYBOARD_LL) on a dedicated thread with its own message loop, and on
//! macOS a listen-only CGEventTap on a thread with its own CFRunLoop. The
//! macOS tap needs the user to allow conduit under
//! System Settings > Privacy & Security > Input Monitoring.

/// Platform-independent tap sequencing: a "tap" is a clean press+release of
/// the target key with no other key in between; two taps within the
/// interval fire. Kept free of OS types so it is testable on any host.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Default)]
struct TapTracker {
    held: bool,
    pending: bool,
    last_tap_ms: Option<u64>,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
impl TapTracker {
    fn target_down(&mut self) {
        // A down while already held is key-repeat
        if !self.held {
            self.held = true;
            self.pending = true;
        }
    }

    /// Returns true when this release completes a double tap.
    fn target_up(&mut self, now_ms: u64, interval_ms: u64) -> bool {
        self.held = false;
        if !std::mem::take(&mut self.pending) {
            return false;
        }
        match self.last_tap_ms {
            Some(last) if now_ms.saturating_sub(last) <= interval_ms => {
                self.last_tap_ms = None;
                true
            }
            _ => {
                self.last_tap_ms = Some(now_ms);
                false
            }
        }
    }

    /// Any other key cancels the tap in flight and the sequence (Shift+A etc.)
    fn other_down(&mut self) {
        self.pending = false;
        self.last_tap_ms = None;
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::time::Instant;

    use tauri::AppHandle;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, SetWindowsHookExW, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL,
        WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    use crate::window::toggle_launcher;

    /// Sentinel meaning "no previous tap recorded"
    const NO_TAP: u64 = u64::MAX;

    static APP: OnceLock<AppHandle> = OnceLock::new();
    static EPOCH: OnceLock<Instant> = OnceLock::new();

    /// Left/right virtual-key codes of the target modifier
    static VK_LEFT: AtomicU32 = AtomicU32::new(0);
    static VK_RIGHT: AtomicU32 = AtomicU32::new(0);
    /// Max milliseconds between the two taps
    static INTERVAL_MS: AtomicU64 = AtomicU64::new(350);

    /// Timestamp (ms) of the previous completed tap
    static LAST_TAP_MS: AtomicU64 = AtomicU64::new(NO_TAP);
    /// The target key is currently held (used to ignore key-repeat)
    static KEY_HELD: AtomicBool = AtomicBool::new(false);
    /// A press is in flight and no other key has interrupted it
    static TAP_PENDING: AtomicBool = AtomicBool::new(false);

    fn now_ms() -> u64 {
        EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
    }

    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let msg = wparam.0 as u32;
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            let is_target = kb.vkCode == VK_LEFT.load(Ordering::Relaxed)
                || kb.vkCode == VK_RIGHT.load(Ordering::Relaxed);

            if is_target {
                if is_down {
                    // swap returns the previous value: true means this is key-repeat
                    if !KEY_HELD.swap(true, Ordering::SeqCst) {
                        TAP_PENDING.store(true, Ordering::SeqCst);
                    }
                } else if is_up {
                    KEY_HELD.store(false, Ordering::SeqCst);
                    // Only a clean down→up with no other key in between counts
                    if TAP_PENDING.swap(false, Ordering::SeqCst) {
                        let now = now_ms();
                        let last = LAST_TAP_MS.load(Ordering::SeqCst);
                        if last != NO_TAP
                            && now.saturating_sub(last) <= INTERVAL_MS.load(Ordering::Relaxed)
                        {
                            LAST_TAP_MS.store(NO_TAP, Ordering::SeqCst);
                            if let Some(app) = APP.get() {
                                toggle_launcher(app);
                            }
                        } else {
                            LAST_TAP_MS.store(now, Ordering::SeqCst);
                        }
                    }
                }
            } else if is_down {
                // Any other key cancels the tap (Ctrl+C etc.) and the sequence
                TAP_PENDING.store(false, Ordering::SeqCst);
                LAST_TAP_MS.store(NO_TAP, Ordering::SeqCst);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    /// Install the double-tap hook. Returns false for unknown keys.
    pub fn install(app: &AppHandle, key: &str, interval_ms: u64) -> bool {
        let (left, right): (u32, u32) = match key.to_lowercase().as_str() {
            "ctrl" | "control" => (0xA2, 0xA3), // VK_LCONTROL / VK_RCONTROL
            "alt" => (0xA4, 0xA5),              // VK_LMENU / VK_RMENU
            "shift" => (0xA0, 0xA1),            // VK_LSHIFT / VK_RSHIFT
            "win" | "super" | "meta" => (0x5B, 0x5C), // VK_LWIN / VK_RWIN
            _ => return false,
        };

        let _ = APP.set(app.clone());
        VK_LEFT.store(left, Ordering::Relaxed);
        VK_RIGHT.store(right, Ordering::Relaxed);
        INTERVAL_MS.store(interval_ms.clamp(100, 2000), Ordering::Relaxed);

        // WH_KEYBOARD_LL needs a thread with a message loop
        std::thread::spawn(|| unsafe {
            match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0) {
                Ok(_) => {
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
                }
                Err(e) => eprintln!("Failed to install double-tap keyboard hook: {}", e),
            }
        });
        true
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    use tauri::AppHandle;

    use super::TapTracker;
    use crate::window::toggle_launcher;

    type CFMachPortRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CGEventRef = *mut c_void;
    type CGEventTapProxy = *mut c_void;
    type CGEventTapCallBack = extern "C" fn(CGEventTapProxy, u32, CGEventRef, *mut c_void) -> CGEventRef;

    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
    const K_CG_EVENT_KEY_DOWN: u32 = 10;
    const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
    const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
    const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
    const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CGEventGetFlags(event: CGEventRef) -> u64;
        fn CGPreflightListenEventAccess() -> bool;
        fn CGRequestListenEventAccess() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopCommonModes: CFStringRef;
        fn CFMachPortCreateRunLoopSource(
            allocator: *const c_void,
            port: CFMachPortRef,
            order: isize,
        ) -> CFRunLoopSourceRef;
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRun();
    }

    struct Target {
        /// Virtual key codes of the left and right key
        codes: [i64; 2],
        /// CGEventFlags bit that is set while either key is down
        flag: u64,
    }

    static APP: OnceLock<AppHandle> = OnceLock::new();
    static TARGET: OnceLock<Target> = OnceLock::new();
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    static TRACKER: Mutex<TapTracker> = Mutex::new(TapTracker {
        held: false,
        pending: false,
        last_tap_ms: None,
    });
    static INTERVAL_MS: AtomicU64 = AtomicU64::new(350);
    /// The tap, so the callback can re-enable it after a timeout
    static TAP: AtomicU64 = AtomicU64::new(0);

    fn now_ms() -> u64 {
        EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
    }

    extern "C" fn callback(
        _proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        _user: *mut c_void,
    ) -> CGEventRef {
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            let tap = TAP.load(Ordering::SeqCst) as CFMachPortRef;
            if !tap.is_null() {
                unsafe { CGEventTapEnable(tap, true) };
            }
            return event;
        }
        let Some(target) = TARGET.get() else { return event };
        let Ok(mut tracker) = TRACKER.lock() else { return event };

        let keycode = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
        let fire = match event_type {
            K_CG_EVENT_FLAGS_CHANGED if target.codes.contains(&keycode) => {
                if unsafe { CGEventGetFlags(event) } & target.flag != 0 {
                    tracker.target_down();
                    false
                } else {
                    tracker.target_up(now_ms(), INTERVAL_MS.load(Ordering::Relaxed))
                }
            }
            // Another modifier, or an ordinary key, interrupts the sequence
            K_CG_EVENT_FLAGS_CHANGED | K_CG_EVENT_KEY_DOWN => {
                tracker.other_down();
                false
            }
            _ => false,
        };
        drop(tracker);

        if fire {
            if let Some(app) = APP.get() {
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || toggle_launcher(&handle));
            }
        }
        event
    }

    /// Install the double-tap tap. Returns false for unknown keys.
    pub fn install(app: &AppHandle, key: &str, interval_ms: u64) -> bool {
        // kVK_* codes from HIToolbox/Events.h, flags from CGEventTypes.h
        let target = match key.to_lowercase().as_str() {
            "shift" => Target { codes: [56, 60], flag: 0x0002_0000 },
            "ctrl" | "control" => Target { codes: [59, 62], flag: 0x0004_0000 },
            "alt" | "option" => Target { codes: [58, 61], flag: 0x0008_0000 },
            "win" | "super" | "meta" | "cmd" | "command" => {
                Target { codes: [55, 54], flag: 0x0010_0000 }
            }
            _ => return false,
        };

        let _ = APP.set(app.clone());
        let _ = TARGET.set(target);
        INTERVAL_MS.store(interval_ms.clamp(100, 2000), Ordering::Relaxed);

        // Listening to other apps' keys needs Input Monitoring. This shows
        // the system prompt the first time; the grant only takes effect on
        // the next launch, so the tap below fails until then.
        if !unsafe { CGPreflightListenEventAccess() } {
            unsafe { CGRequestListenEventAccess() };
        }

        std::thread::spawn(|| unsafe {
            let mask = (1u64 << K_CG_EVENT_KEY_DOWN) | (1u64 << K_CG_EVENT_FLAGS_CHANGED);
            let tap = CGEventTapCreate(
                K_CG_SESSION_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                mask,
                callback,
                std::ptr::null_mut(),
            );
            if tap.is_null() {
                eprintln!(
                    "Double-tap activation needs Input Monitoring permission: allow conduit in \
                     System Settings > Privacy & Security > Input Monitoring, then restart it."
                );
                return;
            }
            TAP.store(tap as u64, Ordering::SeqCst);
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
            CFRunLoopRun();
        });
        true
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use tauri::AppHandle;

    pub fn install(_app: &AppHandle, _key: &str, _interval_ms: u64) -> bool {
        false
    }
}

pub use imp::install;

#[cfg(test)]
mod tests {
    use super::TapTracker;

    #[test]
    fn two_clean_taps_within_the_interval_fire() {
        let mut t = TapTracker::default();
        t.target_down();
        assert!(!t.target_up(0, 350));
        t.target_down();
        assert!(t.target_up(200, 350));
    }

    #[test]
    fn a_slow_second_tap_starts_a_new_sequence() {
        let mut t = TapTracker::default();
        t.target_down();
        assert!(!t.target_up(0, 350));
        t.target_down();
        assert!(!t.target_up(500, 350));
        t.target_down();
        assert!(t.target_up(700, 350));
    }

    #[test]
    fn typing_with_the_key_held_is_not_a_tap() {
        // Shift+A, Shift+B: each press is interrupted by a letter
        let mut t = TapTracker::default();
        t.target_down();
        t.other_down();
        assert!(!t.target_up(0, 350));
        t.target_down();
        t.other_down();
        assert!(!t.target_up(100, 350));
    }

    #[test]
    fn key_repeat_does_not_count_as_a_second_press() {
        let mut t = TapTracker::default();
        t.target_down();
        t.target_down();
        t.target_down();
        assert!(!t.target_up(0, 350));
    }
}
