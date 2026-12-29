// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Domain models for RenkuClipboard (clips, snippet collections, privacy policy,
//! sidebar filters, and deterministic showcase demo data).

use crate::classify::{classify_text, parse_color};
use crate::fs_util::{sanitize_display_text, sha256_hex, truncate_chars};
use serde::{Deserialize, Serialize};

pub const CLIPBOARD_APP_SIGNATURE: &str = "application/x-vnd.RenkuOS-Clipboard";
pub const DEFAULT_COLLECTION_ID: &str = "col-git-shell";
pub const SCHEMA_VERSION: u32 = 1;

pub const COLLECTION_PALETTE: &[&str] = &[
    "#2F7CF6", "#E69B00", "#8E44AD", "#22A055", "#E5484D", "#0E9AA7",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipKind {
    Text,
    Image,
    Link,
    Code,
    Color,
}

impl ClipKind {
    pub fn label_key(self) -> &'static str {
        match self {
            Self::Text => "Plain Text",
            Self::Image => "Image",
            Self::Link => "Link",
            Self::Code => "Code",
            Self::Color => "Color",
        }
    }

    pub fn detail_type_key(self) -> &'static str {
        match self {
            Self::Text => "Plain Text",
            Self::Image => "PNG Image",
            Self::Link => "Web Link",
            Self::Code => "Source Code",
            Self::Color => "Color Swatch",
        }
    }

    pub fn from_cli_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" | "plain" => Some(Self::Text),
            "image" | "images" | "png" => Some(Self::Image),
            "link" | "links" | "url" => Some(Self::Link),
            "code" | "cli" => Some(Self::Code),
            "color" | "colors" => Some(Self::Color),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipEntry {
    pub id: String,
    pub kind: ClipKind,
    pub text: String,
    #[serde(default)]
    pub image_file: Option<String>,
    #[serde(default)]
    pub image_width: Option<u32>,
    #[serde(default)]
    pub image_height: Option<u32>,
    #[serde(default)]
    pub image_bytes: Option<usize>,
    #[serde(default)]
    pub source_app: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub snippet_collection: Option<String>,
    #[serde(default)]
    pub snippet_title: Option<String>,
    pub content_hash: String,
}

impl ClipEntry {
    pub fn text_content_hash(text: &str) -> String {
        sha256_hex(format!("text:{text}").as_bytes())
    }

    pub fn snippet_content_hash(collection_id: &str, title: &str, body: &str) -> String {
        sha256_hex(format!("snippet:{collection_id}:{title}:{body}").as_bytes())
    }

    pub fn new_text(text: String, source_app: Option<String>, now: u64) -> Self {
        let kind = classify_text(&text);
        let hash = Self::text_content_hash(&text);
        let id = format!("clip-{}", &hash[..12]);
        Self {
            id,
            kind,
            text,
            image_file: None,
            image_width: None,
            image_height: None,
            image_bytes: None,
            source_app: source_app.map(|s| sanitize_display_text(&s, false)),
            created_at: now,
            pinned: false,
            snippet_collection: None,
            snippet_title: None,
            content_hash: hash,
        }
    }

    pub fn new_snippet(
        title: String,
        body: String,
        collection_id: String,
        now: u64,
    ) -> Result<Self, String> {
        let clean_title = sanitize_display_text(title.trim(), false);
        if clean_title.is_empty() {
            return Err("snippet title cannot be empty".to_string());
        }
        if body.trim().is_empty() {
            return Err("snippet body cannot be empty".to_string());
        }
        let kind = classify_text(&body);
        let hash = Self::snippet_content_hash(&collection_id, &clean_title, &body);
        let id = format!("snip-{}", &hash[..12]);
        Ok(Self {
            id,
            kind,
            text: body,
            image_file: None,
            image_width: None,
            image_height: None,
            image_bytes: None,
            source_app: None,
            created_at: now,
            pinned: true,
            snippet_collection: Some(collection_id),
            snippet_title: Some(clean_title),
            content_hash: hash,
        })
    }

    /// Updates a non-image clip's text while keeping `kind` and `content_hash` consistent.
    pub fn update_text(&mut self, new_text: String) -> Result<(), String> {
        if self.kind == ClipKind::Image {
            return Err("cannot edit text of an image clip".to_string());
        }
        if new_text.trim().is_empty() {
            return Err("text cannot be empty".to_string());
        }
        self.kind = classify_text(&new_text);
        self.text = new_text;
        self.recompute_hash();
        Ok(())
    }

    pub fn recompute_hash(&mut self) {
        if self.kind == ClipKind::Image {
            return;
        }
        if let Some(ref col) = self.snippet_collection {
            let title = self.snippet_title.as_deref().unwrap_or("");
            self.content_hash = Self::snippet_content_hash(col, title, &self.text);
        } else {
            self.content_hash = Self::text_content_hash(&self.text);
        }
    }

    pub fn is_snippet(&self) -> bool {
        self.snippet_collection.is_some()
    }

    /// Clean single-line preview title for the list row.
    pub fn preview_title(&self) -> String {
        if let Some(title) = &self.snippet_title
            && !title.trim().is_empty()
        {
            return truncate_chars(&sanitize_display_text(title, false), 60);
        }
        if self.kind == ClipKind::Image {
            let name = sanitize_display_text(self.text.trim(), false);
            return if name.is_empty() {
                "Image Clip.png".to_string()
            } else {
                truncate_chars(&name, 60)
            };
        }
        let first = self
            .text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        truncate_chars(&sanitize_display_text(first, false), 64)
    }

    /// Compact secondary preview line (for snippets or color/image metadata).
    pub fn secondary_summary(&self) -> Option<String> {
        if self.snippet_title.is_some() {
            let first = self
                .text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("");
            return Some(truncate_chars(&sanitize_display_text(first, false), 56));
        }
        if self.kind == ClipKind::Color
            && let Some(c) = parse_color(&self.text)
        {
            return Some(c.rgb_label);
        }
        if self.kind == ClipKind::Image
            && let (Some(w), Some(h)) = (self.image_width, self.image_height)
        {
            return Some(format!("{w}×{h}"));
        }
        None
    }

    pub fn char_count(&self) -> usize {
        self.text.chars().count()
    }

    pub fn line_count(&self) -> usize {
        if self.text.is_empty() {
            0
        } else {
            self.text.lines().count().max(1)
        }
    }

    pub fn color_rgb(&self) -> Option<u32> {
        if self.kind == ClipKind::Color {
            parse_color(&self.text).map(|c| c.rgb_u32)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetCollection {
    pub id: String,
    pub name: String,
    pub color_hex: String,
}

impl SnippetCollection {
    pub fn color_u32(&self) -> u32 {
        parse_color(&self.color_hex)
            .map(|c| c.rgb_u32)
            .unwrap_or(0x2F7CF6)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacyConfig {
    #[serde(default)]
    pub paused: bool,
    #[serde(default = "default_true")]
    pub exclude_passwords: bool,
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    #[serde(default = "default_max_items")]
    pub max_items: usize,
    #[serde(default = "default_excluded_apps")]
    pub excluded_apps: Vec<String>,
}

fn default_true() -> bool {
    true
}
fn default_retention_days() -> u32 {
    30
}
fn default_max_items() -> usize {
    500
}
fn default_excluded_apps() -> Vec<String> {
    vec!["Passwords".to_string(), "KeePassXC".to_string()]
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            paused: false,
            exclude_passwords: true,
            retention_days: 30,
            max_items: 500,
            excluded_apps: default_excluded_apps(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarFilter {
    All,
    Pinned,
    Kind(ClipKind),
    SnippetsAll,
    Collection(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardWorkspace {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub clips: Vec<ClipEntry>,
    #[serde(default = "default_collections")]
    pub collections: Vec<SnippetCollection>,
    #[serde(default)]
    pub privacy: PrivacyConfig,
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

pub fn default_collections() -> Vec<SnippetCollection> {
    vec![
        SnippetCollection {
            id: DEFAULT_COLLECTION_ID.to_string(),
            name: "Git & Shell".to_string(),
            color_hex: "#2F7CF6".to_string(),
        },
        SnippetCollection {
            id: "col-work-replies".to_string(),
            name: "Work Replies".to_string(),
            color_hex: "#E69B00".to_string(),
        },
        SnippetCollection {
            id: "col-signatures".to_string(),
            name: "Signatures".to_string(),
            color_hex: "#8E44AD".to_string(),
        },
    ]
}

impl Default for ClipboardWorkspace {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            clips: Vec::new(),
            collections: default_collections(),
            privacy: PrivacyConfig::default(),
        }
    }
}

impl ClipboardWorkspace {
    pub fn filtered_clips(&self, filter: &SidebarFilter, query: &str) -> Vec<&ClipEntry> {
        let q = query.trim().to_lowercase();
        let mut items: Vec<&ClipEntry> = self
            .clips
            .iter()
            .filter(|c| match filter {
                SidebarFilter::All => true,
                SidebarFilter::Pinned => c.pinned,
                SidebarFilter::Kind(k) => c.kind == *k,
                SidebarFilter::SnippetsAll => c.is_snippet(),
                SidebarFilter::Collection(id) => c.snippet_collection.as_deref() == Some(id.as_str()),
            })
            .filter(|c| {
                if q.is_empty() {
                    return true;
                }
                c.text.to_lowercase().contains(&q)
                    || c.snippet_title
                        .as_deref()
                        .is_some_and(|t| t.to_lowercase().contains(&q))
                    || c.source_app
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&q))
            })
            .collect();
        items.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        items
    }

    pub fn count_all(&self) -> usize {
        self.clips.len()
    }
    pub fn count_pinned(&self) -> usize {
        self.clips.iter().filter(|c| c.pinned).count()
    }
    pub fn count_kind(&self, kind: ClipKind) -> usize {
        self.clips.iter().filter(|c| c.kind == kind).count()
    }
    pub fn count_collection(&self, id: &str) -> usize {
        self.clips
            .iter()
            .filter(|c| c.snippet_collection.as_deref() == Some(id))
            .count()
    }

    pub fn collection_name(&self, id: &str) -> Option<&str> {
        self.collections
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.as_str())
    }

    pub fn has_collection(&self, id: &str) -> bool {
        self.collections.iter().any(|c| c.id == id)
    }

    /// Generates an in-memory read-only showcase workspace matching our BeOS concept mockup.
    pub fn demo(now: u64) -> Self {
        let mut ws = Self::default();

        if let Ok(snip) = ClipEntry::new_snippet(
            "SSH Deploy Command".to_string(),
            "ssh user@renku.local 'renku-auto-update'".to_string(),
            DEFAULT_COLLECTION_ID.to_string(),
            now.saturating_sub(3 * 3600),
        ) {
            ws.clips.push(snip);
        }

        ws.clips.push(ClipEntry::new_text(
            "cargo test --locked --workspace\ncargo clippy --all-targets -- -D warnings"
                .to_string(),
            Some("Terminal".to_string()),
            now.saturating_sub(120),
        ));

        ws.clips.push(ClipEntry {
            id: "clip-demo-img".to_string(),
            kind: ClipKind::Image,
            text: "Calendar Week Mockup.png".to_string(),
            image_file: None,
            image_width: Some(1280),
            image_height: Some(800),
            image_bytes: Some(184_320),
            source_app: Some("Capture".to_string()),
            created_at: now.saturating_sub(8 * 60),
            pinned: false,
            snippet_collection: None,
            snippet_title: None,
            content_hash: sha256_hex(b"demo-image"),
        });

        ws.clips.push(ClipEntry::new_text(
            "#FFCB00".to_string(),
            Some("Preview".to_string()),
            now.saturating_sub(19 * 60),
        ));

        ws.clips.push(ClipEntry::new_text(
            "https://github.com/ltouati/RenkuCalendar".to_string(),
            Some("WebPositive".to_string()),
            now.saturating_sub(42 * 60),
        ));

        ws.clips.push(ClipEntry::new_text(
            "Let's ship the clipboard manager with instant search and smart filters.".to_string(),
            Some("Notes".to_string()),
            now.saturating_sub(3600),
        ));

        ws.clips.push(ClipEntry::new_text(
            "{\"app\":\"RenkuClipboard\",\"version\":\"0.1.0\",\"theme\":\"beos\"}".to_string(),
            Some("Terminal".to_string()),
            now.saturating_sub(2 * 86_400),
        ));

        ws
    }
}

/// Formats a compact human-readable relative age (`Just now`, `2m ago`, `1h ago`, `3d ago`).
pub fn format_relative_age(created_at: u64, now: u64) -> String {
    let diff = now.saturating_sub(created_at);
    if diff < 60 {
        "Just now".to_string()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86_400)
    }
}
