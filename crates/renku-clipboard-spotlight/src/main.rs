// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! RenkuSpotLight capability plugin for RenkuClipboard.
//! Installed at `/boot/system/add-ons/RenkuSpotLight/renku-clipboard-plugin`.

#![forbid(unsafe_code)]

use renku_clipboard_core::fs_util::{default_data_dir, validate_abs_path};
use renku_clipboard_core::i18n::Catalog;
use renku_clipboard_core::model::{ClipKind, SidebarFilter};
use renku_clipboard_core::store::ClipboardStore;
use std::path::{Path, PathBuf};

fn strip_trigger_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["clipboard ", "snippet ", "paste ", "clip "] {
        if lower.starts_with(prefix) {
            return trimmed[prefix.len()..].trim();
        }
    }
    trimmed
}

fn manifest_json(catalog: &Catalog) -> serde_json::Value {
    serde_json::json!({
        "id": "renku-clipboard",
        "name": catalog.tr("Clipboard"),
        "version": "0.1.0",
        "triggers": ["clip", "clipboard", "paste", "snippet"]
    })
}

fn query_items(data_dir: &Path, raw_query: &str, catalog: &Catalog) -> Vec<serde_json::Value> {
    let store = ClipboardStore::new(data_dir.to_path_buf());
    let Ok(ws) = store.load() else {
        return Vec::new();
    };
    let lower = raw_query.trim().to_ascii_lowercase();
    let filter = if lower.starts_with("snippet ") || lower == "snippet" {
        SidebarFilter::SnippetsAll
    } else {
        SidebarFilter::All
    };
    let stripped = strip_trigger_prefix(raw_query);

    let mut out = Vec::new();
    for clip in ws.filtered_clips(&filter, stripped).into_iter().take(10) {
        let title = if clip.kind == ClipKind::Image && clip.text.trim().is_empty() {
            if let (Some(w), Some(h)) = (clip.image_width, clip.image_height) {
                format!("{} ({w}×{h})", catalog.tr("Image"))
            } else {
                catalog.tr("Image").to_string()
            }
        } else {
            clip.preview_title()
        };
        let subtitle = if let Some(col_id) = &clip.snippet_collection {
            let col_raw = ws.collection_name(col_id).unwrap_or("Snippet");
            let col = catalog.tr(col_raw);
            format!("{} · {col}", catalog.tr("Snippet"))
        } else {
            catalog.tr(clip.kind.label_key()).to_string()
        };
        out.push(serde_json::json!({
            "id": format!("clip:{}", clip.id),
            "title": title,
            "subtitle": subtitle,
            "category": catalog.tr("Clipboard"),
            "action": "copy_clip",
            "payload": clip.id
        }));
    }
    out
}

fn execute_action(data_dir: &Path, action: &str, payload: &str) -> Result<String, String> {
    if action != "copy_clip" {
        return Err(format!("unknown spotlight action '{action}'"));
    }
    let store = ClipboardStore::new(data_dir.to_path_buf());
    let ws = store.load()?;
    let clip = ws
        .clips
        .iter()
        .find(|c| c.id == payload)
        .ok_or_else(|| format!("clip '{payload}' not found"))?;
    let copied = if clip.kind == ClipKind::Image {
        store
            .read_image_bytes(clip)
            .map(|b| renku_clipboard_sys::clipboard_write_png(&b))
            .unwrap_or(false)
    } else {
        renku_clipboard_sys::clipboard_write_text(&clip.text)
    };
    let ok = if cfg!(target_os = "haiku") {
        copied
    } else {
        true
    };
    if !ok {
        return Err("failed to write clip to Haiku system clipboard".to_string());
    }
    Ok(serde_json::json!({
        "ok": ok,
        "id": clip.id,
        "copied_to_system": copied
    })
    .to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut data_dir: Option<PathBuf> = None;
    let mut locale: Option<String> = None;
    let mut manifest = false;
    let mut query: Option<String> = None;
    let mut execute: Option<String> = None;
    let mut payload = String::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" => {
                manifest = true;
                i += 1;
            }
            "--locale" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --locale");
                    std::process::exit(1);
                };
                locale = Some(v.clone());
                i += 2;
            }
            "--data-dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --data-dir");
                    std::process::exit(1);
                };
                match validate_abs_path(v, "--data-dir") {
                    Ok(p) => data_dir = Some(p),
                    Err(e) => {
                        eprintln!("[ERROR] {e}");
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--query" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --query");
                    std::process::exit(1);
                };
                query = Some(v.clone());
                i += 2;
            }
            "--execute" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --execute");
                    std::process::exit(1);
                };
                execute = Some(v.clone());
                i += 2;
            }
            "--payload" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --payload");
                    std::process::exit(1);
                };
                payload = v.clone();
                i += 2;
            }
            other => {
                eprintln!("[ERROR] unknown option '{other}'");
                std::process::exit(1);
            }
        }
    }

    let catalog = Catalog::load_for_locale(locale.as_deref());

    if manifest {
        println!("{}", manifest_json(&catalog));
        return;
    }

    let dir = data_dir.unwrap_or_else(default_data_dir);
    if let Some(act) = execute {
        match execute_action(&dir, &act, &payload) {
            Ok(out) => println!("{out}"),
            Err(e) => {
                eprintln!("[ERROR] {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let q = query.as_deref().unwrap_or("");
    println!(
        "{}",
        serde_json::to_string(&serde_json::json!({ "results": query_items(&dir, q, &catalog) }))
            .unwrap_or_default()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spotlight_queries_case_insensitive_triggers_localizes_and_rejects_unknown_action() {
        let dir = std::env::temp_dir().join("renku_clip_spotlight_test");
        let _ = std::fs::remove_dir_all(&dir);
        let store = ClipboardStore::new(dir.clone());
        let mut ws = store.load().unwrap();
        let rec = store
            .record_text(&mut ws, "cargo test --locked", Some("Terminal"), false, 1000)
            .unwrap();
        let id = match rec {
            renku_clipboard_core::store::RecordOutcome::Recorded(id) => id,
            _ => unreachable!(),
        };
        store
            .record_text(&mut ws, "Bonjour RenkuOS", Some("Notes"), false, 1000)
            .unwrap();
        store
            .add_snippet(
                &mut ws,
                "Deploy".to_string(),
                "ssh host update".to_string(),
                "col-work-replies".to_string(),
                1001,
            )
            .unwrap();

        let en = Catalog::load_for_locale(Some("en"));
        let res = query_items(&dir, "CLIP cargo", &en);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0]["payload"], id);
        assert_eq!(res[0]["category"], "Clipboard");

        let snips = query_items(&dir, "Snippet Deploy", &en);
        assert_eq!(snips.len(), 1);
        assert_eq!(snips[0]["title"], "Deploy");
        assert_eq!(snips[0]["subtitle"], "Snippet · Work Replies");

        // Verify French localization of manifest, category, and snippet/kind subtitles
        let fr = Catalog::load_for_locale(Some("fr"));
        assert_eq!(manifest_json(&fr)["name"], "Presse-papiers");
        let res_fr = query_items(&dir, "CLIP cargo", &fr);
        assert_eq!(res_fr[0]["category"], "Presse-papiers");
        assert_eq!(res_fr[0]["subtitle"], "Code");
        let text_fr = query_items(&dir, "CLIP Bonjour", &fr);
        assert_eq!(text_fr[0]["subtitle"], "Texte brut");
        let snips_fr = query_items(&dir, "Snippet Deploy", &fr);
        assert_eq!(snips_fr[0]["category"], "Presse-papiers");
        assert_eq!(snips_fr[0]["subtitle"], "Extrait · Réponses pro");

        let exec = execute_action(&dir, "copy_clip", &id).unwrap();
        assert!(exec.contains("\"ok\":true"));
        assert!(execute_action(&dir, "unknown_act", &id).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
