// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native Haiku global shortcut registration (`shortcuts_settings`) for
//! RenkuClipboard's Quick-Paste overlay (`Alt+Shift+V`).

use renku_clipboard_core::fs_util::{is_regular_file_nofollow, user_home_dir};
use std::path::Path;

// Verified against RenkuOS/Haiku `src/data/keymaps/US-International.keymap`:
pub const HAIKU_KEY_V: u32 = 0x4f;
pub const HAIKU_MOD_SHIFT: u32 = 0x01;
pub const HAIKU_MOD_COMMAND: u32 = 0x02;
pub const HAIKU_MOD_CONTROL: u32 = 0x04;
pub const HAIKU_MOD_OPTION: u32 = 0x40;

pub fn resolve_clipboard_binary(system_path: &str, user_path: &str) -> String {
    if is_regular_file_nofollow(Path::new(system_path)) {
        return system_path.to_string();
    }
    if is_regular_file_nofollow(Path::new(user_path)) {
        return user_path.to_string();
    }
    system_path.to_string()
}

pub fn install_clipboard_shortcuts() -> Result<Vec<String>, String> {
    let home = user_home_dir();
    let settings_dir = home.join("config/settings");
    if let Ok(meta) = std::fs::symlink_metadata(&settings_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "refusing non-directory or symlinked settings dir {}",
                settings_dir.display()
            ));
        }
    } else {
        std::fs::create_dir_all(&settings_dir)
            .map_err(|e| format!("failed to create {}: {e}", settings_dir.display()))?;
    }

    let shortcuts_path = settings_dir.join("shortcuts_settings");
    if let Ok(meta) = std::fs::symlink_metadata(&shortcuts_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to modify symlinked shortcuts file {}",
            shortcuts_path.display()
        ));
    }

    let user_bin = home.join("config/apps/Clipboard");
    let bin = resolve_clipboard_binary("/boot/system/apps/Clipboard", &user_bin.to_string_lossy());
    let shortcuts_path_str = shortcuts_path.to_string_lossy().into_owned();
    let req_mods = HAIKU_MOD_COMMAND | HAIKU_MOD_SHIFT;
    let forbid_mods = HAIKU_MOD_CONTROL | HAIKU_MOD_OPTION;

    let mut out = Vec::new();
    if renku_clipboard_sys::install_global_shortcut(
        &shortcuts_path_str,
        &bin,
        Some("--quick-paste"),
        "Clipboard",
        HAIKU_KEY_V,
        req_mods,
        forbid_mods,
    ) {
        out.push("Global shortcut Alt+Shift+V installed".to_string());
    } else if cfg!(not(target_os = "haiku")) {
        out.push("Global shortcut Alt+Shift+V is only available on RenkuOS".to_string());
    } else {
        return Err("Could not install global shortcut".to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_run_install_shortcuts_succeeds_on_host_without_raw_paths_or_flags() {
        let msgs = install_clipboard_shortcuts().unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].contains("Alt+Shift+V"));
        assert!(!msgs[0].contains("--quick-paste"));
        assert!(!msgs[0].contains("/boot/"));
        assert!(!msgs[0].contains("shortcuts_settings"));
        assert!(!msgs[0].contains("key="));
    }
}
