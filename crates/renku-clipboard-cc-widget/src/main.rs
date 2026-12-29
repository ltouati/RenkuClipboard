// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! RenkuShell Control Center quick-toggle widget for RenkuClipboard.
//! Installed at `/boot/system/add-ons/RenkuShell/ControlCenter/renku-clipboard-widget`.
//! Displays live capture status (`Capturing` / `Paused`) and atomically toggles pause state.

#![forbid(unsafe_code)]

use renku_clipboard_core::fs_util::{default_data_dir, validate_abs_path};
use renku_clipboard_core::i18n::Catalog;
use renku_clipboard_core::store::ClipboardStore;
use std::path::{Path, PathBuf};

fn render_widget_json(paused: bool, count: usize, catalog: &Catalog) -> String {
    let title = catalog.tr("Clipboard");
    let subtitle = if paused {
        catalog.tr("Paused").to_string()
    } else {
        let unit = if count == 1 {
            catalog.tr("item")
        } else {
            catalog.tr("items")
        };
        format!("{} · {count} {unit}", catalog.tr("Capturing"))
    };
    let accent = if paused { "#888888" } else { "#22a055" };
    serde_json::json!({
        "id": "renku-clipboard",
        "kind": "toggle",
        "title": title,
        "subtitle": subtitle,
        "icon": "clipboard",
        "active": !paused,
        "accent": accent,
        "order": 30
    })
    .to_string()
}

fn handle_invocation(
    data_dir: &Path,
    args: &[String],
    locale_override: Option<&str>,
) -> Result<String, String> {
    let mut is_toggle = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--action"
            && args
                .get(i + 1)
                .is_some_and(|a| a == "toggle" || a == "trigger")
        {
            is_toggle = true;
            i += 2;
            continue;
        }
        i += 1;
    }

    let store = ClipboardStore::new(data_dir.to_path_buf());
    let (paused, count) = if is_toggle {
        store.update_locked(|ws| {
            ws.privacy.paused = !ws.privacy.paused;
            Ok((ws.privacy.paused, ws.clips.len()))
        })?
    } else {
        let ws = store.load()?;
        (ws.privacy.paused, ws.clips.len())
    };

    let catalog = Catalog::load_for_locale(locale_override);
    Ok(render_widget_json(paused, count, &catalog))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut data_dir: Option<PathBuf> = None;
    let mut locale: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--settings-dir" | "--data-dir" => {
                let flag = &args[i];
                let Some(v) = args.get(i + 1) else {
                    eprintln!("renku-clipboard-widget error: missing value for {flag}");
                    std::process::exit(1);
                };
                match validate_abs_path(v, flag) {
                    Ok(p) => data_dir = Some(p),
                    Err(e) => {
                        eprintln!("renku-clipboard-widget error: {e}");
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--locale" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("renku-clipboard-widget error: missing value for --locale");
                    std::process::exit(1);
                };
                locale = Some(v.clone());
                i += 2;
            }
            _ => i += 1,
        }
    }

    let dir = data_dir.unwrap_or_else(default_data_dir);
    match handle_invocation(&dir, &args, locale.as_deref()) {
        Ok(json) => println!("{json}"),
        Err(e) => {
            eprintln!("renku-clipboard-widget error: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widget_toggles_capture_pause_and_localizes() {
        let dir = std::env::temp_dir().join("renku_clip_cc_widget_test");
        let _ = std::fs::remove_dir_all(&dir);
        let store = ClipboardStore::new(dir.clone());
        let mut ws = store.load().unwrap();
        store.record_text(&mut ws, "hello", None, false, 1000).unwrap();

        let en = handle_invocation(&dir, &["--render".into()], Some("en")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&en).unwrap();
        assert_eq!(v["id"], "renku-clipboard");
        assert_eq!(v["active"], true);
        assert_eq!(v["subtitle"], "Capturing · 1 item");

        let toggled =
            handle_invocation(&dir, &["--action".into(), "toggle".into()], Some("fr")).unwrap();
        let vt: serde_json::Value = serde_json::from_str(&toggled).unwrap();
        assert_eq!(vt["active"], false);
        assert_eq!(vt["title"], "Presse-papiers");
        assert_eq!(vt["subtitle"], "En pause");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
