// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Isolated Haiku `libbe` clipboard and global shortcuts FFI bridge.
//! On non-Haiku hosts, every function returns a safe deterministic stub so
//! host unit tests and Clippy run cleanly.

#[cfg(target_os = "haiku")]
use std::ffi::{CStr, CString, c_char};

/// Maximum plain-text payload size bridged to/from `be_clipboard` (2 MiB).
pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
/// Maximum PNG payload size bridged to/from `be_clipboard` (8 MiB).
pub const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;

/// Snapshot returned by reading Haiku's `be_clipboard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeClipboardData {
    Empty,
    Concealed,
    SelfEcho,
    Text {
        text: String,
        source_app: Option<String>,
    },
    Png {
        bytes: Vec<u8>,
        source_app: Option<String>,
    },
}

#[cfg(target_os = "haiku")]
mod sys {
    use std::ffi::c_char;

    unsafe extern "C" {
        pub fn renku_clipboard_sys_count() -> i64;
        pub fn renku_clipboard_sys_read(
            out_buf: *mut u8,
            out_cap: u32,
            out_len: *mut u32,
            out_kind: *mut i32,
            out_app: *mut c_char,
            out_app_cap: u32,
        ) -> i32;
        pub fn renku_clipboard_sys_write_text(text: *const c_char, len: u32) -> i32;
        pub fn renku_clipboard_sys_write_png(png_bytes: *const u8, len: u32) -> i32;
        pub fn renku_clipboard_sys_install_shortcut(
            settings_path: *const c_char,
            command: *const c_char,
            arg1: *const c_char,
            match_substr: *const c_char,
            key_code: u32,
            required_mods: u32,
            forbidden_mods: u32,
        ) -> i32;
        pub fn renku_clipboard_sys_watch_create() -> *mut std::ffi::c_void;
        pub fn renku_clipboard_sys_watch_wait(
            handle: *mut std::ffi::c_void,
            timeout_ms: u32,
        ) -> i32;
        pub fn renku_clipboard_sys_watch_destroy(handle: *mut std::ffi::c_void);
    }
}

/// Returns Haiku's monotonic `be_clipboard->SystemCount()`, or `None` if unavailable.
pub fn clipboard_system_count() -> Option<u32> {
    #[cfg(target_os = "haiku")]
    {
        // SAFETY: `renku_clipboard_sys_count` takes no pointers and handles exceptions internally.
        let rc = unsafe { sys::renku_clipboard_sys_count() };
        if rc >= 0 {
            u32::try_from(rc).ok()
        } else {
            None
        }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        None
    }
}

/// Reads the current system clipboard snapshot (checking concealed markers first,
/// then `image/png`, then `text/plain`) with bounded resize retries and fail-closed
/// error handling so partial/zeroed buffers are never returned.
pub fn clipboard_read() -> Option<NativeClipboardData> {
    #[cfg(target_os = "haiku")]
    {
        const KIND_NONE: i32 = 0;
        const KIND_TEXT: i32 = 1;
        const KIND_PNG: i32 = 2;
        const KIND_CONCEALED: i32 = 3;
        const KIND_SELF: i32 = 4;

        let mut buf = vec![0u8; 64 * 1024];
        let mut app_buf = [0 as c_char; 128];
        let mut len: u32 = 0;
        let mut kind: i32 = KIND_NONE;
        let mut rc: i32 = -1;

        for _attempt in 0..3 {
            // SAFETY: valid writable buffers & out pointers, length-bounded.
            rc = unsafe {
                sys::renku_clipboard_sys_read(
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut len,
                    &mut kind,
                    app_buf.as_mut_ptr(),
                    app_buf.len() as u32,
                )
            };
            if rc == 0 {
                break;
            }
            if rc == 1 {
                let needed = len as usize;
                if needed == 0 || needed > MAX_PNG_BYTES {
                    return None;
                }
                buf.resize(needed, 0);
                continue;
            }
            return None;
        }
        if rc != 0 {
            return None;
        }
        let actual = (len as usize).min(buf.len());
        buf.truncate(actual);

        app_buf[app_buf.len() - 1] = 0;
        // SAFETY: `app_buf` is NUL-terminated.
        let source_app = unsafe { CStr::from_ptr(app_buf.as_ptr()) }
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        match kind {
            KIND_CONCEALED => Some(NativeClipboardData::Concealed),
            KIND_SELF => Some(NativeClipboardData::SelfEcho),
            KIND_PNG if !buf.is_empty() => Some(NativeClipboardData::Png {
                bytes: buf,
                source_app,
            }),
            KIND_TEXT if !buf.is_empty() => {
                let text = String::from_utf8_lossy(&buf).into_owned();
                Some(NativeClipboardData::Text { text, source_app })
            }
            _ => Some(NativeClipboardData::Empty),
        }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        None
    }
}

/// Writes UTF-8 plain text to `be_clipboard` (empty string clears the clipboard).
pub fn clipboard_write_text(text: &str) -> bool {
    if text.len() > MAX_TEXT_BYTES {
        return false;
    }
    #[cfg(target_os = "haiku")]
    {
        let ptr = if text.is_empty() {
            std::ptr::null()
        } else {
            text.as_ptr().cast::<c_char>()
        };
        // SAFETY: `ptr` is valid for `text.len()` bytes (or null when len == 0).
        unsafe { sys::renku_clipboard_sys_write_text(ptr, text.len() as u32) == 0 }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = text;
        false
    }
}

/// Writes raw PNG bytes (`image/png`) into Haiku's `be_clipboard`.
pub fn clipboard_write_png(png_bytes: &[u8]) -> bool {
    if png_bytes.is_empty() || png_bytes.len() > MAX_PNG_BYTES {
        return false;
    }
    #[cfg(target_os = "haiku")]
    {
        // SAFETY: `png_bytes` is non-empty and bounded by `MAX_PNG_BYTES`.
        unsafe {
            sys::renku_clipboard_sys_write_png(png_bytes.as_ptr(), png_bytes.len() as u32) == 0
        }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = png_bytes;
        false
    }
}

/// Installs or updates a global shortcut entry in Haiku's `shortcuts_settings`.
pub fn install_global_shortcut(
    settings_path: &str,
    command: &str,
    arg1: Option<&str>,
    match_substr: &str,
    key_code: u32,
    required_mods: u32,
    forbidden_mods: u32,
) -> bool {
    #[cfg(target_os = "haiku")]
    {
        let Ok(c_path) = CString::new(settings_path) else {
            return false;
        };
        let Ok(c_cmd) = CString::new(command) else {
            return false;
        };
        let Ok(c_arg1) = CString::new(arg1.unwrap_or("")) else {
            return false;
        };
        let Ok(c_match) = CString::new(match_substr) else {
            return false;
        };
        // SAFETY: all CStrings are NUL-terminated and live across the FFI call.
        unsafe {
            sys::renku_clipboard_sys_install_shortcut(
                c_path.as_ptr(),
                c_cmd.as_ptr(),
                c_arg1.as_ptr(),
                c_match.as_ptr(),
                key_code,
                required_mods,
                forbidden_mods,
            ) == 0
        }
    }
    #[cfg(not(target_os = "haiku"))]
    {
        let _ = (
            settings_path,
            command,
            arg1,
            match_substr,
            key_code,
            required_mods,
            forbidden_mods,
        );
        false
    }
}

/// Event-driven native Haiku `BClipboard::StartWatching` watcher handle.
/// Wakes with near-zero CPU on `B_CLIPBOARD_CHANGED` notifications.
pub struct ClipboardWatcher {
    #[cfg(target_os = "haiku")]
    handle: *mut std::ffi::c_void,
}

impl ClipboardWatcher {
    /// Starts watching Haiku's system clipboard via `BClipboard::StartWatching`.
    /// Returns `None` on non-Haiku hosts or if `registrar` is unavailable.
    pub fn start() -> Option<Self> {
        #[cfg(target_os = "haiku")]
        {
            // SAFETY: creates an opaque watcher handle; null on failure.
            let handle = unsafe { sys::renku_clipboard_sys_watch_create() };
            if handle.is_null() {
                None
            } else {
                Some(Self { handle })
            }
        }
        #[cfg(not(target_os = "haiku"))]
        {
            None
        }
    }

    /// Waits up to `timeout_ms` for a `B_CLIPBOARD_CHANGED` event.
    /// Returns `true` if a clipboard change notification arrived.
    pub fn wait_for_change(&self, timeout_ms: u32) -> bool {
        #[cfg(target_os = "haiku")]
        {
            // SAFETY: `self.handle` is non-null and valid until `Drop`.
            unsafe { sys::renku_clipboard_sys_watch_wait(self.handle, timeout_ms) == 1 }
        }
        #[cfg(not(target_os = "haiku"))]
        {
            let _ = timeout_ms;
            false
        }
    }
}

impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        #[cfg(target_os = "haiku")]
        {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is owned exclusively by `self` and destroyed once.
                unsafe { sys::renku_clipboard_sys_watch_destroy(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_stubs_handle_bounds_safely() {
        assert_eq!(clipboard_system_count(), None);
        assert_eq!(clipboard_read(), None);
        assert!(ClipboardWatcher::start().is_none());
        assert!(!clipboard_write_text("hello"));
        assert!(!clipboard_write_png(&[]));
        let huge = "x".repeat(MAX_TEXT_BYTES + 1);
        assert!(!clipboard_write_text(&huge));
    }
}
