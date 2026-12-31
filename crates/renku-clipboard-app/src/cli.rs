// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Headless CLI subcommands for `renku-clipboard` (`list`, `record`, `copy`,
//! `transform`, `pin`, `delete`, `clear`, `snippet-add`, `collection-add`,
//! `pause`, `resume`, `status`).

use crate::daemon::{
    autostart_script_path_in, default_boot_launch_dir, is_autostart_enabled_in, is_daemon_running,
    run_watch_daemon,
};
use renku_clipboard_core::fs_util::{
    default_data_dir, now_unix_secs, read_file_capped, sanitize_display_text, validate_abs_path,
};
use renku_clipboard_core::model::{ClipKind, DEFAULT_COLLECTION_ID, SidebarFilter};
use renku_clipboard_core::store::{
    ClipboardStore, MAX_PNG_CLIP_BYTES, MAX_TEXT_CLIP_BYTES, RecordOutcome,
};
use renku_clipboard_core::transforms::{QuickTransform, apply_transform};
use std::collections::HashMap;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;

pub fn is_cli_subcommand(arg: &str) -> bool {
    matches!(
        arg,
        "list"
            | "record"
            | "copy"
            | "transform"
            | "pin"
            | "delete"
            | "clear"
            | "snippet-add"
            | "collection-add"
            | "pause"
            | "resume"
            | "status"
            | "watch-daemon"
            | "autostart-status"
    )
}

pub fn print_help() {
    println!(
        "Clipboard — Native BeOS-Style Clipboard History & Snippets Manager for RenkuOS

Usage: renku-clipboard [gui-options] | <command> [options]

GUI Options:
  --quick-paste             Open compact floating Quick-Paste picker (Alt+Shift+V)
  --data-dir <DIR>          Use an isolated clipboard data directory
  --demo                    Launch with showcase sample clips (read-only)
  --dark / --light          Force Dark or Light theme
  --locale <locale>         Override UI locale (en, fr, de, es, ja)
  --install-shortcuts       Register Alt+Shift+V global shortcut in shortcuts_settings
  --install-autostart       Enable background clipboard capture at boot (and start watcher)
  --uninstall-autostart     Disable background clipboard capture at boot (and stop watcher)
  --headless-frames <N>     Render N frames headlessly for verification

CLI Commands:
  list            [--data-dir <DIR>] [--kind text|image|link|code|color] [--pinned] [--snippets] [--query <Q>] [--json]
  record          [--data-dir <DIR>] (--text <T> | --stdin | --image <PNG_PATH>) [--label <L>] [--source <APP>] [--pin] [--force]
  copy            [--data-dir <DIR>] --id <ID> [--plain]
  transform       [--data-dir <DIR>] --id <ID> --op <trim|upper|lower|json|urldecode|oneline|plain> [--apply]
  pin             [--data-dir <DIR>] --id <ID> [--unpin]
  delete          [--data-dir <DIR>] --id <ID>
  clear           [--data-dir <DIR>] [--all]
  snippet-add     [--data-dir <DIR>] --title <T> (--text <BODY> | --stdin) [--collection <ID>]
  collection-add  [--data-dir <DIR>] --name <N>
  pause           [--data-dir <DIR>]
  resume          [--data-dir <DIR>]
  status          [--data-dir <DIR>] [--json]
  watch-daemon    [--data-dir <DIR>] [--max-secs <N>]
  autostart-status [--data-dir <DIR>] [--json]
  -h, --help                Show this help message"
    );
}

struct ParsedArgs {
    vals: HashMap<String, String>,
    flags: Vec<String>,
}

impl ParsedArgs {
    fn parse(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> Result<Self, String> {
        let mut vals = HashMap::new();
        let mut flags = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let cur = args[i].as_str();
            if value_flags.contains(&cur) {
                let Some(v) = args.get(i + 1) else {
                    return Err(format!("missing value for {cur}"));
                };
                vals.insert(cur.to_string(), v.clone());
                i += 2;
            } else if bool_flags.contains(&cur) {
                flags.push(cur.to_string());
                i += 1;
            } else {
                return Err(format!("unknown option '{cur}'"));
            }
        }
        Ok(Self { vals, flags })
    }

    fn val(&self, k: &str) -> Option<&str> {
        self.vals.get(k).map(String::as_str)
    }

    fn has(&self, k: &str) -> bool {
        self.flags.iter().any(|f| f == k)
    }
}

fn resolve_data_dir(parsed: &ParsedArgs) -> Result<PathBuf, String> {
    if let Some(raw) = parsed.val("--data-dir") {
        validate_abs_path(raw, "--data-dir")
    } else {
        Ok(default_data_dir())
    }
}

fn read_stdin_capped() -> Result<String, String> {
    let mut buf = Vec::new();
    std::io::stdin()
        .take((MAX_TEXT_CLIP_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read stdin: {e}"))?;
    if buf.len() > MAX_TEXT_CLIP_BYTES {
        return Err(format!(
            "stdin input exceeds {} byte limit",
            MAX_TEXT_CLIP_BYTES
        ));
    }
    String::from_utf8(buf).map_err(|_| "stdin input is not valid UTF-8".to_string())
}

pub fn run_cli(cmd: &str, args: &[String]) -> Result<(), String> {
    match cmd {
        "list" => {
            let p = ParsedArgs::parse(
                args,
                &["--data-dir", "--kind", "--query"],
                &["--pinned", "--snippets", "--json"],
            )?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let ws = store.load()?;
            let filter = if p.has("--pinned") {
                SidebarFilter::Pinned
            } else if p.has("--snippets") {
                SidebarFilter::SnippetsAll
            } else if let Some(k) = p.val("--kind") {
                let kind = ClipKind::from_cli_name(k)
                    .ok_or_else(|| format!("unknown --kind '{k}'"))?;
                SidebarFilter::Kind(kind)
            } else {
                SidebarFilter::All
            };
            let items = ws.filtered_clips(&filter, p.val("--query").unwrap_or(""));
            if p.has("--json") {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?
                );
            } else {
                for c in items {
                    let pin_mark = if c.pinned { "*" } else { "-" };
                    println!(
                        "{pin_mark}\t{}\t{:?}\t{}",
                        c.id,
                        c.kind,
                        c.preview_title()
                    );
                }
            }
            Ok(())
        }
        "record" => {
            let p = ParsedArgs::parse(
                args,
                &["--data-dir", "--text", "--image", "--label", "--source"],
                &["--pin", "--force", "--stdin"],
            )?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let mut ws = store.load()?;
            let now = now_unix_secs();
            let outcome = if let Some(img_raw) = p.val("--image") {
                let img_path = validate_abs_path(img_raw, "--image")?;
                let bytes = read_file_capped(&img_path, MAX_PNG_CLIP_BYTES)?;
                let default_lbl = img_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string);
                store.record_png(
                    &mut ws,
                    &bytes,
                    p.val("--label").or(default_lbl.as_deref()),
                    p.val("--source"),
                    p.has("--force"),
                    now,
                )?
            } else if p.has("--stdin") {
                let text = read_stdin_capped()?;
                store.record_text(&mut ws, &text, p.val("--source"), p.has("--force"), now)?
            } else if let Some(text) = p.val("--text") {
                store.record_text(&mut ws, text, p.val("--source"), p.has("--force"), now)?
            } else {
                return Err(
                    "record requires --text <T>, --stdin, or --image <PNG_PATH>".to_string()
                );
            };

            if p.has("--pin")
                && let RecordOutcome::Recorded(ref id) | RecordOutcome::Promoted(ref id) = outcome
            {
                let id_clone = id.clone();
                let _ = store.update_locked(|w| {
                    if let Some(c) = w.clips.iter_mut().find(|c| c.id == id_clone) {
                        c.pinned = true;
                    }
                    Ok(())
                });
            }

            let total = store.load().map(|w| w.clips.len()).unwrap_or(ws.clips.len());
            println!(
                "{}",
                serde_json::json!({
                    "outcome": format!("{outcome:?}"),
                    "total_clips": total
                })
            );
            Ok(())
        }
        "copy" => {
            let p = ParsedArgs::parse(args, &["--data-dir", "--id"], &["--plain"])?;
            let id = p.val("--id").ok_or("missing --id")?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let ws = store.load()?;
            let clip = ws
                .clips
                .iter()
                .find(|c| c.id == id)
                .ok_or_else(|| format!("clip '{id}' not found"))?;
            let copied = if clip.kind == ClipKind::Image && !p.has("--plain") {
                let bytes = store.read_image_bytes(clip)?;
                renku_clipboard_sys::clipboard_write_png(&bytes)
            } else {
                let txt = if p.has("--plain") {
                    apply_transform(&clip.text, QuickTransform::StripFormatting)?
                } else {
                    clip.text.clone()
                };
                renku_clipboard_sys::clipboard_write_text(&txt)
            };
            if cfg!(target_os = "haiku") && !copied {
                return Err("failed to write clip to Haiku system clipboard".to_string());
            }
            println!(
                "{}",
                serde_json::json!({ "id": clip.id, "copied_to_system": copied })
            );
            Ok(())
        }
        "transform" => {
            let p = ParsedArgs::parse(args, &["--data-dir", "--id", "--op"], &["--apply"])?;
            let id = p.val("--id").ok_or("missing --id")?;
            let op_name = p.val("--op").ok_or("missing --op")?;
            let op = QuickTransform::from_cli_name(op_name)
                .ok_or_else(|| format!("unknown --op '{op_name}'"))?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let out = if p.has("--apply") {
                store.update_locked(|ws| {
                    let clip = ws
                        .clips
                        .iter_mut()
                        .find(|c| c.id == id)
                        .ok_or_else(|| format!("clip '{id}' not found"))?;
                    if clip.kind == ClipKind::Image {
                        return Err("cannot transform an image clip".to_string());
                    }
                    let transformed = apply_transform(&clip.text, op)?;
                    if transformed.len() > MAX_TEXT_CLIP_BYTES {
                        return Err("transformed text exceeds size limit".to_string());
                    }
                    clip.update_text(transformed.clone())?;
                    Ok(transformed)
                })?
            } else {
                let ws = store.load()?;
                let clip = ws
                    .clips
                    .iter()
                    .find(|c| c.id == id)
                    .ok_or_else(|| format!("clip '{id}' not found"))?;
                if clip.kind == ClipKind::Image {
                    return Err("cannot transform an image clip".to_string());
                }
                apply_transform(&clip.text, op)?
            };
            if std::io::stdout().is_terminal() {
                println!("{}", sanitize_display_text(&out, true));
            } else {
                println!("{out}");
            }
            Ok(())
        }
        "pin" => {
            let p = ParsedArgs::parse(args, &["--data-dir", "--id"], &["--unpin"])?;
            let id = p.val("--id").ok_or("missing --id")?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let pinned = store.update_locked(|ws| {
                let clip = ws
                    .clips
                    .iter_mut()
                    .find(|c| c.id == id)
                    .ok_or_else(|| format!("clip '{id}' not found"))?;
                clip.pinned = !p.has("--unpin");
                Ok(clip.pinned)
            })?;
            println!("{}", serde_json::json!({ "id": id, "pinned": pinned }));
            Ok(())
        }
        "delete" => {
            let p = ParsedArgs::parse(args, &["--data-dir", "--id"], &[])?;
            let id = p.val("--id").ok_or("missing --id")?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            store.update_locked(|ws| {
                let before = ws.clips.len();
                ws.clips.retain(|c| c.id != id);
                if ws.clips.len() == before {
                    return Err(format!("clip '{id}' not found"));
                }
                Ok(())
            })?;
            println!("{}", serde_json::json!({ "deleted": id }));
            Ok(())
        }
        "clear" => {
            let p = ParsedArgs::parse(args, &["--data-dir"], &["--all"])?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let mut ws = store.load()?;
            let removed = store.clear_history(&mut ws, p.has("--all"))?;
            println!(
                "{}",
                serde_json::json!({ "removed": removed, "remaining": ws.clips.len() })
            );
            Ok(())
        }
        "snippet-add" => {
            let p = ParsedArgs::parse(
                args,
                &["--data-dir", "--title", "--text", "--collection"],
                &["--stdin"],
            )?;
            let title = p.val("--title").ok_or("missing --title")?;
            let body = if p.has("--stdin") {
                read_stdin_capped()?
            } else {
                p.val("--text")
                    .ok_or("snippet-add requires --text <BODY> or --stdin")?
                    .to_string()
            };
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let mut ws = store.load()?;
            let col_id = p
                .val("--collection")
                .map(str::to_string)
                .or_else(|| ws.collections.first().map(|c| c.id.clone()))
                .unwrap_or_else(|| DEFAULT_COLLECTION_ID.to_string());
            let snip = store.add_snippet(&mut ws, title.to_string(), body, col_id, now_unix_secs())?;
            println!("{}", serde_json::json!({ "id": snip.id, "title": title }));
            Ok(())
        }
        "collection-add" => {
            let p = ParsedArgs::parse(args, &["--data-dir", "--name"], &[])?;
            let name = p.val("--name").ok_or("missing --name")?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let mut ws = store.load()?;
            let col = store.add_collection(&mut ws, name)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&col).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "pause" | "resume" => {
            let p = ParsedArgs::parse(args, &["--data-dir"], &[])?;
            let store = ClipboardStore::new(resolve_data_dir(&p)?);
            let paused = store.update_locked(|ws| {
                ws.privacy.paused = cmd == "pause";
                Ok(ws.privacy.paused)
            })?;
            println!("{}", serde_json::json!({ "paused": paused }));
            Ok(())
        }
        "status" => {
            let p = ParsedArgs::parse(args, &["--data-dir"], &["--json"])?;
            let data_dir = resolve_data_dir(&p)?;
            let store = ClipboardStore::new(data_dir.clone());
            let ws = store.load()?;
            let launch_dir = default_boot_launch_dir();
            let autostart_enabled = is_autostart_enabled_in(&launch_dir);
            let daemon_running = is_daemon_running(&data_dir);
            if p.has("--json") {
                println!(
                    "{}",
                    serde_json::json!({
                        "paused": ws.privacy.paused,
                        "exclude_passwords": ws.privacy.exclude_passwords,
                        "retention_days": ws.privacy.retention_days,
                        "total_clips": ws.clips.len(),
                        "pinned": ws.count_pinned(),
                        "collections": ws.collections.len(),
                        "autostart_enabled": autostart_enabled,
                        "daemon_running": daemon_running
                    })
                );
            } else {
                let state = if ws.privacy.paused {
                    "Paused"
                } else {
                    "Capturing"
                };
                println!(
                    "{state} ({} clips, {} pinned, passwords excluded: {}, background at boot: {}, daemon running: {})",
                    ws.clips.len(),
                    ws.count_pinned(),
                    ws.privacy.exclude_passwords,
                    autostart_enabled,
                    daemon_running
                );
            }
            Ok(())
        }
        "watch-daemon" => {
            let p = ParsedArgs::parse(args, &["--data-dir", "--max-secs"], &[])?;
            let data_dir = resolve_data_dir(&p)?;
            let max_dur = match p.val("--max-secs") {
                Some(raw) => {
                    let secs = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --max-secs '{raw}'"))?;
                    Some(std::time::Duration::from_secs(secs))
                }
                None => None,
            };
            run_watch_daemon(&data_dir, max_dur)
        }
        "autostart-status" => {
            let p = ParsedArgs::parse(args, &["--data-dir"], &["--json"])?;
            let data_dir = resolve_data_dir(&p)?;
            let launch_dir = default_boot_launch_dir();
            let enabled = is_autostart_enabled_in(&launch_dir);
            let running = is_daemon_running(&data_dir);
            let script_path = autostart_script_path_in(&launch_dir);
            if p.has("--json") {
                println!(
                    "{}",
                    serde_json::json!({
                        "autostart_enabled": enabled,
                        "daemon_running": running,
                        "script_path": script_path.to_string_lossy()
                    })
                );
            } else {
                println!(
                    "Background capture at boot: {} (daemon running: {}, script: {})",
                    if enabled { "enabled" } else { "disabled" },
                    running,
                    script_path.display()
                );
            }
            Ok(())
        }
        other => Err(format!("unknown command '{other}'")),
    }
}
