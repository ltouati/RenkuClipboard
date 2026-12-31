// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native RenkuOS / Haiku desktop notification helper for **RenkuClipboard**.
//!
//! Uses `/boot/system/bin/notify` (nofollow regular-file checked) with a fixed
//! `--messageID` so repeated copy actions replace the previous notification
//! cleanly without flooding the desktop. All untrusted clip previews are
//! BiDi/control-sanitized, length-capped, and guarded against leading-dash CLI
//! option parsing.

#![forbid(unsafe_code)]

use renku_clipboard_core::fs_util::{sanitize_display_text, truncate_chars};
use renku_clipboard_core::model::CLIPBOARD_APP_SIGNATURE;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const NOTIFY_BIN: &str = "/boot/system/bin/notify";
const COPY_MESSAGE_ID: &str = "renku-clipboard-copied";
const MAX_PENDING_CHILDREN: usize = 8;
const MAX_TITLE_CHARS: usize = 80;
const MAX_PREVIEW_CHARS: usize = 72;
const MAX_BODY_CHARS: usize = 140;

fn sanitize_cli_arg(raw: &str, max_chars: usize, fallback: &str) -> String {
    let cleaned = sanitize_display_text(raw, false);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let truncated = truncate_chars(trimmed, max_chars);
    if truncated.starts_with('-') {
        format!(" {truncated}")
    } else {
        truncated
    }
}

/// Formats the desktop notification body from an optional clip preview and
/// localized paste hint (e.g. `"\"hello world\" — Press Alt+V to paste"`).
pub fn format_copy_notification_body(preview: Option<&str>, paste_hint: &str) -> String {
    let hint = sanitize_cli_arg(paste_hint, 64, "Press Alt+V to paste");
    let Some(raw_preview) = preview else {
        return hint;
    };
    let clean_preview = sanitize_display_text(raw_preview, false);
    let trimmed = clean_preview.trim();
    if trimmed.is_empty() {
        return hint;
    }
    let snippet = truncate_chars(trimmed, MAX_PREVIEW_CHARS);
    sanitize_cli_arg(&format!("\"{snippet}\" — {hint}"), MAX_BODY_CHARS, &hint)
}

/// Builds the exact `/boot/system/bin/notify` argument vector for a copy
/// confirmation toast. Every argument is sanitized against control chars,
/// BiDi overrides, and leading-dash option injection.
pub fn build_copy_notification_args(title: &str, body: &str, app_sig: &str) -> Vec<String> {
    let safe_title = sanitize_cli_arg(title, MAX_TITLE_CHARS, "Clipboard");
    let safe_body = sanitize_cli_arg(body, MAX_BODY_CHARS, "Press Alt+V to paste");
    let safe_sig = if app_sig.trim().is_empty() || app_sig.starts_with('-') {
        CLIPBOARD_APP_SIGNATURE.to_string()
    } else {
        app_sig.trim().to_string()
    };
    vec![
        "--type".to_string(),
        "information".to_string(),
        "--group".to_string(),
        "Clipboard".to_string(),
        "--title".to_string(),
        safe_title,
        "--messageID".to_string(),
        COPY_MESSAGE_ID.to_string(),
        "--timeout".to_string(),
        "3".to_string(),
        "--onClickApp".to_string(),
        safe_sig,
        safe_body,
    ]
}

fn is_regular_file_nofollow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// Tracks spawned `/boot/system/bin/notify` child processes in long-lived GUI
/// windows so exited helpers are reaped cleanly with zero zombie buildup.
#[derive(Default)]
pub struct NotifyReaper {
    children: Vec<Child>,
}

impl NotifyReaper {
    pub fn reap(&mut self) {
        self.children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }

    pub fn notify_copied(&mut self, title: &str, preview: Option<&str>, paste_hint: &str) {
        self.reap();
        if cfg!(test) || !cfg!(target_os = "haiku") {
            return;
        }
        if self.children.len() >= MAX_PENDING_CHILDREN {
            return;
        }
        let bin = Path::new(NOTIFY_BIN);
        if !is_regular_file_nofollow(bin) {
            return;
        }
        let body = format_copy_notification_body(preview, paste_hint);
        let args = build_copy_notification_args(title, &body, CLIPBOARD_APP_SIGNATURE);
        if let Ok(child) = Command::new(bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            self.children.push(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_copy_notification_body_includes_preview_and_hint() {
        let body = format_copy_notification_body(Some("cargo test --locked"), "Press Alt+V to paste");
        assert!(body.contains("cargo test --locked"));
        assert!(body.contains("Press Alt+V to paste"));
        assert!(!body.starts_with('-'));
    }

    #[test]
    fn format_copy_notification_body_handles_empty_or_none_preview() {
        assert_eq!(
            format_copy_notification_body(None, "Press Alt+V to paste"),
            "Press Alt+V to paste"
        );
        assert_eq!(
            format_copy_notification_body(Some("   \n\t  "), "Press Alt+V to paste"),
            "Press Alt+V to paste"
        );
    }

    #[test]
    fn build_copy_notification_args_guards_dash_injection_and_bidi() {
        let args = build_copy_notification_args(
            "--onClickFile /evil\u{202E}",
            "--timeout 999\nline2",
            CLIPBOARD_APP_SIGNATURE,
        );
        let title_pos = args.iter().position(|a| a == "--title").unwrap();
        assert!(
            !args[title_pos + 1].starts_with('-'),
            "title must not start with '-' flag prefix"
        );
        assert!(!args[title_pos + 1].contains('\u{202E}'));
        let msg = args.last().unwrap();
        assert!(
            !msg.starts_with('-'),
            "positional message must not start with '-' flag prefix"
        );
        assert!(!msg.contains('\n'));
        assert!(args.contains(&"--messageID".to_string()));
        assert!(args.contains(&COPY_MESSAGE_ID.to_string()));
    }
}
