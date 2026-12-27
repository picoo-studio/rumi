//! Platform-specific helpers (macOS clipboard shortcut polling and local clock formatting).

use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn macos_cmd_down() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceFlagsState(state: i32) -> u64;
        }
        let flags = unsafe { CGEventSourceFlagsState(0) | CGEventSourceFlagsState(1) };
        return flags & (1 << 20) != 0;
    }
    #[allow(unreachable_code)]
    false
}

pub(super) fn macos_v_key_down() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceKeyState(state: i32, key: u16) -> u8;
        }
        return unsafe { CGEventSourceKeyState(0, 9) != 0 || CGEventSourceKeyState(1, 9) != 0 };
    }
    #[allow(unreachable_code)]
    false
}

pub(super) fn hhmmss_now() -> String {
    // Local clock formatting via libc localtime_r for crisp HH:MM:SS without extra crates.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let rem = secs.rem_euclid(86_400);
    #[cfg(unix)]
    unsafe {
        unsafe extern "C" {
            fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
        }
        #[repr(C)]
        struct Tm {
            tm_sec: i32,
            tm_min: i32,
            tm_hour: i32,
            tm_mday: i32,
            tm_mon: i32,
            tm_year: i32,
            tm_wday: i32,
            tm_yday: i32,
            tm_isdst: i32,
            tm_gmtoff: i64,
            tm_zone: *const i8,
        }
        let mut tm = std::mem::zeroed::<Tm>();
        if !localtime_r(&secs, &mut tm).is_null() {
            return format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
        }
    }
    format!(
        "{:02}:{:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}
