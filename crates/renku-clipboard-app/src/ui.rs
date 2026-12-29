// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native BeOS-style GPUI UI for **RenkuClipboard**:
//! - `WindowMode::Main`: 3-pane Clipboard History & Snippets Manager
//! - `WindowMode::QuickPaste`: Compact `Alt+Shift+V` floating picker

use crate::icons::{ClipIcon, clip_icon_image};
use crate::shortcuts::install_clipboard_shortcuts;
use gpui::{
    AnyElement, Context, Div, FocusHandle, Focusable, ImageSource, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Render, RenderImage,
    ScrollDelta, ScrollEvent, SharedString, Stateful, Styled, Window, div, img, px, rgb, rgba,
};
use renku_clipboard_core::classify::parse_color;
use renku_clipboard_core::fs_util::{
    default_data_dir, now_unix_secs, prefix_utf8_bytes, read_file_capped, sanitize_display_text,
    sha256_hex, truncate_chars,
};
use renku_clipboard_core::i18n::Catalog;
use renku_clipboard_core::model::{
    ClipEntry, ClipKind, ClipboardWorkspace, DEFAULT_COLLECTION_ID, SidebarFilter,
    format_relative_age,
};
use renku_clipboard_core::store::{
    ClipboardStore, MAX_TEXT_CLIP_BYTES, RecordOutcome, decode_png_safely,
};
use renku_clipboard_core::transforms::{QuickTransform, apply_transform};
use renku_clipboard_sys::{
    NativeClipboardData, clipboard_read, clipboard_system_count, clipboard_write_png,
    clipboard_write_text,
};
use renku_kit::{
    HaikuTheme, MenuBarState, MenuItem, TopMenu, drain_evicted_aa_images, renku_menu_bar_backdrop,
    renku_menu_bar_interactive, renku_popup_menu_items,
};
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const MAX_FEED_RENDER_ROWS: usize = 200;
const FEED_VISIBLE_WINDOW: usize = 12;
const MAX_DISPLAY_SANITIZE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Main,
    QuickPaste,
}

#[derive(Debug, Clone)]
pub struct ClipboardLaunchConfig {
    pub mode: WindowMode,
    pub data_dir: Option<PathBuf>,
    pub demo_mode: bool,
    pub e2e_actions_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppCmd {
    NewSnippet,
    AddCollection,
    ToggleQuickPasteMode,
    InstallGlobalShortcut,
    Quit,
    CopySelected,
    CopySelectedPlain,
    EditSelected,
    TogglePinSelected,
    SaveSelectedAsSnippet,
    DeleteSelected,
    TogglePause,
    ClearUnpinned,
    ClearAll,
    OpenPrivacyModal,
    FocusSearch,
    FilterAll,
    FilterPinned,
    FilterImages,
    FilterLinks,
    FilterCode,
    FilterColors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusField {
    None,
    Search,
    SnippetTitle,
    SnippetBody,
    EditClipText,
    CollectionName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModalKind {
    None,
    NewSnippet {
        title: String,
        body: String,
        collection_id: String,
        editing_clip_id: Option<String>,
        error: Option<String>,
    },
    EditText {
        clip_id: String,
        text: String,
        error: Option<String>,
    },
    AddCollection {
        name: String,
        error: Option<String>,
    },
    Privacy,
}

#[derive(Debug, Clone)]
struct ContextMenuState {
    x: f32,
    y: f32,
    clip_id: String,
}

#[derive(Debug, Clone)]
struct CachedPng {
    render_image: Arc<RenderImage>,
    last_used: u64,
}

pub struct ClipboardView {
    theme: HaikuTheme,
    catalog: Catalog,
    focus_handle: FocusHandle,
    mode: WindowMode,
    demo_mode: bool,
    store: ClipboardStore,
    ws: ClipboardWorkspace,
    last_history_stamp: Option<(SystemTime, u64)>,
    filter: SidebarFilter,
    search_query: String,
    selected_clip_id: Option<String>,
    feed_scroll_offset: usize,
    focus_field: FocusField,
    menu_state: MenuBarState,
    menu_cmds: Vec<Vec<Option<AppCmd>>>,
    context_menu: Option<ContextMenuState>,
    modal: ModalKind,
    status_toast: Option<String>,
    last_sys_count: Option<u32>,
    last_written_hash: Option<String>,
    image_cache: HashMap<String, CachedPng>,
    image_lru_tick: u64,
    evicted_images: Vec<Arc<RenderImage>>,
    now_secs: u64,
}

fn lerp_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |ca: u32, cb: u32| -> u32 {
        ((ca as f32) + ((cb as f32) - (ca as f32)) * t)
            .round()
            .clamp(0.0, 255.0) as u32
    };
    let r = mix((a >> 16) & 0xff, (b >> 16) & 0xff);
    let g = mix((a >> 8) & 0xff, (b >> 8) & 0xff);
    let bl = mix(a & 0xff, b & 0xff);
    (r << 16) | (g << 8) | bl
}

impl ClipboardView {
    pub fn new(
        theme: HaikuTheme,
        catalog: Catalog,
        cfg: ClipboardLaunchConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let data_dir = cfg.data_dir.unwrap_or_else(default_data_dir);
        let store = ClipboardStore::new(data_dir);
        let now_secs = now_unix_secs();

        let (ws, stamp) = if cfg.demo_mode {
            (ClipboardWorkspace::demo(now_secs), None)
        } else {
            (store.load().unwrap_or_default(), store.history_stamp())
        };

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let mut view = Self {
            theme,
            catalog,
            focus_handle,
            mode: cfg.mode,
            demo_mode: cfg.demo_mode,
            store,
            ws,
            last_history_stamp: stamp,
            filter: SidebarFilter::All,
            search_query: String::new(),
            selected_clip_id: None,
            feed_scroll_offset: 0,
            focus_field: if cfg.mode == WindowMode::QuickPaste {
                FocusField::Search
            } else {
                FocusField::None
            },
            menu_state: MenuBarState::new(Vec::new()),
            menu_cmds: Vec::new(),
            context_menu: None,
            modal: ModalKind::None,
            status_toast: None,
            last_sys_count: clipboard_system_count(),
            last_written_hash: None,
            image_cache: HashMap::new(),
            image_lru_tick: 0,
            evicted_images: Vec::new(),
            now_secs,
        };

        let visible = view.visible_clip_ids();
        if cfg.demo_mode && visible.len() >= 2 {
            view.selected_clip_id = Some(visible[1].clone());
        } else {
            view.selected_clip_id = visible.first().cloned();
        }
        view.rebuild_menus();

        if let Some(actions_path) = cfg.e2e_actions_path {
            view.apply_e2e_actions(&actions_path);
        }

        // Only spawn background clipboard poller in Main window (avoid racing with QuickPaste)
        if !cfg.demo_mode && cfg.mode == WindowMode::Main {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(350))
                        .await;
                    let keep_going = this
                        .update(cx, |v, cx| {
                            v.poll_system_clipboard(cx);
                        })
                        .is_ok();
                    if !keep_going {
                        break;
                    }
                }
            })
            .detach();
        }

        view
    }

    fn tr<'a>(&'a self, key: &'a str) -> &'a str {
        self.catalog.tr(key)
    }

    fn format_age(&self, created_at: u64) -> String {
        let raw = format_relative_age(created_at, self.now_secs);
        if raw == "Just now" {
            self.tr("Just now").to_string()
        } else {
            raw
        }
    }

    fn is_dark(&self) -> bool {
        let bg = self.theme.panel_bg;
        let r = (bg >> 16) & 0xff;
        let g = (bg >> 8) & 0xff;
        let b = bg & 0xff;
        (r * 299 + g * 587 + b * 114) / 1000 < 128
    }

    fn ui_scale(&self) -> f32 {
        (self.theme.plain_font_size / 12.0).clamp(1.0, 2.0)
    }

    fn s(&self, v: f32) -> f32 {
        (v * self.ui_scale()).round()
    }

    fn visible_clip_ids(&self) -> Vec<String> {
        self.ws
            .filtered_clips(&self.filter, &self.search_query)
            .into_iter()
            .take(MAX_FEED_RENDER_ROWS)
            .map(|c| c.id.clone())
            .collect()
    }

    fn selected_clip(&self) -> Option<&ClipEntry> {
        let id = self.selected_clip_id.as_deref()?;
        self.ws.clips.iter().find(|c| c.id == id)
    }

    fn ensure_valid_selection(&mut self) {
        let ids = self.visible_clip_ids();
        if let Some(ref cur) = self.selected_clip_id
            && let Some(pos) = ids.iter().position(|id| id == cur)
        {
            self.ensure_pos_visible(pos, ids.len());
            return;
        }
        self.selected_clip_id = ids.first().cloned();
        self.feed_scroll_offset = 0;
    }

    fn ensure_pos_visible(&mut self, pos: usize, total: usize) {
        if pos < self.feed_scroll_offset {
            self.feed_scroll_offset = pos;
        } else if pos >= self.feed_scroll_offset + FEED_VISIBLE_WINDOW {
            self.feed_scroll_offset = pos + 1 - FEED_VISIBLE_WINDOW;
        }
        let max_off = total.saturating_sub(FEED_VISIBLE_WINDOW);
        if self.feed_scroll_offset > max_off {
            self.feed_scroll_offset = max_off;
        }
    }

    fn prune_image_cache(&mut self) {
        let live: HashSet<String> = self
            .ws
            .clips
            .iter()
            .filter_map(|c| c.image_file.clone())
            .collect();
        let stale: Vec<String> = self
            .image_cache
            .keys()
            .filter(|k| !live.contains(*k))
            .cloned()
            .collect();
        for k in stale {
            if let Some(removed) = self.image_cache.remove(&k) {
                self.evicted_images.push(removed.render_image);
            }
        }
    }

    fn reload_if_changed_on_disk(&mut self) -> bool {
        if self.demo_mode {
            return false;
        }
        let cur_stamp = self.store.history_stamp();
        if cur_stamp == self.last_history_stamp {
            return false;
        }
        if let Ok(fresh) = self.store.load() {
            self.ws = fresh;
            self.last_history_stamp = cur_stamp;
            self.prune_image_cache();
            self.ensure_valid_selection();
            self.rebuild_menus();
            return true;
        }
        false
    }

    fn persist_ws(&mut self) {
        if !self.demo_mode && self.store.save(&self.ws).is_ok() {
            self.last_history_stamp = self.store.history_stamp();
        }
        self.prune_image_cache();
    }

    fn poll_system_clipboard(&mut self, cx: &mut Context<Self>) {
        self.now_secs = now_unix_secs();
        let reloaded = self.reload_if_changed_on_disk();
        let Some(cur_count) = clipboard_system_count() else {
            if reloaded {
                cx.notify();
            }
            return;
        };
        if self.last_sys_count == Some(cur_count) {
            if reloaded {
                cx.notify();
            }
            return;
        }
        self.last_sys_count = Some(cur_count);
        if self.ws.privacy.paused {
            if reloaded {
                cx.notify();
            }
            return;
        }
        let Some(snap) = clipboard_read() else {
            if reloaded {
                cx.notify();
            }
            return;
        };
        match snap {
            NativeClipboardData::Empty | NativeClipboardData::Concealed => {
                self.last_written_hash = None;
            }
            NativeClipboardData::Text { text, source_app } => {
                let h = ClipEntry::text_content_hash(&text);
                if self.last_written_hash.as_deref() == Some(h.as_str()) {
                    // Consume single self-write echo so future copies of same text still promote
                    self.last_written_hash = None;
                    return;
                }
                self.last_written_hash = None;
                if let Ok(RecordOutcome::Recorded(id) | RecordOutcome::Promoted(id)) =
                    self.store.record_text(
                        &mut self.ws,
                        &text,
                        source_app.as_deref(),
                        false,
                        self.now_secs,
                    )
                {
                    self.last_history_stamp = self.store.history_stamp();
                    self.selected_clip_id = Some(id);
                    self.feed_scroll_offset = 0;
                    self.prune_image_cache();
                    self.rebuild_menus();
                    cx.notify();
                    return;
                }
            }
            NativeClipboardData::Png { bytes, source_app } => {
                let h = sha256_hex(&bytes);
                if self.last_written_hash.as_deref() == Some(h.as_str()) {
                    self.last_written_hash = None;
                    return;
                }
                self.last_written_hash = None;
                if let Ok(RecordOutcome::Recorded(id) | RecordOutcome::Promoted(id)) =
                    self.store.record_png(
                        &mut self.ws,
                        &bytes,
                        None,
                        source_app.as_deref(),
                        false,
                        self.now_secs,
                    )
                {
                    self.last_history_stamp = self.store.history_stamp();
                    self.selected_clip_id = Some(id);
                    self.feed_scroll_offset = 0;
                    self.prune_image_cache();
                    self.rebuild_menus();
                    cx.notify();
                    return;
                }
            }
        }
        if reloaded {
            cx.notify();
        }
    }

    fn copy_text_to_system(&mut self, text: &str, plain: bool, cx: &mut Context<Self>) {
        let final_text = if plain {
            apply_transform(text, QuickTransform::StripFormatting)
                .unwrap_or_else(|_| text.to_string())
        } else {
            text.to_string()
        };
        self.last_written_hash = Some(ClipEntry::text_content_hash(&final_text));
        if cfg!(target_os = "haiku") {
            let _ = clipboard_write_text(&final_text);
        } else {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(final_text));
        }
        self.last_sys_count = clipboard_system_count();
        self.status_toast = Some(
            if plain {
                self.tr("Copied plain text")
            } else {
                self.tr("Copied to clipboard")
            }
            .to_string(),
        );
    }

    fn copy_clip_by_id(&mut self, id: &str, plain: bool, cx: &mut Context<Self>) {
        let Some(clip) = self.ws.clips.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        if clip.kind == ClipKind::Image
            && !plain
            && let Ok(bytes) = self.store.read_image_bytes(&clip)
        {
            self.last_written_hash = Some(sha256_hex(&bytes));
            let _ = clipboard_write_png(&bytes);
            self.last_sys_count = clipboard_system_count();
            self.status_toast = Some(self.tr("Copied to clipboard").to_string());
            return;
        }
        self.copy_text_to_system(&clip.text, plain, cx);
    }

    fn apply_quick_transform(&mut self, op: QuickTransform, cx: &mut Context<Self>) {
        self.reload_if_changed_on_disk();
        let Some(id) = self.selected_clip_id.clone() else {
            return;
        };
        let Some(clip) = self.ws.clips.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        if clip.kind == ClipKind::Image {
            return;
        }
        match apply_transform(&clip.text, op) {
            Ok(transformed) => {
                if transformed.len() > MAX_TEXT_CLIP_BYTES {
                    self.status_toast = Some("Transformed text exceeds limit".to_string());
                    return;
                }
                if let Some(target) = self.ws.clips.iter_mut().find(|c| c.id == id)
                    && let Err(e) = target.update_text(transformed.clone())
                {
                    self.status_toast = Some(e);
                    return;
                }
                self.persist_ws();
                self.copy_text_to_system(&transformed, false, cx);
                self.status_toast = Some(self.tr("Transformed and copied").to_string());
            }
            Err(e) => {
                self.status_toast = Some(e);
            }
        }
    }

    fn decode_clip_image(&mut self, clip: &ClipEntry) -> Option<Arc<RenderImage>> {
        let file = clip.image_file.as_ref()?;
        self.image_lru_tick = self.image_lru_tick.saturating_add(1);
        let tick = self.image_lru_tick;
        if let Some(hit) = self.image_cache.get_mut(file) {
            hit.last_used = tick;
            return Some(hit.render_image.clone());
        }
        let bytes = self.store.read_image_bytes(clip).ok()?;
        let dyn_img = decode_png_safely(&bytes).ok()?;
        // Downscale to preview size before uploading to GPU atlas (prevents 8K OOM)
        let scaled = dyn_img.thumbnail(520, 300);
        let mut rgba_img = scaled.to_rgba8();
        for px_chunk in rgba_img.as_chunks_mut::<4>().0 {
            px_chunk.swap(0, 2);
        }
        let frame = image::Frame::new(rgba_img);
        let render_image = Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1)));
        if self.image_cache.len() >= 24
            && let Some(lru_k) = self
                .image_cache
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            && let Some(evicted) = self.image_cache.remove(&lru_k)
        {
            self.evicted_images.push(evicted.render_image);
        }
        self.image_cache.insert(
            file.clone(),
            CachedPng {
                render_image: render_image.clone(),
                last_used: tick,
            },
        );
        Some(render_image)
    }

    fn rebuild_menus(&mut self) {
        let sel = self.selected_clip();
        let has_sel = sel.is_some();
        let is_text = sel.is_some_and(|c| c.kind != ClipKind::Image);
        let pause_label = if self.ws.privacy.paused {
            self.tr("Resume Capture")
        } else {
            self.tr("Pause Capture")
        };

        let file_items = vec![
            MenuItem::action(self.tr("New Snippet…")).with_shortcut("Alt+N"),
            MenuItem::action(self.tr("Add Collection…")).with_shortcut("Alt+L"),
            MenuItem::Separator,
            MenuItem::action(self.tr("Open Quick Paste")).with_shortcut("Alt+Shift+V"),
            MenuItem::action(self.tr("Install Global Shortcut (Alt+Shift+V)")),
            MenuItem::Separator,
            MenuItem::action(self.tr("Quit")).with_shortcut("Alt+Q"),
        ];
        let file_cmds = vec![
            Some(AppCmd::NewSnippet),
            Some(AppCmd::AddCollection),
            None,
            Some(AppCmd::ToggleQuickPasteMode),
            Some(AppCmd::InstallGlobalShortcut),
            None,
            Some(AppCmd::Quit),
        ];

        let edit_items = vec![
            MenuItem::action(self.tr("Copy"))
                .with_shortcut("Alt+C")
                .with_enabled(has_sel),
            MenuItem::action(self.tr("Copy as Plain Text"))
                .with_shortcut("Shift+Enter")
                .with_enabled(is_text),
            MenuItem::action(self.tr("Edit Text…"))
                .with_shortcut("Alt+E")
                .with_enabled(is_text),
            MenuItem::Separator,
            MenuItem::action(self.tr("Pin / Unpin"))
                .with_shortcut("Alt+P")
                .with_enabled(has_sel),
            MenuItem::action(self.tr("Save as Snippet…")).with_enabled(is_text),
            MenuItem::Separator,
            MenuItem::action(self.tr("Delete"))
                .with_shortcut("Del")
                .with_enabled(has_sel),
        ];
        let edit_cmds = vec![
            Some(AppCmd::CopySelected),
            Some(AppCmd::CopySelectedPlain),
            Some(AppCmd::EditSelected),
            None,
            Some(AppCmd::TogglePinSelected),
            Some(AppCmd::SaveSelectedAsSnippet),
            None,
            Some(AppCmd::DeleteSelected),
        ];

        let history_items = vec![
            MenuItem::action(self.tr("All Clips")).with_shortcut("Alt+1"),
            MenuItem::action(self.tr("Pinned")).with_shortcut("Alt+2"),
            MenuItem::action(self.tr("Images")).with_shortcut("Alt+3"),
            MenuItem::action(self.tr("Links")).with_shortcut("Alt+4"),
            MenuItem::action(self.tr("Code")).with_shortcut("Alt+5"),
            MenuItem::action(self.tr("Colors")).with_shortcut("Alt+6"),
            MenuItem::Separator,
            MenuItem::action(self.tr("Search clipboard history…")).with_shortcut("Alt+F"),
            MenuItem::Separator,
            MenuItem::action(self.tr("Clear Unpinned History")),
        ];
        let history_cmds = vec![
            Some(AppCmd::FilterAll),
            Some(AppCmd::FilterPinned),
            Some(AppCmd::FilterImages),
            Some(AppCmd::FilterLinks),
            Some(AppCmd::FilterCode),
            Some(AppCmd::FilterColors),
            None,
            Some(AppCmd::FocusSearch),
            None,
            Some(AppCmd::ClearUnpinned),
        ];

        let snippets_items = vec![
            MenuItem::action(self.tr("New Snippet…")).with_shortcut("Alt+N"),
            MenuItem::action(self.tr("Add Collection…")).with_shortcut("Alt+L"),
        ];
        let snippets_cmds = vec![Some(AppCmd::NewSnippet), Some(AppCmd::AddCollection)];

        let privacy_items = vec![
            MenuItem::action(pause_label),
            MenuItem::action(self.tr("Privacy & Retention")),
            MenuItem::Separator,
            MenuItem::action(self.tr("Clear Unpinned History")),
            MenuItem::action(self.tr("Clear All History…")),
        ];
        let privacy_cmds = vec![
            Some(AppCmd::TogglePause),
            Some(AppCmd::OpenPrivacyModal),
            None,
            Some(AppCmd::ClearUnpinned),
            Some(AppCmd::ClearAll),
        ];

        let help_items = vec![
            MenuItem::action(self.tr("Privacy & Retention")),
            MenuItem::action(self.tr("Install Global Shortcut (Alt+Shift+V)")),
        ];
        let help_cmds = vec![
            Some(AppCmd::OpenPrivacyModal),
            Some(AppCmd::InstallGlobalShortcut),
        ];

        let open_menu = self.menu_state.open_menu;
        self.menu_state = MenuBarState::new(vec![
            TopMenu::new(self.tr("File"), file_items),
            TopMenu::new(self.tr("Edit"), edit_items),
            TopMenu::new(self.tr("History"), history_items),
            TopMenu::new(self.tr("Snippets"), snippets_items),
            TopMenu::new(self.tr("Privacy"), privacy_items),
            TopMenu::new(self.tr("Help"), help_items),
        ]);
        self.menu_state.open_menu = open_menu;
        self.menu_cmds = vec![
            file_cmds,
            edit_cmds,
            history_cmds,
            snippets_cmds,
            privacy_cmds,
            help_cmds,
        ];
    }

    fn close_modal(&mut self) {
        self.modal = ModalKind::None;
        self.focus_field = FocusField::None;
    }

    fn dispatch_cmd(&mut self, cmd: AppCmd, cx: &mut Context<Self>) {
        self.menu_state.close();
        self.context_menu = None;
        // Disallow modals in QuickPaste mode so keyboard focus can never get trapped
        if self.mode == WindowMode::QuickPaste
            && matches!(
                cmd,
                AppCmd::NewSnippet
                    | AppCmd::AddCollection
                    | AppCmd::EditSelected
                    | AppCmd::SaveSelectedAsSnippet
                    | AppCmd::OpenPrivacyModal
            )
        {
            return;
        }
        self.reload_if_changed_on_disk();

        match cmd {
            AppCmd::NewSnippet => {
                let col_id = self
                    .ws
                    .collections
                    .first()
                    .map(|c| c.id.clone())
                    .unwrap_or_else(|| DEFAULT_COLLECTION_ID.to_string());
                self.modal = ModalKind::NewSnippet {
                    title: String::new(),
                    body: String::new(),
                    collection_id: col_id,
                    editing_clip_id: None,
                    error: None,
                };
                self.focus_field = FocusField::SnippetTitle;
            }
            AppCmd::AddCollection => {
                self.modal = ModalKind::AddCollection {
                    name: String::new(),
                    error: None,
                };
                self.focus_field = FocusField::CollectionName;
            }
            AppCmd::ToggleQuickPasteMode => {
                self.close_modal();
                self.mode = match self.mode {
                    WindowMode::Main => WindowMode::QuickPaste,
                    WindowMode::QuickPaste => WindowMode::Main,
                };
                if self.mode == WindowMode::QuickPaste {
                    self.focus_field = FocusField::Search;
                }
            }
            AppCmd::InstallGlobalShortcut => match install_clipboard_shortcuts() {
                Ok(msgs) => {
                    self.status_toast = msgs.into_iter().next();
                }
                Err(e) => {
                    self.status_toast = Some(e);
                }
            },
            AppCmd::Quit => cx.quit(),
            AppCmd::CopySelected => {
                if let Some(id) = self.selected_clip_id.clone() {
                    self.copy_clip_by_id(&id, false, cx);
                }
            }
            AppCmd::CopySelectedPlain => {
                if let Some(id) = self.selected_clip_id.clone() {
                    self.copy_clip_by_id(&id, true, cx);
                }
            }
            AppCmd::EditSelected => {
                if let Some(clip) = self.selected_clip().cloned()
                    && clip.kind != ClipKind::Image
                {
                    self.modal = ModalKind::EditText {
                        clip_id: clip.id,
                        text: clip.text,
                        error: None,
                    };
                    self.focus_field = FocusField::EditClipText;
                }
            }
            AppCmd::TogglePinSelected => {
                if let Some(id) = self.selected_clip_id.clone()
                    && let Some(c) = self.ws.clips.iter_mut().find(|c| c.id == id)
                {
                    c.pinned = !c.pinned;
                    self.persist_ws();
                }
            }
            AppCmd::SaveSelectedAsSnippet => {
                if let Some(clip) = self.selected_clip().cloned()
                    && clip.kind != ClipKind::Image
                {
                    let col_id = clip.snippet_collection.clone().unwrap_or_else(|| {
                        self.ws
                            .collections
                            .first()
                            .map(|c| c.id.clone())
                            .unwrap_or_else(|| DEFAULT_COLLECTION_ID.to_string())
                    });
                    let title = clip
                        .snippet_title
                        .clone()
                        .unwrap_or_else(|| clip.preview_title());
                    self.modal = ModalKind::NewSnippet {
                        title,
                        body: clip.text,
                        collection_id: col_id,
                        editing_clip_id: Some(clip.id),
                        error: None,
                    };
                    self.focus_field = FocusField::SnippetTitle;
                }
            }
            AppCmd::DeleteSelected => {
                if let Some(id) = self.selected_clip_id.clone() {
                    self.ws.clips.retain(|c| c.id != id);
                    self.persist_ws();
                    self.ensure_valid_selection();
                }
            }
            AppCmd::TogglePause => {
                self.ws.privacy.paused = !self.ws.privacy.paused;
                self.persist_ws();
            }
            AppCmd::ClearUnpinned => {
                let _ = if self.demo_mode {
                    self.ws.clips.retain(|c| c.pinned || c.is_snippet());
                    Ok(0)
                } else {
                    self.store.clear_history(&mut self.ws, false)
                };
                self.last_history_stamp = self.store.history_stamp();
                self.prune_image_cache();
                self.ensure_valid_selection();
            }
            AppCmd::ClearAll => {
                let _ = if self.demo_mode {
                    self.ws.clips.clear();
                    Ok(0)
                } else {
                    self.store.clear_history(&mut self.ws, true)
                };
                self.last_history_stamp = self.store.history_stamp();
                self.prune_image_cache();
                self.ensure_valid_selection();
            }
            AppCmd::OpenPrivacyModal => {
                self.modal = ModalKind::Privacy;
                self.focus_field = FocusField::None;
            }
            AppCmd::FocusSearch => {
                self.focus_field = FocusField::Search;
            }
            AppCmd::FilterAll => {
                self.filter = SidebarFilter::All;
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterPinned => {
                self.filter = SidebarFilter::Pinned;
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterImages => {
                self.filter = SidebarFilter::Kind(ClipKind::Image);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterLinks => {
                self.filter = SidebarFilter::Kind(ClipKind::Link);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterCode => {
                self.filter = SidebarFilter::Kind(ClipKind::Code);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
            AppCmd::FilterColors => {
                self.filter = SidebarFilter::Kind(ClipKind::Color);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
            }
        }
        self.rebuild_menus();
        cx.notify();
    }

    fn apply_e2e_actions(&mut self, path: &Path) {
        let Ok(raw) = read_file_capped(path, 64 * 1024) else {
            return;
        };
        let Ok(text) = String::from_utf8(raw) else {
            return;
        };
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if line == "open-new-snippet" {
                let col_id = self
                    .ws
                    .collections
                    .first()
                    .map(|c| c.id.clone())
                    .unwrap_or_else(|| DEFAULT_COLLECTION_ID.to_string());
                self.modal = ModalKind::NewSnippet {
                    title: "Build & Verify".to_string(),
                    body: "cargo test --locked --workspace".to_string(),
                    collection_id: col_id,
                    editing_clip_id: None,
                    error: None,
                };
                self.focus_field = FocusField::SnippetTitle;
            } else if line == "open-privacy" {
                self.modal = ModalKind::Privacy;
            } else if line == "switch-quick-paste" {
                self.mode = WindowMode::QuickPaste;
            } else if let Some(kind) = line.strip_prefix("filter:") {
                self.filter = match kind {
                    "pinned" => SidebarFilter::Pinned,
                    "images" => SidebarFilter::Kind(ClipKind::Image),
                    "links" => SidebarFilter::Kind(ClipKind::Link),
                    "code" => SidebarFilter::Kind(ClipKind::Code),
                    "colors" => SidebarFilter::Kind(ClipKind::Color),
                    _ => SidebarFilter::All,
                };
                self.ensure_valid_selection();
            } else if let Some(idx_s) = line.strip_prefix("select-index:")
                && let Ok(idx) = idx_s.parse::<usize>()
            {
                let ids = self.visible_clip_ids();
                if let Some(id) = ids.get(idx) {
                    self.selected_clip_id = Some(id.clone());
                }
            }
        }
        self.rebuild_menus();
    }

    fn move_selection(&mut self, delta: isize) {
        let ids = self.visible_clip_ids();
        if ids.is_empty() {
            self.selected_clip_id = None;
            return;
        }
        let cur = self
            .selected_clip_id
            .as_deref()
            .and_then(|id| ids.iter().position(|x| x == id))
            .unwrap_or(0);
        let next = (cur as isize + delta).clamp(0, (ids.len() - 1) as isize) as usize;
        self.selected_clip_id = Some(ids[next].clone());
        self.ensure_pos_visible(next, ids.len());
    }

    fn submit_modal(&mut self) {
        self.reload_if_changed_on_disk();
        match self.modal.clone() {
            ModalKind::NewSnippet {
                title,
                body,
                collection_id,
                editing_clip_id,
                ..
            } => {
                let clean_title = sanitize_display_text(title.trim(), false);
                if clean_title.is_empty() || body.trim().is_empty() {
                    self.modal = ModalKind::NewSnippet {
                        title,
                        body,
                        collection_id,
                        editing_clip_id,
                        error: Some("Title and content are required.".to_string()),
                    };
                    return;
                }
                if body.len() > MAX_TEXT_CLIP_BYTES {
                    self.modal = ModalKind::NewSnippet {
                        title,
                        body,
                        collection_id,
                        editing_clip_id,
                        error: Some("Snippet exceeds maximum allowed size.".to_string()),
                    };
                    return;
                }
                if let Some(edit_id) = editing_clip_id.clone()
                    && let Some(existing) = self.ws.clips.iter_mut().find(|c| c.id == edit_id)
                {
                    existing.snippet_title = Some(clean_title);
                    existing.snippet_collection = Some(collection_id);
                    existing.pinned = true;
                    let _ = existing.update_text(body);
                    self.persist_ws();
                    self.close_modal();
                    return;
                }
                let res = if self.demo_mode {
                    ClipEntry::new_snippet(clean_title, body.clone(), collection_id.clone(), now_unix_secs())
                        .map(|snip| {
                            let id = snip.id.clone();
                            self.ws.clips.retain(|c| c.id != id);
                            self.ws.clips.insert(0, snip);
                            id
                        })
                } else {
                    self.store
                        .add_snippet(
                            &mut self.ws,
                            clean_title,
                            body.clone(),
                            collection_id.clone(),
                            now_unix_secs(),
                        )
                        .map(|s| {
                            self.last_history_stamp = self.store.history_stamp();
                            s.id
                        })
                };
                match res {
                    Ok(id) => {
                        self.selected_clip_id = Some(id);
                        self.close_modal();
                    }
                    Err(e) => {
                        self.modal = ModalKind::NewSnippet {
                            title,
                            body,
                            collection_id,
                            editing_clip_id,
                            error: Some(e),
                        };
                    }
                }
            }
            ModalKind::EditText { clip_id, text, .. } => {
                if text.trim().is_empty() {
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some("Text cannot be empty.".to_string()),
                    };
                    return;
                }
                if text.len() > MAX_TEXT_CLIP_BYTES {
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some("Text exceeds maximum allowed size.".to_string()),
                    };
                    return;
                }
                if let Some(c) = self.ws.clips.iter_mut().find(|c| c.id == clip_id)
                    && let Err(e) = c.update_text(text.clone())
                {
                    self.modal = ModalKind::EditText {
                        clip_id,
                        text,
                        error: Some(e),
                    };
                    return;
                }
                self.persist_ws();
                self.close_modal();
            }
            ModalKind::AddCollection { name, .. } => {
                let res = if self.demo_mode {
                    let clean = sanitize_display_text(name.trim(), false);
                    if clean.is_empty() {
                        Err("Collection name cannot be empty.".to_string())
                    } else {
                        self.ws.collections.push(renku_clipboard_core::model::SnippetCollection {
                            id: format!("col-demo-{}", self.ws.collections.len()),
                            name: clean,
                            color_hex: "#22A055".to_string(),
                        });
                        Ok(())
                    }
                } else {
                    self.store.add_collection(&mut self.ws, &name).map(|_| {
                        self.last_history_stamp = self.store.history_stamp();
                    })
                };
                match res {
                    Ok(()) => self.close_modal(),
                    Err(e) => {
                        self.modal = ModalKind::AddCollection {
                            name,
                            error: Some(e),
                        };
                    }
                }
            }
            ModalKind::Privacy | ModalKind::None => self.close_modal(),
        }
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let accel = mods.alt || mods.control || mods.platform;

        if key == "escape" {
            if self.menu_state.open_menu.is_some() {
                self.menu_state.close();
                cx.notify();
                return;
            }
            if self.context_menu.is_some() {
                self.context_menu = None;
                cx.notify();
                return;
            }
            if self.modal != ModalKind::None {
                self.close_modal();
                cx.notify();
                return;
            }
            if self.mode == WindowMode::QuickPaste {
                cx.quit();
                return;
            }
            if !self.search_query.is_empty() {
                self.search_query.clear();
                self.ensure_valid_selection();
                cx.notify();
                return;
            }
        }

        // Active modal text input
        if self.modal != ModalKind::None {
            if key == "enter" && mods.shift {
                match (&mut self.modal, self.focus_field) {
                    (ModalKind::NewSnippet { body, .. }, FocusField::SnippetBody) => {
                        body.push('\n');
                        cx.notify();
                    }
                    (ModalKind::EditText { text, .. }, FocusField::EditClipText) => {
                        text.push('\n');
                        cx.notify();
                    }
                    _ => {}
                }
                return;
            }
            if key == "enter" {
                self.submit_modal();
                self.rebuild_menus();
                cx.notify();
                return;
            }
            if key == "tab" {
                if matches!(self.modal, ModalKind::NewSnippet { .. }) {
                    self.focus_field = match self.focus_field {
                        FocusField::SnippetTitle => FocusField::SnippetBody,
                        _ => FocusField::SnippetTitle,
                    };
                    cx.notify();
                }
                return;
            }
            if key == "backspace" {
                match (&mut self.modal, self.focus_field) {
                    (ModalKind::NewSnippet { title, .. }, FocusField::SnippetTitle) => {
                        title.pop();
                    }
                    (ModalKind::NewSnippet { body, .. }, FocusField::SnippetBody) => {
                        body.pop();
                    }
                    (ModalKind::EditText { text, .. }, FocusField::EditClipText) => {
                        text.pop();
                    }
                    (ModalKind::AddCollection { name, .. }, FocusField::CollectionName) => {
                        name.pop();
                    }
                    _ => {}
                }
                cx.notify();
                return;
            }
            if !accel
                && let Some(ch) = event.keystroke.key_char.as_deref()
                && !ch.chars().any(char::is_control)
            {
                match (&mut self.modal, self.focus_field) {
                    (ModalKind::NewSnippet { title, .. }, FocusField::SnippetTitle) => {
                        title.push_str(ch);
                    }
                    (ModalKind::NewSnippet { body, .. }, FocusField::SnippetBody) => {
                        body.push_str(ch);
                    }
                    (ModalKind::EditText { text, .. }, FocusField::EditClipText) => {
                        text.push_str(ch);
                    }
                    (ModalKind::AddCollection { name, .. }, FocusField::CollectionName) => {
                        name.push_str(ch);
                    }
                    _ => {}
                }
                cx.notify();
            }
            return;
        }

        // App shortcuts: inspect physical `key` first so Alt+C/N/P work on option-char keymaps
        if accel {
            let k = key.to_ascii_lowercase();
            match k.as_str() {
                "q" => return self.dispatch_cmd(AppCmd::Quit, cx),
                "n" => return self.dispatch_cmd(AppCmd::NewSnippet, cx),
                "l" => return self.dispatch_cmd(AppCmd::AddCollection, cx),
                "f" => return self.dispatch_cmd(AppCmd::FocusSearch, cx),
                "c" => return self.dispatch_cmd(AppCmd::CopySelected, cx),
                "e" => return self.dispatch_cmd(AppCmd::EditSelected, cx),
                "p" => return self.dispatch_cmd(AppCmd::TogglePinSelected, cx),
                "1" => return self.dispatch_cmd(AppCmd::FilterAll, cx),
                "2" => return self.dispatch_cmd(AppCmd::FilterPinned, cx),
                "3" => return self.dispatch_cmd(AppCmd::FilterImages, cx),
                "4" => return self.dispatch_cmd(AppCmd::FilterLinks, cx),
                "5" => return self.dispatch_cmd(AppCmd::FilterCode, cx),
                "6" => return self.dispatch_cmd(AppCmd::FilterColors, cx),
                _ => {}
            }
        }

        match key {
            "up" => {
                self.move_selection(-1);
                cx.notify();
                return;
            }
            "down" => {
                self.move_selection(1);
                cx.notify();
                return;
            }
            "enter" => {
                if let Some(id) = self.selected_clip_id.clone() {
                    self.copy_clip_by_id(&id, mods.shift, cx);
                    if self.mode == WindowMode::QuickPaste {
                        cx.quit();
                        return;
                    }
                    cx.notify();
                }
                return;
            }
            "delete" if self.focus_field != FocusField::Search => {
                self.dispatch_cmd(AppCmd::DeleteSelected, cx);
                return;
            }
            _ => {}
        }

        // Quick-Paste 1..9 instant pick when search is empty
        if self.mode == WindowMode::QuickPaste
            && self.search_query.is_empty()
            && !accel
            && let Some(digit) = event
                .keystroke
                .key_char
                .as_deref()
                .and_then(|c| c.chars().next())
                .filter(|c| ('1'..='9').contains(c))
        {
            let idx = (digit as u8 - b'1') as usize;
            let ids = self.visible_clip_ids();
            if let Some(id) = ids.get(idx).cloned() {
                self.selected_clip_id = Some(id.clone());
                self.copy_clip_by_id(&id, mods.shift, cx);
                cx.quit();
                return;
            }
        }

        // Search input typing
        if self.focus_field == FocusField::Search || self.mode == WindowMode::QuickPaste {
            if key == "backspace" {
                self.search_query.pop();
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
                cx.notify();
                return;
            }
            if !accel
                && let Some(ch) = event.keystroke.key_char.as_deref()
                && !ch.chars().any(char::is_control)
            {
                self.search_query.push_str(ch);
                self.feed_scroll_offset = 0;
                self.ensure_valid_selection();
                cx.notify();
            }
        }
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x202226 } else { 0xF4F5F7 };
        let border = if dark { 0x34383F } else { 0xDCDFE4 };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.45);
        let accent = 0x2F7CF6u32;
        let sel_bg = if dark { 0x273954 } else { 0xE6F0FF };
        let sel_fg = if dark { 0x9BC3FF } else { 0x1B63D8 };

        let rows: Vec<(SidebarFilter, ClipIcon, &str, usize)> = vec![
            (
                SidebarFilter::All,
                ClipIcon::AllClips,
                self.tr("All Clips"),
                self.ws.count_all(),
            ),
            (
                SidebarFilter::Pinned,
                ClipIcon::Pin,
                self.tr("Pinned"),
                self.ws.count_pinned(),
            ),
            (
                SidebarFilter::Kind(ClipKind::Image),
                ClipIcon::Image,
                self.tr("Images"),
                self.ws.count_kind(ClipKind::Image),
            ),
            (
                SidebarFilter::Kind(ClipKind::Link),
                ClipIcon::Link,
                self.tr("Links"),
                self.ws.count_kind(ClipKind::Link),
            ),
            (
                SidebarFilter::Kind(ClipKind::Code),
                ClipIcon::Code,
                self.tr("Code"),
                self.ws.count_kind(ClipKind::Code),
            ),
            (
                SidebarFilter::Kind(ClipKind::Color),
                ClipIcon::Color,
                self.tr("Colors"),
                self.ws.count_kind(ClipKind::Color),
            ),
        ];

        let mut history_list = div().flex().flex_col().gap(px(2.0));
        for (idx, (filt, icon, label, count)) in rows.into_iter().enumerate() {
            let active = self.filter == filt;
            let row_fg = if active { sel_fg } else { fg };
            let icon_col = if active { accent } else { muted };
            let row_bg = if active { sel_bg } else { bg };
            let filt_click = filt.clone();

            history_list = history_list.child(
                div()
                    .id(("sb-hist", idx))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(self.s(10.0)))
                    .py(px(self.s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(row_bg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.filter = filt_click.clone();
                            v.feed_scroll_offset = 0;
                            v.ensure_valid_selection();
                            v.rebuild_menus();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(self.s(8.0)))
                            .child(
                                img(clip_icon_image(icon, 16, icon_col))
                                    .w(px(self.s(14.0)))
                                    .h(px(self.s(14.0))),
                            )
                            .child(
                                div()
                                    .text_size(px(self.s(12.5)))
                                    .text_color(rgb(row_fg))
                                    .child(SharedString::from(label.to_string())),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(if active { sel_fg } else { muted }))
                            .child(SharedString::from(count.to_string())),
                    ),
            );
        }

        let mut col_list = div().flex().flex_col().gap(px(2.0));
        for (idx, col) in self.ws.collections.clone().into_iter().enumerate() {
            let filt = SidebarFilter::Collection(col.id.clone());
            let active = self.filter == filt;
            let cnt = self.ws.count_collection(&col.id);
            let dot_col = col.color_u32();
            let display_name = self.tr(&col.name).to_string();

            col_list = col_list.child(
                div()
                    .id(("sb-col", idx))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(self.s(10.0)))
                    .py(px(self.s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(if active { sel_bg } else { bg }))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.filter = filt.clone();
                            v.feed_scroll_offset = 0;
                            v.ensure_valid_selection();
                            v.rebuild_menus();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(self.s(8.0)))
                            .child(
                                div()
                                    .w(px(self.s(8.0)))
                                    .h(px(self.s(8.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(dot_col)),
                            )
                            .child(
                                div()
                                    .text_size(px(self.s(12.5)))
                                    .text_color(rgb(if active { sel_fg } else { fg }))
                                    .child(SharedString::from(display_name)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.0)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(if cnt > 0 {
                                cnt.to_string()
                            } else {
                                String::new()
                            })),
                    ),
            );
        }

        let total = self.ws.count_all();
        let unit = if total == 1 {
            self.tr("item")
        } else {
            self.tr("items")
        };
        let status_dot = if self.ws.privacy.paused {
            0x9A9FA8
        } else {
            0x22A055
        };
        let status_line = if self.ws.privacy.paused {
            format!("{} · {total} {unit}", self.tr("Paused"))
        } else {
            format!("{} · {total} {unit}", self.tr("Capturing"))
        };

        div()
            .w(px(self.s(204.0)))
            .h_full()
            .flex()
            .flex_col()
            .justify_between()
            .bg(rgb(bg))
            .border_r_1()
            .border_color(rgb(border))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .p(px(self.s(10.0)))
                    .gap(px(self.s(14.0)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(self.s(4.0)))
                            .child(
                                div()
                                    .px(px(self.s(10.0)))
                                    .text_size(px(self.s(10.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(self.tr("HISTORY").to_string())),
                            )
                            .child(history_list),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(self.s(4.0)))
                            .child(
                                div()
                                    .px(px(self.s(10.0)))
                                    .text_size(px(self.s(10.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(self.tr("SNIPPETS").to_string())),
                            )
                            .child(col_list)
                            .child(
                                div()
                                    .id("btn-add-collection")
                                    .px(px(self.s(10.0)))
                                    .py(px(self.s(5.0)))
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(muted))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.dispatch_cmd(AppCmd::AddCollection, cx);
                                        }),
                                    )
                                    .child(SharedString::from(
                                        self.tr("+ Add Collection").to_string(),
                                    )),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(self.s(3.0)))
                    .px(px(self.s(14.0)))
                    .py(px(self.s(10.0)))
                    .border_t_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(self.s(6.0)))
                            .child(
                                div()
                                    .w(px(self.s(7.0)))
                                    .h(px(self.s(7.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(status_dot)),
                            )
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(fg))
                                    .child(SharedString::from(status_line)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.0)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(
                                if self.ws.privacy.exclude_passwords {
                                    self.tr("Passwords excluded").to_string()
                                } else {
                                    String::new()
                                },
                            )),
                    ),
            )
    }

    fn render_clip_row(
        &mut self,
        idx: usize,
        clip: &ClipEntry,
        selected: bool,
        quick_index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let dark = self.is_dark();
        let bg = if selected {
            if dark { 0x24344B } else { 0xEAF2FF }
        } else if dark {
            0x1A1C20
        } else {
            0xFFFFFF
        };
        let border = if dark { 0x2C3038 } else { 0xECEEF2 };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.45);
        let accent = 0x2F7CF6u32;

        let id_left = clip.id.clone();
        let id_right = clip.id.clone();

        let leading: Option<AnyElement> = if let Some(qidx) = quick_index {
            let badge_bg = if dark { 0x2A2E36 } else { 0xF3F4F6 };
            let badge_bd = if dark { 0x454B57 } else { 0xD2D6DC };
            Some(
                div()
                    .w(px(self.s(22.0)))
                    .h(px(self.s(22.0)))
                    .rounded(px(4.0))
                    .bg(rgb(badge_bg))
                    .border_1()
                    .border_color(rgb(badge_bd))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(self.s(11.0)))
                    .text_color(rgb(muted))
                    .child(SharedString::from((qidx + 1).to_string()))
                    .into_any_element(),
            )
        } else if let Some(swatch) = clip.color_rgb() {
            Some(
                div()
                    .w(px(self.s(26.0)))
                    .h(px(self.s(26.0)))
                    .rounded(px(5.0))
                    .bg(rgb(swatch))
                    .border_1()
                    .border_color(rgb(border))
                    .into_any_element(),
            )
        } else if clip.kind == ClipKind::Image {
            if let Some(render_img) = self.decode_clip_image(clip) {
                Some(
                    div()
                        .w(px(self.s(28.0)))
                        .h(px(self.s(24.0)))
                        .rounded(px(4.0))
                        .overflow_hidden()
                        .border_1()
                        .border_color(rgb(border))
                        .child(
                            img(ImageSource::Render(render_img))
                                .w(px(self.s(28.0)))
                                .h(px(self.s(24.0))),
                        )
                        .into_any_element(),
                )
            } else {
                Some(
                    img(clip_icon_image(ClipIcon::DemoThumb, 28, muted))
                        .w(px(self.s(28.0)))
                        .h(px(self.s(24.0)))
                        .into_any_element(),
                )
            }
        } else if clip.pinned {
            Some(
                img(clip_icon_image(ClipIcon::Pin, 14, 0xE69B00))
                    .w(px(self.s(14.0)))
                    .h(px(self.s(14.0)))
                    .into_any_element(),
            )
        } else {
            None
        };

        let title = clip.preview_title();
        let age = self.format_age(clip.created_at);

        let mut meta_parts = Vec::new();
        if let Some(sec) = clip.secondary_summary() {
            if clip.snippet_title.is_some() {
                meta_parts.push(sec);
            } else {
                meta_parts.push(self.tr(clip.kind.label_key()).to_string());
                meta_parts.push(sec);
                meta_parts.push(age);
            }
        } else {
            meta_parts.push(self.tr(clip.kind.label_key()).to_string());
            meta_parts.push(age);
            if let Some(ref src) = clip.source_app {
                meta_parts.push(src.clone());
            }
        }
        let subtitle = meta_parts.join(" · ");

        let mut row_content = div()
            .flex_1()
            .flex()
            .items_center()
            .gap(px(self.s(10.0)))
            .px(px(self.s(12.0)))
            .py(px(if quick_index.is_some() {
                self.s(6.5)
            } else {
                self.s(8.5)
            }))
            .overflow_hidden();

        if let Some(lead) = leading {
            row_content = row_content.child(lead);
        }

        if quick_index.is_some() {
            if let Some(swatch) = clip.color_rgb() {
                row_content = row_content.child(
                    div()
                        .w(px(self.s(20.0)))
                        .h(px(self.s(20.0)))
                        .rounded(px(4.0))
                        .bg(rgb(swatch))
                        .border_1()
                        .border_color(rgb(border)),
                );
            } else if clip.kind == ClipKind::Image {
                if let Some(render_img) = self.decode_clip_image(clip) {
                    row_content = row_content.child(
                        img(ImageSource::Render(render_img))
                            .w(px(self.s(22.0)))
                            .h(px(self.s(18.0))),
                    );
                } else {
                    row_content = row_content.child(
                        img(clip_icon_image(ClipIcon::DemoThumb, 22, muted))
                            .w(px(self.s(22.0)))
                            .h(px(self.s(18.0))),
                    );
                }
            }
        }

        row_content = row_content.child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .overflow_hidden()
                .child(
                    div()
                        .text_size(px(self.s(12.5)))
                        .text_color(rgb(fg))
                        .overflow_hidden()
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .text_size(px(self.s(11.0)))
                        .text_color(rgb(muted))
                        .overflow_hidden()
                        .child(SharedString::from(subtitle)),
                ),
        );

        let allow_ctx = self.mode == WindowMode::Main;

        div()
            .id(("clip-row", idx))
            .flex()
            .w_full()
            .bg(rgb(bg))
            .border_b_1()
            .border_color(rgb(border))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, ev: &MouseDownEvent, _w, cx| {
                    v.selected_clip_id = Some(id_left.clone());
                    v.context_menu = None;
                    v.focus_field = FocusField::None;
                    if ev.click_count >= 2 {
                        v.copy_clip_by_id(&id_left, ev.modifiers.shift, cx);
                        if v.mode == WindowMode::QuickPaste {
                            cx.quit();
                            return;
                        }
                    }
                    v.rebuild_menus();
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v, ev: &MouseDownEvent, window, cx| {
                    if !allow_ctx {
                        return;
                    }
                    v.selected_clip_id = Some(id_right.clone());
                    let raw_x = f32::from(ev.position.x);
                    let raw_y = f32::from(ev.position.y);
                    if raw_x.is_finite() && raw_y.is_finite() {
                        let vp = window.viewport_size();
                        let max_x = (f32::from(vp.width) - v.s(220.0)).max(8.0);
                        let max_y = (f32::from(vp.height) - v.s(230.0)).max(8.0);
                        v.context_menu = Some(ContextMenuState {
                            x: raw_x.clamp(8.0, max_x),
                            y: raw_y.clamp(8.0, max_y),
                            clip_id: id_right.clone(),
                        });
                    }
                    v.rebuild_menus();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(3.0))
                    .h_full()
                    .bg(rgb(if selected { accent } else { bg })),
            )
            .child(row_content)
    }

    fn render_feed(&mut self, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1A1C20 } else { 0xFFFFFF };
        let border = if dark { 0x34383F } else { 0xDCDFE4 };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.48);

        let all_clips: Vec<ClipEntry> = self
            .ws
            .filtered_clips(&self.filter, &self.search_query)
            .into_iter()
            .take(MAX_FEED_RENDER_ROWS)
            .cloned()
            .collect();
        let total = all_clips.len();
        let max_off = total.saturating_sub(FEED_VISIBLE_WINDOW);
        if self.feed_scroll_offset > max_off {
            self.feed_scroll_offset = max_off;
        }
        let start = self.feed_scroll_offset;
        let end = (start + FEED_VISIBLE_WINDOW).min(total);
        let sel_id = self.selected_clip_id.clone();

        let mut list = div()
            .id("clip-feed-scroll")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_scroll(cx.listener(move |v, ev: &ScrollEvent, _w, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(pt) => -pt.y,
                    ScrollDelta::Pixels(pt) => -f32::from(pt.y) / 36.0,
                };
                if dy.is_finite() && dy.abs() > 0.05 {
                    let step = if dy > 0.0 { 1isize } else { -1isize };
                    let count = v.visible_clip_ids().len();
                    let max_scroll = count.saturating_sub(FEED_VISIBLE_WINDOW) as isize;
                    v.feed_scroll_offset =
                        (v.feed_scroll_offset as isize + step).clamp(0, max_scroll) as usize;
                    cx.notify();
                }
            }));

        if all_clips.is_empty() {
            list = list.child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(self.s(24.0)))
                    .gap(px(self.s(6.0)))
                    .child(
                        div()
                            .text_size(px(self.s(13.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(
                                self.tr("No clips match your filter.").to_string(),
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(
                                self.tr("Copy text, links, code, colors, or images to build your clipboard history.")
                                    .to_string(),
                            )),
                    ),
            );
        } else {
            let today_cutoff = self.now_secs.saturating_sub(86_400);
            let mut showed_pinned_hdr = false;
            let mut showed_today_hdr = false;
            let mut showed_earlier_hdr = false;

            for (idx, clip) in all_clips[start..end].iter().enumerate() {
                let abs_idx = start + idx;
                if clip.pinned && !showed_pinned_hdr {
                    showed_pinned_hdr = true;
                    list = list.child(
                        div()
                            .px(px(self.s(14.0)))
                            .pt(px(self.s(10.0)))
                            .pb(px(self.s(4.0)))
                            .text_size(px(self.s(10.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr("PINNED").to_string())),
                    );
                } else if !clip.pinned && clip.created_at >= today_cutoff && !showed_today_hdr {
                    showed_today_hdr = true;
                    list = list.child(
                        div()
                            .px(px(self.s(14.0)))
                            .pt(px(self.s(10.0)))
                            .pb(px(self.s(4.0)))
                            .text_size(px(self.s(10.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr("TODAY").to_string())),
                    );
                } else if !clip.pinned && clip.created_at < today_cutoff && !showed_earlier_hdr {
                    showed_earlier_hdr = true;
                    list = list.child(
                        div()
                            .px(px(self.s(14.0)))
                            .pt(px(self.s(10.0)))
                            .pb(px(self.s(4.0)))
                            .text_size(px(self.s(10.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr("EARLIER").to_string())),
                    );
                }
                let is_sel = sel_id.as_deref() == Some(clip.id.as_str());
                let row = self.render_clip_row(abs_idx, clip, is_sel, None, cx);
                list = list.child(row);
            }
        }

        div()
            .w(px(self.s(344.0)))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(bg))
            .border_r_1()
            .border_color(rgb(border))
            .child(list)
            .child(
                div()
                    .px(px(self.s(14.0)))
                    .py(px(self.s(8.0)))
                    .border_t_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(11.0)))
                    .text_color(rgb(muted))
                    .child(SharedString::from(
                        self.tr("Enter Copy  ·  Shift+Enter Plain Text").to_string(),
                    )),
            )
    }

    fn render_inspector(&mut self, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1E2025 } else { 0xFFFFFF };
        let card_bg = if dark { 0x252830 } else { 0xF8F9FB };
        let border = if dark { 0x34383F } else { 0xE2E5EA };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.45);
        let accent = 0x2F7CF6u32;
        let badge_bg = if dark { 0x253852 } else { 0xE6F0FF };
        let badge_fg = if dark { 0x9BC3FF } else { 0x1B63D8 };

        let Some(clip) = self.selected_clip().cloned() else {
            return div()
                .flex_1()
                .h_full()
                .bg(rgb(bg))
                .flex()
                .items_center()
                .justify_center()
                .p(px(self.s(24.0)))
                .text_size(px(self.s(12.5)))
                .text_color(rgb(muted))
                .child(SharedString::from(
                    self.tr("Select a clip to preview details and quick transforms.")
                        .to_string(),
                ));
        };

        let pin_label = if clip.pinned {
            self.tr("Unpin")
        } else {
            self.tr("Pin")
        };
        let is_image = clip.kind == ClipKind::Image;

        let mut action_btns = div().flex().items_center().gap(px(self.s(6.0))).child(
            div()
                .id("insp-copy")
                .px(px(self.s(12.0)))
                .py(px(self.s(5.0)))
                .rounded(px(6.0))
                .bg(rgb(accent))
                .text_size(px(self.s(12.0)))
                .text_color(rgb(0xFFFFFF))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|v, _ev, _w, cx| {
                        v.dispatch_cmd(AppCmd::CopySelected, cx);
                    }),
                )
                .child(SharedString::from(self.tr("Copy").to_string())),
        );

        if !is_image {
            action_btns = action_btns.child(
                div()
                    .id("insp-plain")
                    .px(px(self.s(10.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.dispatch_cmd(AppCmd::CopySelectedPlain, cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Plain Text").to_string())),
            );
        }

        action_btns = action_btns.child(
            div()
                .id("insp-pin")
                .px(px(self.s(10.0)))
                .py(px(self.s(5.0)))
                .rounded(px(6.0))
                .bg(rgb(card_bg))
                .border_1()
                .border_color(rgb(border))
                .text_size(px(self.s(12.0)))
                .text_color(rgb(fg))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|v, _ev, _w, cx| {
                        v.dispatch_cmd(AppCmd::TogglePinSelected, cx);
                    }),
                )
                .child(SharedString::from(pin_label.to_string())),
        );

        if !is_image {
            action_btns = action_btns.child(
                div()
                    .id("insp-snip")
                    .px(px(self.s(10.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.dispatch_cmd(AppCmd::SaveSelectedAsSnippet, cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Snippet").to_string())),
            );
        }

        let age_label = self.format_age(clip.created_at);
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(self.s(8.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(4.0))
                    .child(
                        div()
                            .px(px(self.s(8.0)))
                            .py(px(self.s(2.0)))
                            .rounded(px(4.0))
                            .bg(rgb(badge_bg))
                            .text_size(px(self.s(11.0)))
                            .text_color(rgb(badge_fg))
                            .child(SharedString::from(
                                self.tr(clip.kind.label_key()).to_string(),
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(if is_image {
                                format!(
                                    "{}×{} PNG · {age_label}",
                                    clip.image_width.unwrap_or(0),
                                    clip.image_height.unwrap_or(0)
                                )
                            } else {
                                format!(
                                    "{age_label} · {} {}",
                                    clip.char_count(),
                                    self.tr("characters")
                                )
                            })),
                    ),
            )
            .child(action_btns);

        // Rich Preview Card (bounded prefix sanitize prevents 2 MiB per-frame stall)
        let preview_card: Div = if let Some(parsed) = parse_color(&clip.text) {
            let hex_val = parsed.hex.clone();
            let rgb_val = parsed.rgb_label.clone();
            let hsl_val = parsed.hsl_label.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(self.s(10.0)))
                .p(px(self.s(12.0)))
                .rounded(px(8.0))
                .bg(rgb(card_bg))
                .border_1()
                .border_color(rgb(border))
                .child(
                    div()
                        .w_full()
                        .h(px(self.s(76.0)))
                        .rounded(px(6.0))
                        .bg(rgb(parsed.rgb_u32))
                        .border_1()
                        .border_color(rgb(border)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(self.s(8.0)))
                        .child(
                            div()
                                .id("copy-hex")
                                .px(px(self.s(9.0)))
                                .py(px(self.s(4.0)))
                                .rounded(px(5.0))
                                .bg(rgb(bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(11.5)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |v, _ev, _w, cx| {
                                        v.copy_text_to_system(&hex_val, false, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(format!(
                                    "{}: {}",
                                    self.tr("Copy HEX"),
                                    parsed.hex
                                ))),
                        )
                        .child(
                            div()
                                .id("copy-rgb")
                                .px(px(self.s(9.0)))
                                .py(px(self.s(4.0)))
                                .rounded(px(5.0))
                                .bg(rgb(bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(11.5)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |v, _ev, _w, cx| {
                                        v.copy_text_to_system(&rgb_val, false, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(parsed.rgb_label)),
                        )
                        .child(
                            div()
                                .id("copy-hsl")
                                .px(px(self.s(9.0)))
                                .py(px(self.s(4.0)))
                                .rounded(px(5.0))
                                .bg(rgb(bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(11.5)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |v, _ev, _w, cx| {
                                        v.copy_text_to_system(&hsl_val, false, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(parsed.hsl_label)),
                        ),
                )
        } else if is_image {
            let mut card = div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .p(px(self.s(14.0)))
                .rounded(px(8.0))
                .bg(rgb(card_bg))
                .border_1()
                .border_color(rgb(border))
                .min_h(px(self.s(130.0)));
            if let Some(render_img) = self.decode_clip_image(&clip) {
                card = card.child(
                    img(ImageSource::Render(render_img))
                        .w(px(self.s(260.0)))
                        .h(px(self.s(150.0))),
                );
            } else {
                card = card.child(
                    img(clip_icon_image(ClipIcon::DemoThumb, 64, muted))
                        .w(px(self.s(120.0)))
                        .h(px(self.s(84.0))),
                );
            }
            card
        } else {
            let bounded = prefix_utf8_bytes(&clip.text, MAX_DISPLAY_SANITIZE_BYTES);
            let safe = sanitize_display_text(bounded, true);
            let mut lines_box = div()
                .flex()
                .flex_col()
                .gap(px(self.s(3.0)))
                .p(px(self.s(12.0)))
                .rounded(px(8.0))
                .bg(rgb(card_bg))
                .border_1()
                .border_color(rgb(border))
                .min_h(px(self.s(86.0)));

            for (i, line) in safe.lines().take(12).enumerate() {
                if clip.kind == ClipKind::Code {
                    lines_box = lines_box.child(
                        div()
                            .flex()
                            .gap(px(self.s(10.0)))
                            .text_size(px(self.s(12.0)))
                            .child(
                                div()
                                    .w(px(self.s(18.0)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from((i + 1).to_string())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_color(rgb(fg))
                                    .child(SharedString::from(truncate_chars(line, 100))),
                            ),
                    );
                } else {
                    lines_box = lines_box.child(
                        div()
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(truncate_chars(line, 110))),
                    );
                }
            }
            lines_box
        };

        let transforms_ops = [
            QuickTransform::TrimWhitespace,
            QuickTransform::Uppercase,
            QuickTransform::Lowercase,
            QuickTransform::FormatJson,
            QuickTransform::UrlDecode,
            QuickTransform::OneLine,
        ];
        let mut transform_row = div().flex().flex_wrap().gap(px(self.s(6.0)));
        for (idx, op) in transforms_ops.into_iter().enumerate() {
            let lbl = self.tr(op.label_key()).to_string();
            transform_row = transform_row.child(
                div()
                    .id(("qtr", idx))
                    .px(px(self.s(9.0)))
                    .py(px(self.s(4.0)))
                    .rounded(px(5.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(11.5)))
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.apply_quick_transform(op, cx);
                            cx.notify();
                        }),
                    )
                    .child(SharedString::from(lbl)),
            );
        }

        let line_unit = if clip.line_count() == 1 {
            self.tr("line")
        } else {
            self.tr("lines")
        };
        let length_str = if is_image {
            let kb = clip.image_bytes.unwrap_or(0) / 1024;
            format!(
                "{}×{} · {} KB",
                clip.image_width.unwrap_or(0),
                clip.image_height.unwrap_or(0),
                kb.max(1)
            )
        } else {
            format!(
                "{} {} · {} {}",
                clip.char_count(),
                self.tr("characters"),
                clip.line_count(),
                line_unit
            )
        };
        let collection_str = clip
            .snippet_collection
            .as_deref()
            .and_then(|id| self.ws.collection_name(id))
            .map(|n| self.tr(n).to_string())
            .unwrap_or_else(|| self.tr("History").to_string());

        let detail_rows: Vec<(&str, String)> = vec![
            (
                self.tr("Type"),
                self.tr(clip.kind.detail_type_key()).to_string(),
            ),
            (
                if is_image {
                    self.tr("Dimensions")
                } else {
                    self.tr("Length")
                },
                length_str,
            ),
            (self.tr("Captured"), age_label),
            (self.tr("Collection"), collection_str),
        ];

        let mut details_card = div()
            .flex()
            .flex_col()
            .rounded(px(8.0))
            .bg(rgb(card_bg))
            .border_1()
            .border_color(rgb(border));

        for (i, (k, val)) in detail_rows.into_iter().enumerate() {
            let mut r = div()
                .flex()
                .items_center()
                .px(px(self.s(12.0)))
                .py(px(self.s(7.0)))
                .text_size(px(self.s(12.0)));
            if i > 0 {
                r = r.border_t_1().border_color(rgb(border));
            }
            details_card = details_card.child(
                r.child(
                    div()
                        .w(px(self.s(110.0)))
                        .text_color(rgb(muted))
                        .child(SharedString::from(k.to_string())),
                )
                .child(
                    div()
                        .flex_1()
                        .text_color(rgb(fg))
                        .child(SharedString::from(val)),
                ),
            );
        }

        let mut body = div()
            .flex_1()
            .flex()
            .flex_col()
            .p(px(self.s(16.0)))
            .gap(px(self.s(14.0)))
            .child(header)
            .child(preview_card);

        if !is_image {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(self.s(6.0)))
                    .child(
                        div()
                            .text_size(px(self.s(10.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(self.tr("QUICK TRANSFORMS").to_string())),
                    )
                    .child(transform_row),
            );
        }

        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(self.s(6.0)))
                .child(
                    div()
                        .text_size(px(self.s(10.5)))
                        .text_color(rgb(muted))
                        .child(SharedString::from(self.tr("DETAILS").to_string())),
                )
                .child(details_card),
        );

        let toast_text = self.status_toast.clone().unwrap_or_default();

        let mut footer = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(self.s(16.0)))
            .py(px(self.s(10.0)))
            .border_t_1()
            .border_color(rgb(border))
            .child(
                div()
                    .id("insp-delete")
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(0xD9383A))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.dispatch_cmd(AppCmd::DeleteSelected, cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Delete").to_string())),
            )
            .child(
                div()
                    .text_size(px(self.s(11.5)))
                    .text_color(rgb(if dark { 0x73D18E } else { 0x1D8446 }))
                    .child(SharedString::from(toast_text)),
            );

        if !is_image {
            footer = footer.child(
                div()
                    .id("insp-edit")
                    .px(px(self.s(11.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.dispatch_cmd(AppCmd::EditSelected, cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Edit Text").to_string())),
            );
        }

        div()
            .flex_1()
            .h_full()
            .flex()
            .flex_col()
            .justify_between()
            .bg(rgb(bg))
            .child(body)
            .child(footer)
    }

    fn render_quick_paste(&mut self, cx: &mut Context<Self>) -> Div {
        let dark = self.is_dark();
        let bg = if dark { 0x1D1F24 } else { 0xFFFFFF };
        let chrome_bg = if dark { 0x252830 } else { 0xF4F5F7 };
        let border = if dark { 0x353942 } else { 0xD8DCE3 };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg, 0.45);
        let accent = 0x2F7CF6u32;
        let tab_sel_bg = if dark { 0x273954 } else { 0xE6F0FF };
        let tab_sel_fg = if dark { 0x9BC3FF } else { 0x1B63D8 };

        let tabs = [
            (SidebarFilter::All, self.tr("All")),
            (SidebarFilter::Pinned, self.tr("Pinned")),
            (SidebarFilter::Kind(ClipKind::Image), self.tr("Images")),
            (SidebarFilter::Kind(ClipKind::Code), self.tr("Code")),
            (SidebarFilter::Kind(ClipKind::Color), self.tr("Colors")),
            (SidebarFilter::SnippetsAll, self.tr("Snippets")),
        ];

        let mut tab_bar = div().flex().items_center().gap(px(self.s(6.0)));
        for (i, (filt, lbl)) in tabs.into_iter().enumerate() {
            let active = self.filter == filt;
            tab_bar = tab_bar.child(
                div()
                    .id(("qp-tab", i))
                    .px(px(self.s(9.0)))
                    .py(px(self.s(4.0)))
                    .rounded(px(5.0))
                    .bg(rgb(if active { tab_sel_bg } else { chrome_bg }))
                    .text_size(px(self.s(11.5)))
                    .text_color(rgb(if active { tab_sel_fg } else { muted }))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.filter = filt.clone();
                            v.ensure_valid_selection();
                            cx.notify();
                        }),
                    )
                    .child(SharedString::from(lbl.to_string())),
            );
        }

        let clips: Vec<ClipEntry> = self
            .ws
            .filtered_clips(&self.filter, &self.search_query)
            .into_iter()
            .take(9)
            .cloned()
            .collect();
        let sel_id = self.selected_clip_id.clone();

        let mut left_list = div()
            .w(px(self.s(360.0)))
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(rgb(border))
            .overflow_hidden();

        for (idx, clip) in clips.iter().enumerate() {
            let is_sel = sel_id.as_deref() == Some(clip.id.as_str());
            let row = self.render_clip_row(idx, clip, is_sel, Some(idx), cx);
            left_list = left_list.child(row);
        }

        let sel = self.selected_clip().cloned();
        let right_preview = if let Some(clip) = sel {
            let card_bg = if dark { 0x252830 } else { 0xF8F9FB };
            let is_image = clip.kind == ClipKind::Image;
            let preview_inner: Div = if let Some(parsed) = parse_color(&clip.text) {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(self.s(8.0)))
                    .child(
                        div()
                            .w_full()
                            .h(px(self.s(64.0)))
                            .rounded(px(6.0))
                            .bg(rgb(parsed.rgb_u32))
                            .border_1()
                            .border_color(rgb(border)),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(format!(
                                "{}  ·  {}",
                                parsed.hex, parsed.rgb_label
                            ))),
                    )
            } else if is_image {
                let mut img_box = div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(self.s(10.0)))
                    .rounded(px(8.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border));
                if let Some(render_img) = self.decode_clip_image(&clip) {
                    img_box = img_box.child(
                        img(ImageSource::Render(render_img))
                            .w(px(self.s(220.0)))
                            .h(px(self.s(130.0))),
                    );
                } else {
                    img_box = img_box.child(
                        img(clip_icon_image(ClipIcon::DemoThumb, 64, muted))
                            .w(px(self.s(110.0)))
                            .h(px(self.s(76.0))),
                    );
                }
                img_box
            } else {
                let bounded = prefix_utf8_bytes(&clip.text, 4096);
                let safe = sanitize_display_text(bounded, true);
                div()
                    .p(px(self.s(12.0)))
                    .rounded(px(8.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(fg))
                    .child(SharedString::from(truncate_chars(&safe, 260)))
            };

            let pin_txt = if clip.pinned {
                self.tr("Unpin")
            } else {
                self.tr("Pin")
            };

            let age = self.format_age(clip.created_at);
            let meta_line = if is_image {
                format!(
                    "{} · {}×{} · {age}",
                    self.tr(clip.kind.label_key()),
                    clip.image_width.unwrap_or(0),
                    clip.image_height.unwrap_or(0),
                )
            } else {
                format!(
                    "{} · {} {} · {age}",
                    self.tr(clip.kind.label_key()),
                    clip.char_count(),
                    self.tr("characters"),
                )
            };

            let mut btns = div().flex().flex_wrap().gap(px(self.s(8.0))).child(
                div()
                    .id("qp-copy")
                    .px(px(self.s(12.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(accent))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(0xFFFFFF))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.dispatch_cmd(AppCmd::CopySelected, cx);
                        }),
                    )
                    .child(SharedString::from(self.tr("Copy").to_string())),
            );
            if !is_image {
                btns = btns.child(
                    div()
                        .id("qp-plain")
                        .px(px(self.s(10.0)))
                        .py(px(self.s(5.0)))
                        .rounded(px(6.0))
                        .bg(rgb(card_bg))
                        .border_1()
                        .border_color(rgb(border))
                        .text_size(px(self.s(12.0)))
                        .text_color(rgb(fg))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|v, _ev, _w, cx| {
                                v.dispatch_cmd(AppCmd::CopySelectedPlain, cx);
                            }),
                        )
                        .child(SharedString::from(self.tr("Paste Plain").to_string())),
                );
            }
            btns = btns
                .child(
                    div()
                        .id("qp-pin")
                        .px(px(self.s(10.0)))
                        .py(px(self.s(5.0)))
                        .rounded(px(6.0))
                        .bg(rgb(card_bg))
                        .border_1()
                        .border_color(rgb(border))
                        .text_size(px(self.s(12.0)))
                        .text_color(rgb(fg))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|v, _ev, _w, cx| {
                                v.dispatch_cmd(AppCmd::TogglePinSelected, cx);
                            }),
                        )
                        .child(SharedString::from(pin_txt.to_string())),
                )
                .child(
                    div()
                        .id("qp-full")
                        .px(px(self.s(10.0)))
                        .py(px(self.s(5.0)))
                        .rounded(px(6.0))
                        .bg(rgb(card_bg))
                        .border_1()
                        .border_color(rgb(border))
                        .text_size(px(self.s(12.0)))
                        .text_color(rgb(fg))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|v, _ev, _w, cx| {
                                v.dispatch_cmd(AppCmd::ToggleQuickPasteMode, cx);
                            }),
                        )
                        .child(SharedString::from(
                            self.tr("Open Full Window").to_string(),
                        )),
                );

            div()
                .flex_1()
                .h_full()
                .flex()
                .flex_col()
                .p(px(self.s(16.0)))
                .gap(px(self.s(12.0)))
                .child(preview_inner)
                .child(
                    div()
                        .text_size(px(self.s(11.5)))
                        .text_color(rgb(muted))
                        .child(SharedString::from(meta_line)),
                )
                .child(btns)
        } else {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(self.s(12.0)))
                .text_color(rgb(muted))
                .child(SharedString::from(
                    self.tr("No clips match your filter.").to_string(),
                ))
        };

        let search_placeholder = if self.search_query.is_empty() {
            self.tr("Type to filter clipboard history…").to_string()
        } else {
            sanitize_display_text(&self.search_query, false)
        };

        let mut footer = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(self.s(14.0)))
            .py(px(self.s(8.0)))
            .bg(rgb(chrome_bg))
            .border_t_1()
            .border_color(rgb(border))
            .child(
                div()
                    .text_size(px(self.s(11.0)))
                    .text_color(rgb(muted))
                    .child(SharedString::from(
                        self.tr("Up/Down Navigate  ·  Enter Copy  ·  Shift+Enter Plain Text  ·  1-9 Quick Pick  ·  Esc Close")
                            .to_string(),
                    )),
            );

        if self.ws.privacy.exclude_passwords {
            footer = footer.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(self.s(5.0)))
                    .child(
                        img(clip_icon_image(ClipIcon::Lock, 12, muted))
                            .w(px(self.s(12.0)))
                            .h(px(self.s(12.0))),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.0)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(
                                self.tr("Passwords excluded").to_string(),
                            )),
                    ),
            );
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(rgb(bg))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(self.s(8.0)))
                    .px(px(self.s(14.0)))
                    .py(px(self.s(10.0)))
                    .bg(rgb(chrome_bg))
                    .border_b_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(self.s(8.0)))
                            .child(
                                div()
                                    .id("qp-search")
                                    .flex_1()
                                    .flex()
                                    .items_center()
                                    .gap(px(self.s(8.0)))
                                    .px(px(self.s(10.0)))
                                    .py(px(self.s(6.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(bg))
                                    .border_1()
                                    .border_color(rgb(accent))
                                    .child(
                                        img(clip_icon_image(ClipIcon::Search, 14, muted))
                                            .w(px(self.s(14.0)))
                                            .h(px(self.s(14.0))),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(self.s(12.5)))
                                            .text_color(rgb(if self.search_query.is_empty() {
                                                muted
                                            } else {
                                                fg
                                            }))
                                            .child(SharedString::from(search_placeholder)),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(self.s(8.0)))
                                    .py(px(self.s(4.0)))
                                    .rounded(px(5.0))
                                    .bg(rgb(bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .text_size(px(self.s(11.0)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from("Alt+Shift+V")),
                            ),
                    )
                    .child(tab_bar),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(left_list)
                    .child(right_preview),
            )
            .child(footer)
    }

    fn render_modal(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if self.modal == ModalKind::None {
            return None;
        }
        let dark = self.is_dark();
        let card_bg = if dark { 0x24272E } else { 0xFFFFFF };
        let input_bg = if dark { 0x1A1C21 } else { 0xF8F9FB };
        let border = if dark { 0x3D424D } else { 0xD2D6DC };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, card_bg, 0.45);
        let accent = 0x2F7CF6u32;

        let card: Div = match self.modal.clone() {
            ModalKind::NewSnippet {
                title,
                body,
                error,
                ..
            } => {
                let disp_title = sanitize_display_text(prefix_utf8_bytes(&title, 256), false);
                let disp_body =
                    truncate_chars(&sanitize_display_text(prefix_utf8_bytes(&body, 4096), true), 600);
                let mut inner = div()
                    .w(px(self.s(440.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(self.tr("New Snippet").to_string())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(
                                        self.tr("Snippet Title").to_string(),
                                    )),
                            )
                            .child(
                                div()
                                    .id("mod-snip-title")
                                    .px(px(self.s(10.0)))
                                    .py(px(self.s(7.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(input_bg))
                                    .border_1()
                                    .border_color(rgb(
                                        if self.focus_field == FocusField::SnippetTitle {
                                            accent
                                        } else {
                                            border
                                        },
                                    ))
                                    .text_size(px(self.s(12.5)))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.focus_field = FocusField::SnippetTitle;
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(if disp_title.is_empty() {
                                        " ".to_string()
                                    } else {
                                        disp_title
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(
                                        self.tr("Snippet Content").to_string(),
                                    )),
                            )
                            .child(
                                div()
                                    .id("mod-snip-body")
                                    .min_h(px(self.s(76.0)))
                                    .px(px(self.s(10.0)))
                                    .py(px(self.s(7.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(input_bg))
                                    .border_1()
                                    .border_color(rgb(
                                        if self.focus_field == FocusField::SnippetBody {
                                            accent
                                        } else {
                                            border
                                        },
                                    ))
                                    .text_size(px(self.s(12.5)))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.focus_field = FocusField::SnippetBody;
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(if disp_body.is_empty() {
                                        " ".to_string()
                                    } else {
                                        disp_body
                                    })),
                            ),
                    );
                if let Some(err) = error {
                    inner = inner.child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(0xD9383A))
                            .child(SharedString::from(err)),
                    );
                }
                inner.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(self.s(8.0)))
                        .child(
                            div()
                                .id("mod-cancel")
                                .px(px(self.s(12.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(input_bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.close_modal();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Cancel").to_string())),
                        )
                        .child(
                            div()
                                .id("mod-save")
                                .px(px(self.s(14.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(accent))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(0xFFFFFF))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.submit_modal();
                                        v.rebuild_menus();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Save").to_string())),
                        ),
                )
            }
            ModalKind::EditText { text, error, .. } => {
                let disp_text =
                    truncate_chars(&sanitize_display_text(prefix_utf8_bytes(&text, 4096), true), 800);
                let mut inner = div()
                    .w(px(self.s(440.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(self.tr("Edit Clip Text").to_string())),
                    )
                    .child(
                        div()
                            .min_h(px(self.s(96.0)))
                            .px(px(self.s(10.0)))
                            .py(px(self.s(8.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(accent))
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(disp_text)),
                    );
                if let Some(err) = error {
                    inner = inner.child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(0xD9383A))
                            .child(SharedString::from(err)),
                    );
                }
                inner.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(self.s(8.0)))
                        .child(
                            div()
                                .id("mod-edit-cancel")
                                .px(px(self.s(12.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(input_bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.close_modal();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Cancel").to_string())),
                        )
                        .child(
                            div()
                                .id("mod-edit-save")
                                .px(px(self.s(14.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(accent))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(0xFFFFFF))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.submit_modal();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Apply").to_string())),
                        ),
                )
            }
            ModalKind::AddCollection { name, error } => {
                let disp_name = sanitize_display_text(prefix_utf8_bytes(&name, 128), false);
                let mut inner = div()
                    .w(px(self.s(380.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(self.tr("Add Collection").to_string())),
                    )
                    .child(
                        div()
                            .px(px(self.s(10.0)))
                            .py(px(self.s(7.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(accent))
                            .text_size(px(self.s(12.5)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(if disp_name.is_empty() {
                                self.tr("Collection Name").to_string()
                            } else {
                                disp_name
                            })),
                    );
                if let Some(err) = error {
                    inner = inner.child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(0xD9383A))
                            .child(SharedString::from(err)),
                    );
                }
                inner.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(self.s(8.0)))
                        .child(
                            div()
                                .id("mod-col-cancel")
                                .px(px(self.s(12.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(input_bg))
                                .border_1()
                                .border_color(rgb(border))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(fg))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.close_modal();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Cancel").to_string())),
                        )
                        .child(
                            div()
                                .id("mod-col-create")
                                .px(px(self.s(14.0)))
                                .py(px(self.s(6.0)))
                                .rounded(px(6.0))
                                .bg(rgb(accent))
                                .text_size(px(self.s(12.0)))
                                .text_color(rgb(0xFFFFFF))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|v, _ev, _w, cx| {
                                        v.submit_modal();
                                        cx.notify();
                                    }),
                                )
                                .child(SharedString::from(self.tr("Create").to_string())),
                        ),
                )
            }
            ModalKind::Privacy => {
                let excl = self.ws.privacy.exclude_passwords;
                let days = self.ws.privacy.retention_days;
                let mut ret_row = div().flex().gap(px(self.s(8.0)));
                for (d, lbl_key) in [(7u32, "7 days"), (30, "30 days"), (90, "90 days")] {
                    let active = days == d;
                    ret_row = ret_row.child(
                        div()
                            .id(("ret-days", d as usize))
                            .px(px(self.s(10.0)))
                            .py(px(self.s(5.0)))
                            .rounded(px(6.0))
                            .bg(rgb(if active { accent } else { input_bg }))
                            .border_1()
                            .border_color(rgb(if active { accent } else { border }))
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(if active { 0xFFFFFF } else { fg }))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |v, _ev, _w, cx| {
                                    v.ws.privacy.retention_days = d;
                                    v.persist_ws();
                                    cx.notify();
                                }),
                            )
                            .child(SharedString::from(self.tr(lbl_key).to_string())),
                    );
                }
                div()
                    .w(px(self.s(440.0)))
                    .flex()
                    .flex_col()
                    .gap(px(self.s(12.0)))
                    .p(px(self.s(18.0)))
                    .rounded(px(10.0))
                    .bg(rgb(card_bg))
                    .border_1()
                    .border_color(rgb(border))
                    .child(
                        div()
                            .text_size(px(self.s(15.0)))
                            .text_color(rgb(fg))
                            .child(SharedString::from(
                                self.tr("Privacy & Retention").to_string(),
                            )),
                    )
                    .child(
                        div()
                            .id("priv-toggle-pw")
                            .flex()
                            .items_center()
                            .gap(px(self.s(10.0)))
                            .p(px(self.s(10.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.ws.privacy.exclude_passwords =
                                        !v.ws.privacy.exclude_passwords;
                                    v.persist_ws();
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .w(px(self.s(14.0)))
                                    .h(px(self.s(14.0)))
                                    .rounded(px(3.0))
                                    .bg(rgb(if excl { accent } else { card_bg }))
                                    .border_1()
                                    .border_color(rgb(if excl { accent } else { border })),
                            )
                            .child(
                                div()
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(fg))
                                    .child(SharedString::from(
                                        self.tr("Exclude passwords and secrets automatically")
                                            .to_string(),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(self.s(6.0)))
                            .child(
                                div()
                                    .text_size(px(self.s(11.5)))
                                    .text_color(rgb(muted))
                                    .child(SharedString::from(
                                        self.tr("Keep unpinned history for").to_string(),
                                    )),
                            )
                            .child(ret_row),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(11.5)))
                            .text_color(rgb(muted))
                            .child(SharedString::from(
                                self.tr("Clipboard history is stored privately on this computer.")
                                    .to_string(),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .id("priv-close")
                                    .px(px(self.s(14.0)))
                                    .py(px(self.s(6.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .text_size(px(self.s(12.0)))
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _ev, _w, cx| {
                                            v.close_modal();
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(self.tr("Close").to_string())),
                            ),
                    )
            }
            ModalKind::None => unreachable!(),
        };

        Some(
            div()
                .id("modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x00000055))
                .flex()
                .items_center()
                .justify_center()
                .child(card),
        )
    }
}

impl Focusable for ClipboardView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ClipboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for evicted in drain_evicted_aa_images() {
            let _ = window.drop_image(evicted);
        }
        for evicted in self.evicted_images.drain(..) {
            let _ = window.drop_image(evicted);
        }

        if self.mode == WindowMode::QuickPaste {
            let qp = self.render_quick_paste(cx);
            return div()
                .id("clipboard-root-qp")
                .track_focus(&self.focus_handle)
                .size_full()
                .flex()
                .flex_col()
                .on_key_down(cx.listener(Self::handle_key_down))
                .child(qp);
        }

        let dark = self.is_dark();
        let bg_chrome = if dark { 0x262930 } else { 0xEFEFF1 };
        let border = if dark { 0x353942 } else { 0xD2D6DC };
        let input_bg = if dark { 0x1A1C21 } else { 0xFFFFFF };
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg_chrome, 0.45);
        let accent = 0x2F7CF6u32;

        // 1. Native Haiku Menu Bar
        let entity = cx.entity().clone();
        let entity_h = entity.clone();
        let entity_s = entity.clone();
        let menu_bar = renku_menu_bar_interactive(
            &self.theme,
            &self.menu_state,
            move |idx, _ev, _w, cx| {
                entity.update(cx, |v, cx| {
                    v.menu_state.toggle(idx);
                    cx.notify();
                });
            },
            move |idx, _w, cx| {
                entity_h.update(cx, |v, cx| {
                    if v.menu_state.open_menu.is_some() {
                        v.menu_state.open_menu = Some(idx);
                        cx.notify();
                    }
                });
            },
            move |menu_idx, item_idx, _ev, _w, cx| {
                entity_s.update(cx, |v, cx| {
                    if let Some(Some(cmd)) = v
                        .menu_cmds
                        .get(menu_idx)
                        .and_then(|m| m.get(item_idx))
                        .copied()
                    {
                        v.dispatch_cmd(cmd, cx);
                    }
                });
            },
        );

        // 2. Clean icon-free Toolbar
        let seg_filters = [
            (SidebarFilter::All, self.tr("All")),
            (SidebarFilter::Kind(ClipKind::Text), self.tr("Text")),
            (SidebarFilter::Kind(ClipKind::Image), self.tr("Images")),
            (SidebarFilter::Kind(ClipKind::Link), self.tr("Links")),
            (SidebarFilter::Kind(ClipKind::Code), self.tr("Code")),
            (SidebarFilter::Kind(ClipKind::Color), self.tr("Colors")),
        ];
        let mut seg_bar = div()
            .flex()
            .items_center()
            .p(px(2.0))
            .rounded(px(6.0))
            .bg(rgb(if dark { 0x1E2025 } else { 0xE5E7EB }))
            .border_1()
            .border_color(rgb(border));

        for (idx, (filt, lbl)) in seg_filters.into_iter().enumerate() {
            let active = self.filter == filt;
            seg_bar = seg_bar.child(
                div()
                    .id(("tb-seg", idx))
                    .px(px(self.s(10.0)))
                    .py(px(self.s(4.0)))
                    .rounded(px(5.0))
                    .bg(rgb(if active {
                        if dark { 0x353942 } else { 0xFFFFFF }
                    } else if dark {
                        0x1E2025
                    } else {
                        0xE5E7EB
                    }))
                    .text_size(px(self.s(12.0)))
                    .text_color(rgb(if active { fg } else { muted }))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _ev, _w, cx| {
                            v.filter = filt.clone();
                            v.feed_scroll_offset = 0;
                            v.ensure_valid_selection();
                            v.rebuild_menus();
                            cx.notify();
                        }),
                    )
                    .child(SharedString::from(lbl.to_string())),
            );
        }

        let search_text = if self.search_query.is_empty() {
            self.tr("Search clipboard history…").to_string()
        } else {
            sanitize_display_text(&self.search_query, false)
        };
        let pause_lbl = if self.ws.privacy.paused {
            self.tr("Resume")
        } else {
            self.tr("Pause")
        };
        let pause_icon = if self.ws.privacy.paused {
            ClipIcon::Play
        } else {
            ClipIcon::Pause
        };

        let toolbar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(self.s(10.0)))
            .px(px(self.s(12.0)))
            .py(px(self.s(8.0)))
            .bg(rgb(bg_chrome))
            .border_b_1()
            .border_color(rgb(border))
            .child(
                div()
                    .id("tb-search")
                    .w(px(self.s(220.0)))
                    .flex()
                    .items_center()
                    .gap(px(self.s(7.0)))
                    .px(px(self.s(9.0)))
                    .py(px(self.s(5.0)))
                    .rounded(px(6.0))
                    .bg(rgb(input_bg))
                    .border_1()
                    .border_color(rgb(if self.focus_field == FocusField::Search {
                        accent
                    } else {
                        border
                    }))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|v, _ev, _w, cx| {
                            v.focus_field = FocusField::Search;
                            cx.notify();
                        }),
                    )
                    .child(
                        img(clip_icon_image(ClipIcon::Search, 13, muted))
                            .w(px(self.s(13.0)))
                            .h(px(self.s(13.0))),
                    )
                    .child(
                        div()
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(if self.search_query.is_empty() {
                                muted
                            } else {
                                fg
                            }))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(SharedString::from(search_text)),
                    ),
            )
            .child(seg_bar)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(self.s(8.0)))
                    .child(
                        div()
                            .id("tb-pause")
                            .flex()
                            .items_center()
                            .gap(px(self.s(5.0)))
                            .px(px(self.s(10.0)))
                            .py(px(self.s(5.0)))
                            .rounded(px(6.0))
                            .bg(rgb(input_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(fg))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.dispatch_cmd(AppCmd::TogglePause, cx);
                                }),
                            )
                            .child(
                                img(clip_icon_image(pause_icon, 12, fg))
                                    .w(px(self.s(12.0)))
                                    .h(px(self.s(12.0))),
                            )
                            .child(SharedString::from(pause_lbl.to_string())),
                    )
                    .child(
                        div()
                            .id("tb-new-snippet")
                            .px(px(self.s(12.0)))
                            .py(px(self.s(5.0)))
                            .rounded(px(6.0))
                            .bg(rgb(accent))
                            .text_size(px(self.s(12.0)))
                            .text_color(rgb(0xFFFFFF))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|v, _ev, _w, cx| {
                                    v.dispatch_cmd(AppCmd::NewSnippet, cx);
                                }),
                            )
                            .child(SharedString::from(self.tr("+ New Snippet").to_string())),
                    ),
            );

        // 3. 3-Pane Workspace Body
        let sidebar = self.render_sidebar(cx);
        let feed = self.render_feed(cx);
        let inspector = self.render_inspector(cx);

        let mut root = div()
            .id("clipboard-root")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(self.theme.panel_bg))
            .on_key_down(cx.listener(Self::handle_key_down))
            .child(menu_bar)
            .child(toolbar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(sidebar)
                    .child(feed)
                    .child(inspector),
            );

        // Native right-click contextual menu
        if let Some(ctx_menu) = self.context_menu.clone() {
            let is_text = self
                .ws
                .clips
                .iter()
                .find(|c| c.id == ctx_menu.clip_id)
                .is_some_and(|c| c.kind != ClipKind::Image);
            let items = vec![
                MenuItem::action(self.tr("Copy")).with_shortcut("Alt+C"),
                MenuItem::action(self.tr("Copy as Plain Text"))
                    .with_shortcut("Shift+Enter")
                    .with_enabled(is_text),
                MenuItem::Separator,
                MenuItem::action(self.tr("Pin / Unpin")).with_shortcut("Alt+P"),
                MenuItem::action(self.tr("Save as Snippet…")).with_enabled(is_text),
                MenuItem::action(self.tr("Edit Text…"))
                    .with_shortcut("Alt+E")
                    .with_enabled(is_text),
                MenuItem::Separator,
                MenuItem::action(self.tr("Delete")).with_shortcut("Del"),
            ];
            let entity_ctx = cx.entity().clone();
            let clip_id = ctx_menu.clip_id.clone();
            root = root
                .child(
                    div()
                        .id("ctx-backdrop")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|v, _ev, _w, cx| {
                                v.context_menu = None;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|v, _ev, _w, cx| {
                                v.context_menu = None;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Middle,
                            cx.listener(|v, _ev, _w, cx| {
                                v.context_menu = None;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(ctx_menu.x))
                        .top(px(ctx_menu.y))
                        .child(renku_popup_menu_items(
                            &self.theme,
                            &items,
                            None,
                            self.s(210.0),
                            move |idx, _ev, _w, cx| {
                                entity_ctx.update(cx, |v, cx| {
                                    v.selected_clip_id = Some(clip_id.clone());
                                    let cmd = match idx {
                                        0 => Some(AppCmd::CopySelected),
                                        1 => Some(AppCmd::CopySelectedPlain),
                                        3 => Some(AppCmd::TogglePinSelected),
                                        4 => Some(AppCmd::SaveSelectedAsSnippet),
                                        5 => Some(AppCmd::EditSelected),
                                        7 => Some(AppCmd::DeleteSelected),
                                        _ => None,
                                    };
                                    if let Some(c) = cmd {
                                        v.dispatch_cmd(c, cx);
                                    }
                                });
                            },
                        )),
                );
        }

        // Menu bar dismiss backdrop
        let entity_b = cx.entity().clone();
        if let Some(backdrop) = renku_menu_bar_backdrop(
            &self.theme,
            self.menu_state.open_menu.is_some(),
            move |_ev, _w, cx| {
                entity_b.update(cx, |v, cx| {
                    v.menu_state.close();
                    cx.notify();
                });
            },
        ) {
            root = root.child(backdrop);
        }

        // Modal dialog overlay
        if let Some(modal) = self.render_modal(cx) {
            root = root.child(modal);
        }

        root
    }
}
