// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Hardened local storage for clipboard history (`history.json`) and PNG images
//! (`images/<hash>.png`), with cross-process advisory file locking, PNG
//! decompression bomb limits, deduplication, privacy filtering, retention
//! pruning, and safe orphan image garbage collection.

use crate::classify::looks_like_secret;
use crate::fs_util::{
    acquire_dir_lock, atomic_write_private, ensure_private_dir, is_safe_image_filename,
    now_unix_secs, read_file_capped, read_file_capped_opt, sanitize_display_text, sha256_hex,
};
use crate::model::{
    COLLECTION_PALETTE, ClipEntry, ClipKind, ClipboardWorkspace, SnippetCollection,
};
use image::{ImageFormat, ImageReader, Limits};
use std::collections::HashSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const MAX_HISTORY_JSON_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TEXT_CLIP_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PNG_CLIP_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_IMAGE_DIM: u32 = 8192;
pub const MAX_IMAGE_PIXELS: u64 = 16 * 1024 * 1024;
pub const MAX_IMAGE_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
pub const MAX_COLLECTIONS: usize = 64;

/// Decodes a PNG safely with explicit dimension, pixel-count, and memory limits
/// before allocating pixel buffers (preventing PNG decompression bombs).
pub fn decode_png_safely(png_bytes: &[u8]) -> Result<image::DynamicImage, String> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_PNG_CLIP_BYTES {
        return Err("PNG payload size out of bounds".to_string());
    }
    let mut reader = ImageReader::with_format(Cursor::new(png_bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC);
    reader.limits(limits.clone());

    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| format!("invalid PNG header: {e}"))?;
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIM
        || h > MAX_IMAGE_DIM
        || u64::from(w).saturating_mul(u64::from(h)) > MAX_IMAGE_PIXELS
    {
        return Err(format!("PNG dimensions {w}x{h} out of allowed bounds"));
    }

    let mut decode_reader = ImageReader::with_format(Cursor::new(png_bytes), ImageFormat::Png);
    decode_reader.limits(limits);
    decode_reader
        .decode()
        .map_err(|e| format!("invalid PNG image data: {e}"))
}

#[derive(Debug, Clone)]
pub struct ClipboardStore {
    data_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOutcome {
    Recorded(String),
    Promoted(String),
    SkippedPaused,
    SkippedSecret,
    SkippedExcludedApp,
    SkippedEmpty,
}

impl ClipboardStore {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn history_path(&self) -> PathBuf {
        self.data_dir.join("history.json")
    }

    pub fn images_dir(&self) -> PathBuf {
        self.data_dir.join("images")
    }

    pub fn image_path(&self, file_name: &str) -> Option<PathBuf> {
        if !is_safe_image_filename(file_name) {
            return None;
        }
        Some(self.images_dir().join(file_name))
    }

    /// Cheap change-detection stamp `(mtime, byte_len)` for `history.json`.
    pub fn history_stamp(&self) -> Option<(SystemTime, u64)> {
        let meta = fs::symlink_metadata(self.history_path()).ok()?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return None;
        }
        Some((meta.modified().ok()?, meta.len()))
    }

    /// Runs a locked read-modify-write transaction against `history.json` so
    /// GUI, Control Center widget, CLI, and SpotLight never race or lose updates.
    pub fn update_locked<T, F>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce(&mut ClipboardWorkspace) -> Result<T, String>,
    {
        let _guard = acquire_dir_lock(&self.data_dir, ".history.lock")?;
        let mut ws = self.load_unlocked()?;
        let out = f(&mut ws)?;
        self.save_unlocked(&mut ws)?;
        Ok(out)
    }

    pub fn load(&self) -> Result<ClipboardWorkspace, String> {
        if let Ok(meta) = fs::symlink_metadata(&self.data_dir)
            && meta.is_dir()
            && !meta.file_type().is_symlink()
        {
            let _guard = acquire_dir_lock(&self.data_dir, ".history.lock")?;
            return self.load_unlocked();
        }
        self.load_unlocked()
    }

    fn load_unlocked(&self) -> Result<ClipboardWorkspace, String> {
        let path = self.history_path();
        let Some(raw) = read_file_capped_opt(&path, MAX_HISTORY_JSON_BYTES)? else {
            return Ok(ClipboardWorkspace::default());
        };
        let mut ws: ClipboardWorkspace = serde_json::from_slice(&raw)
            .map_err(|e| format!("corrupt clipboard history: {e}"))?;
        if ws.collections.is_empty() {
            ws.collections = crate::model::default_collections();
        }
        for col in &mut ws.collections {
            col.name = sanitize_display_text(&col.name, false);
        }
        for c in &mut ws.clips {
            if let Some(ref f) = c.image_file
                && !is_safe_image_filename(f)
            {
                c.image_file = None;
            }
            if let Some(ref mut src) = c.source_app {
                *src = sanitize_display_text(src, false);
            }
            if let Some(ref mut title) = c.snippet_title {
                *title = sanitize_display_text(title, false);
            }
        }
        Ok(ws)
    }

    pub fn save(&self, ws: &ClipboardWorkspace) -> Result<(), String> {
        let _guard = acquire_dir_lock(&self.data_dir, ".history.lock")?;
        let mut copy = ws.clone();
        self.save_unlocked(&mut copy)
    }

    fn save_unlocked(&self, ws: &mut ClipboardWorkspace) -> Result<(), String> {
        ensure_private_dir(&self.data_dir)?;
        let mut bytes = serde_json::to_vec_pretty(ws)
            .map_err(|e| format!("failed to serialize history: {e}"))?;
        // Prevent self-DoS where writing > MAX_HISTORY_JSON_BYTES bricks subsequent loads
        while bytes.len() > MAX_HISTORY_JSON_BYTES {
            if let Some(idx) = ws.clips.iter().rposition(|c| !c.pinned && !c.is_snippet()) {
                ws.clips.remove(idx);
                bytes = serde_json::to_vec_pretty(ws)
                    .map_err(|e| format!("failed to serialize history: {e}"))?;
            } else {
                return Err(format!(
                    "clipboard history exceeds {} byte storage limit",
                    MAX_HISTORY_JSON_BYTES
                ));
            }
        }
        atomic_write_private(&self.history_path(), &bytes)?;
        self.gc_orphan_images(ws);
        Ok(())
    }

    /// Records a plain-text clip respecting pause state, excluded apps, secret filter,
    /// deduplication (promoting to top), and retention policy.
    pub fn record_text(
        &self,
        ws: &mut ClipboardWorkspace,
        text: &str,
        source_app: Option<&str>,
        force: bool,
        now: u64,
    ) -> Result<RecordOutcome, String> {
        let _guard = acquire_dir_lock(&self.data_dir, ".history.lock")?;
        let out = self.record_text_in_mem(ws, text, source_app, force, now)?;
        if matches!(out, RecordOutcome::Recorded(_) | RecordOutcome::Promoted(_)) {
            self.save_unlocked(ws)?;
        }
        Ok(out)
    }

    pub fn record_text_in_mem(
        &self,
        ws: &mut ClipboardWorkspace,
        text: &str,
        source_app: Option<&str>,
        force: bool,
        now: u64,
    ) -> Result<RecordOutcome, String> {
        if text.trim().is_empty() {
            return Ok(RecordOutcome::SkippedEmpty);
        }
        if text.len() > MAX_TEXT_CLIP_BYTES {
            return Err(format!(
                "text clip exceeds {} byte limit",
                MAX_TEXT_CLIP_BYTES
            ));
        }
        if !force {
            if ws.privacy.paused {
                return Ok(RecordOutcome::SkippedPaused);
            }
            if let Some(app) = source_app
                && ws
                    .privacy
                    .excluded_apps
                    .iter()
                    .any(|ex| ex.eq_ignore_ascii_case(app.trim()))
            {
                return Ok(RecordOutcome::SkippedExcludedApp);
            }
            if ws.privacy.exclude_passwords && looks_like_secret(text) {
                return Ok(RecordOutcome::SkippedSecret);
            }
        }

        let entry = ClipEntry::new_text(text.to_string(), source_app.map(str::to_string), now);
        if let Some(pos) = ws
            .clips
            .iter()
            .position(|c| c.content_hash == entry.content_hash && !c.is_snippet())
        {
            let mut existing = ws.clips.remove(pos);
            existing.created_at = now;
            if existing.source_app.is_none() {
                existing.source_app = entry.source_app;
            }
            let id = existing.id.clone();
            ws.clips.insert(0, existing);
            self.prune_retention(ws, now);
            return Ok(RecordOutcome::Promoted(id));
        }

        let id = entry.id.clone();
        ws.clips.insert(0, entry);
        self.prune_retention(ws, now);
        Ok(RecordOutcome::Recorded(id))
    }

    /// Validates and records a PNG image clip on disk (`0o600`), guarded against
    /// decompression bombs.
    pub fn record_png(
        &self,
        ws: &mut ClipboardWorkspace,
        png_bytes: &[u8],
        label: Option<&str>,
        source_app: Option<&str>,
        force: bool,
        now: u64,
    ) -> Result<RecordOutcome, String> {
        let _guard = acquire_dir_lock(&self.data_dir, ".history.lock")?;
        let out = self.record_png_in_mem(ws, png_bytes, label, source_app, force, now)?;
        if matches!(out, RecordOutcome::Recorded(_) | RecordOutcome::Promoted(_)) {
            self.save_unlocked(ws)?;
        }
        Ok(out)
    }

    /// Validates and records a PNG image clip into `ws` and `images/<hash>.png`
    /// (caller must already hold `.history.lock`, e.g. inside `update_locked`).
    pub fn record_png_in_mem(
        &self,
        ws: &mut ClipboardWorkspace,
        png_bytes: &[u8],
        label: Option<&str>,
        source_app: Option<&str>,
        force: bool,
        now: u64,
    ) -> Result<RecordOutcome, String> {
        if png_bytes.is_empty() {
            return Ok(RecordOutcome::SkippedEmpty);
        }
        if png_bytes.len() > MAX_PNG_CLIP_BYTES {
            return Err(format!(
                "PNG clip exceeds {} byte limit",
                MAX_PNG_CLIP_BYTES
            ));
        }
        if !force {
            if ws.privacy.paused {
                return Ok(RecordOutcome::SkippedPaused);
            }
            if let Some(app) = source_app
                && ws
                    .privacy
                    .excluded_apps
                    .iter()
                    .any(|ex| ex.eq_ignore_ascii_case(app.trim()))
            {
                return Ok(RecordOutcome::SkippedExcludedApp);
            }
        }

        let img = decode_png_safely(png_bytes)?;
        let (w, h) = (img.width(), img.height());

        let hash = sha256_hex(png_bytes);
        let file_name = format!("{}.png", &hash[..16]);

        ensure_private_dir(&self.images_dir())?;
        let dest = self.images_dir().join(&file_name);

        if let Some(pos) = ws
            .clips
            .iter()
            .position(|c| c.content_hash == hash && c.kind == ClipKind::Image)
        {
            if !crate::fs_util::is_regular_file_nofollow(&dest) {
                atomic_write_private(&dest, png_bytes)?;
            }
            let mut existing = ws.clips.remove(pos);
            existing.created_at = now;
            existing.image_file = Some(file_name);
            let id = existing.id.clone();
            ws.clips.insert(0, existing);
            self.prune_retention(ws, now);
            return Ok(RecordOutcome::Promoted(id));
        }

        atomic_write_private(&dest, png_bytes)?;

        let clean_label = label
            .map(|l| sanitize_display_text(l.trim(), false))
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| format!("Image {w}×{h}.png"));

        let id = format!("img-{}", &hash[..12]);
        ws.clips.insert(
            0,
            ClipEntry {
                id: id.clone(),
                kind: ClipKind::Image,
                text: clean_label,
                image_file: Some(file_name),
                image_width: Some(w),
                image_height: Some(h),
                image_bytes: Some(png_bytes.len()),
                source_app: source_app.map(|s| sanitize_display_text(s, false)),
                created_at: now,
                pinned: false,
                snippet_collection: None,
                snippet_title: None,
                content_hash: hash,
            },
        );
        self.prune_retention(ws, now);
        Ok(RecordOutcome::Recorded(id))
    }

    pub fn read_image_bytes(&self, entry: &ClipEntry) -> Result<Vec<u8>, String> {
        let file_name = entry
            .image_file
            .as_deref()
            .ok_or_else(|| "clip has no backing image file".to_string())?;
        let path = self
            .image_path(file_name)
            .ok_or_else(|| "invalid image filename".to_string())?;
        read_file_capped(&path, MAX_PNG_CLIP_BYTES)
    }

    pub fn add_snippet(
        &self,
        ws: &mut ClipboardWorkspace,
        title: String,
        body: String,
        collection_id: String,
        now: u64,
    ) -> Result<ClipEntry, String> {
        if body.len() > MAX_TEXT_CLIP_BYTES {
            return Err(format!(
                "snippet exceeds {} byte limit",
                MAX_TEXT_CLIP_BYTES
            ));
        }
        if !ws.has_collection(&collection_id) {
            return Err(format!("unknown collection '{collection_id}'"));
        }
        let snip = ClipEntry::new_snippet(title, body, collection_id, now)?;
        let _guard = acquire_dir_lock(&self.data_dir, ".history.lock")?;
        if let Some(pos) = ws.clips.iter().position(|c| c.id == snip.id) {
            ws.clips.remove(pos);
        }
        ws.clips.insert(0, snip.clone());
        self.save_unlocked(ws)?;
        Ok(snip)
    }

    pub fn add_collection(
        &self,
        ws: &mut ClipboardWorkspace,
        name: &str,
    ) -> Result<SnippetCollection, String> {
        let clean = sanitize_display_text(name.trim(), false);
        if clean.is_empty() {
            return Err("collection name cannot be empty".to_string());
        }
        if ws.collections.len() >= MAX_COLLECTIONS {
            return Err(format!("maximum of {MAX_COLLECTIONS} collections reached"));
        }
        if ws
            .collections
            .iter()
            .any(|c| c.name.to_lowercase() == clean.to_lowercase())
        {
            return Err(format!("collection '{clean}' already exists"));
        }
        let color = COLLECTION_PALETTE[ws.collections.len() % COLLECTION_PALETTE.len()];
        let mut salt = 0u32;
        let id = loop {
            let hash = sha256_hex(format!("col:{clean}:{}:{salt}", now_unix_secs()).as_bytes());
            let cand = format!("col-{}", &hash[..10]);
            if !ws.has_collection(&cand) {
                break cand;
            }
            salt += 1;
        };
        let col = SnippetCollection {
            id,
            name: clean,
            color_hex: color.to_string(),
        };
        let _guard = acquire_dir_lock(&self.data_dir, ".history.lock")?;
        ws.collections.push(col.clone());
        self.save_unlocked(ws)?;
        Ok(col)
    }

    pub fn clear_history(
        &self,
        ws: &mut ClipboardWorkspace,
        include_pinned: bool,
    ) -> Result<usize, String> {
        let _guard = acquire_dir_lock(&self.data_dir, ".history.lock")?;
        let before = ws.clips.len();
        if include_pinned {
            ws.clips.clear();
        } else {
            ws.clips.retain(|c| c.pinned || c.is_snippet());
        }
        let removed = before.saturating_sub(ws.clips.len());
        self.save_unlocked(ws)?;
        Ok(removed)
    }

    pub fn prune_retention(&self, ws: &mut ClipboardWorkspace, now: u64) {
        let cutoff = now.saturating_sub(u64::from(ws.privacy.retention_days.max(1)) * 86_400);
        ws.clips
            .retain(|c| c.pinned || c.is_snippet() || c.created_at >= cutoff);

        // Sort newest-first before applying max_items cap so newly promoted clips are never evicted
        ws.clips.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });

        let max_items = ws.privacy.max_items.clamp(20, 5000);
        let mut unpinned_seen = 0usize;
        ws.clips.retain(|c| {
            if c.pinned || c.is_snippet() {
                true
            } else {
                unpinned_seen += 1;
                unpinned_seen <= max_items
            }
        });
    }

    fn gc_orphan_images(&self, ws: &ClipboardWorkspace) {
        let img_dir = self.images_dir();
        let Ok(dir_meta) = fs::symlink_metadata(&img_dir) else {
            return;
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return;
        }
        let Ok(entries) = fs::read_dir(&img_dir) else {
            return;
        };
        let live: HashSet<&str> = ws
            .clips
            .iter()
            .filter_map(|c| c.image_file.as_deref())
            .collect();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if is_safe_image_filename(name_str) && !live.contains(name_str) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    fn make_tiny_png() -> Vec<u8> {
        let img = ImageBuffer::from_pixel(4, 4, Rgba([255u8, 203, 0, 255]));
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        out
    }

    #[test]
    fn store_deduplicates_filters_secrets_and_gcs_images() {
        let dir = std::env::temp_dir().join("renku_clip_store_test");
        let _ = fs::remove_dir_all(&dir);
        let store = ClipboardStore::new(dir.clone());
        let mut ws = store.load().unwrap();

        assert_eq!(
            store
                .record_text(&mut ws, "K9#mP2!vQ8$zL4@wX1", None, false, 1000)
                .unwrap(),
            RecordOutcome::SkippedSecret
        );
        assert_eq!(
            store
                .record_text(&mut ws, "regular text", Some("Passwords"), false, 1000)
                .unwrap(),
            RecordOutcome::SkippedExcludedApp
        );

        let r1 = store
            .record_text(&mut ws, "cargo test --locked", Some("Terminal"), false, 1000)
            .unwrap();
        let id = match r1 {
            RecordOutcome::Recorded(id) => id,
            other => panic!("expected Recorded, got {other:?}"),
        };
        let r2 = store
            .record_text(&mut ws, "cargo test --locked", Some("Terminal"), false, 2000)
            .unwrap();
        assert_eq!(r2, RecordOutcome::Promoted(id));
        assert_eq!(ws.clips.len(), 1);
        assert_eq!(ws.clips[0].created_at, 2000);

        let png = make_tiny_png();
        let img_res = store
            .record_png(&mut ws, &png, Some("Swatch.png"), Some("Capture"), false, 2100)
            .unwrap();
        assert!(matches!(img_res, RecordOutcome::Recorded(_)));
        let img_entry = ws.clips.iter().find(|c| c.kind == ClipKind::Image).unwrap();
        let img_file = img_entry.image_file.clone().unwrap();
        assert!(store.image_path(&img_file).unwrap().exists());
        assert_eq!(store.read_image_bytes(img_entry).unwrap(), png);

        let removed = store.clear_history(&mut ws, false).unwrap();
        assert_eq!(removed, 2);
        assert!(!store.image_path(&img_file).unwrap().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn promoted_clip_survives_max_items_retention_pruning() {
        let dir = std::env::temp_dir().join("renku_clip_promote_retention_test");
        let _ = fs::remove_dir_all(&dir);
        let store = ClipboardStore::new(dir.clone());
        let mut ws = store.load().unwrap();
        ws.privacy.max_items = 20;

        for i in 0..20u64 {
            store
                .record_text(&mut ws, &format!("entry-{i}"), None, false, 1000 + i)
                .unwrap();
        }
        // Re-copy oldest entry ("entry-0") -> promoted to newest timestamp
        let res = store
            .record_text(&mut ws, "entry-0", None, false, 5000)
            .unwrap();
        assert!(matches!(res, RecordOutcome::Promoted(_)));
        // Add one more new entry -> entry-1 (now oldest) should be evicted, NOT entry-0!
        store
            .record_text(&mut ws, "entry-20", None, false, 5001)
            .unwrap();
        assert_eq!(ws.clips.len(), 20);
        assert!(ws.clips.iter().any(|c| c.text == "entry-0"));
        assert!(!ws.clips.iter().any(|c| c.text == "entry-1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn paused_mode_blocks_auto_capture_but_preserves_pinned_on_clear() {
        let dir = std::env::temp_dir().join("renku_clip_pause_test");
        let _ = fs::remove_dir_all(&dir);
        let store = ClipboardStore::new(dir.clone());
        let mut ws = store.load().unwrap();

        store
            .record_text(&mut ws, "#FFCB00", None, false, 1000)
            .unwrap();
        ws.clips[0].pinned = true;
        ws.privacy.paused = true;
        store.save(&ws).unwrap();

        assert_eq!(
            store
                .record_text(&mut ws, "ignored while paused", None, false, 1100)
                .unwrap(),
            RecordOutcome::SkippedPaused
        );

        let removed = store.clear_history(&mut ws, false).unwrap();
        assert_eq!(removed, 0);
        assert_eq!(ws.clips.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_collection_names_rejected_and_update_text_reclassifies() {
        let dir = std::env::temp_dir().join("renku_clip_col_reclass_test");
        let _ = fs::remove_dir_all(&dir);
        let store = ClipboardStore::new(dir.clone());
        let mut ws = store.load().unwrap();

        store.add_collection(&mut ws, "DevOps").unwrap();
        assert!(store.add_collection(&mut ws, "devops").is_err());

        let mut clip = ClipEntry::new_text("hello world".to_string(), None, 100);
        assert_eq!(clip.kind, ClipKind::Text);
        clip.update_text("#FFCB00".to_string()).unwrap();
        assert_eq!(clip.kind, ClipKind::Color);
        assert_eq!(clip.content_hash, ClipEntry::text_content_hash("#FFCB00"));
        let _ = fs::remove_dir_all(&dir);
    }
}
