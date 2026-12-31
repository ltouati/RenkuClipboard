// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Crisp 4×4 supersampled anti-aliased icons for RenkuClipboard (`renku_kit::AaCanvas`),
//! avoiding missing Noto Sans Unicode glyphs (tofu `▯`) on Haiku.

use gpui::ImageSource;
use renku_kit::{AaCanvas, aa_cache_key, cached_aa_image};

const ICON_TAG: u32 = 0x5243_4C50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipIcon {
    AllClips,
    Pin,
    Text,
    Image,
    Link,
    Code,
    Color,
    Search,
    Pause,
    Play,
    Lock,
    Check,
    Snippet,
    DemoThumb,
}

pub fn clip_icon_image(icon: ClipIcon, size_px: u32, color_rgb: u32) -> ImageSource {
    let sz = size_px.clamp(10, 64);
    let key = aa_cache_key(ICON_TAG, &(icon, sz, color_rgb));
    ImageSource::Render(cached_aa_image(key, move || {
        rasterize_icon(icon, sz, color_rgb)
    }))
}

fn rasterize_icon(icon: ClipIcon, sz: u32, rgb: u32) -> AaCanvas {
    let mut c = AaCanvas::new(sz, sz, 0x000000, 0);
    let f = sz as f32;
    let sw = (f * 0.11).max(1.25);

    match icon {
        ClipIcon::AllClips => {
            c.stroke_line(f * 0.22, f * 0.20, f * 0.78, f * 0.20, sw, rgb);
            c.stroke_line(f * 0.22, f * 0.20, f * 0.22, f * 0.84, sw, rgb);
            c.stroke_line(f * 0.78, f * 0.20, f * 0.78, f * 0.84, sw, rgb);
            c.stroke_line(f * 0.22, f * 0.84, f * 0.78, f * 0.84, sw, rgb);
            c.stroke_line(f * 0.36, f * 0.14, f * 0.64, f * 0.14, sw * 1.2, rgb);
            c.stroke_line(f * 0.34, f * 0.42, f * 0.66, f * 0.42, sw, rgb);
            c.stroke_line(f * 0.34, f * 0.60, f * 0.58, f * 0.60, sw, rgb);
        }
        ClipIcon::Pin => {
            c.fill_circle(f * 0.56, f * 0.38, f * 0.22, rgb);
            c.stroke_line(f * 0.44, f * 0.52, f * 0.22, f * 0.80, sw * 1.2, rgb);
        }
        ClipIcon::Text => {
            c.stroke_line(f * 0.18, f * 0.28, f * 0.82, f * 0.28, sw * 1.05, rgb);
            c.stroke_line(f * 0.18, f * 0.50, f * 0.82, f * 0.50, sw * 1.05, rgb);
            c.stroke_line(f * 0.18, f * 0.72, f * 0.62, f * 0.72, sw * 1.05, rgb);
        }
        ClipIcon::Check => {
            c.stroke_line(f * 0.20, f * 0.54, f * 0.42, f * 0.76, sw * 1.5, rgb);
            c.stroke_line(f * 0.42, f * 0.76, f * 0.82, f * 0.26, sw * 1.5, rgb);
        }
        ClipIcon::Image => {
            c.stroke_line(f * 0.16, f * 0.22, f * 0.84, f * 0.22, sw, rgb);
            c.stroke_line(f * 0.16, f * 0.22, f * 0.16, f * 0.78, sw, rgb);
            c.stroke_line(f * 0.84, f * 0.22, f * 0.84, f * 0.78, sw, rgb);
            c.stroke_line(f * 0.16, f * 0.78, f * 0.84, f * 0.78, sw, rgb);
            c.fill_circle(f * 0.36, f * 0.40, f * 0.08, rgb);
            c.stroke_line(f * 0.24, f * 0.70, f * 0.48, f * 0.48, sw, rgb);
            c.stroke_line(f * 0.48, f * 0.48, f * 0.64, f * 0.64, sw, rgb);
            c.stroke_line(f * 0.64, f * 0.64, f * 0.76, f * 0.54, sw, rgb);
        }
        ClipIcon::Link => {
            c.stroke_circle_directional(
                f * 0.36,
                f * 0.62,
                (f * 0.16 - sw * 0.5).max(1.0),
                f * 0.16 + sw * 0.5,
                rgb,
                rgb,
            );
            c.stroke_circle_directional(
                f * 0.64,
                f * 0.38,
                (f * 0.16 - sw * 0.5).max(1.0),
                f * 0.16 + sw * 0.5,
                rgb,
                rgb,
            );
            c.stroke_line(f * 0.42, f * 0.56, f * 0.58, f * 0.44, sw * 1.1, rgb);
        }
        ClipIcon::Code => {
            c.stroke_line(f * 0.36, f * 0.28, f * 0.16, f * 0.50, sw * 1.1, rgb);
            c.stroke_line(f * 0.16, f * 0.50, f * 0.36, f * 0.72, sw * 1.1, rgb);
            c.stroke_line(f * 0.64, f * 0.28, f * 0.84, f * 0.50, sw * 1.1, rgb);
            c.stroke_line(f * 0.84, f * 0.50, f * 0.64, f * 0.72, sw * 1.1, rgb);
            c.stroke_line(f * 0.54, f * 0.24, f * 0.46, f * 0.76, sw, rgb);
        }
        ClipIcon::Color => {
            c.stroke_circle_directional(
                f * 0.50,
                f * 0.50,
                (f * 0.32 - sw * 0.5).max(1.0),
                f * 0.32 + sw * 0.5,
                rgb,
                rgb,
            );
            c.fill_circle(f * 0.38, f * 0.42, f * 0.08, 0xE5484D);
            c.fill_circle(f * 0.58, f * 0.38, f * 0.08, 0x2F7CF6);
            c.fill_circle(f * 0.48, f * 0.60, f * 0.08, 0xFFCB00);
        }
        ClipIcon::Search => {
            c.stroke_circle_directional(
                f * 0.43,
                f * 0.43,
                (f * 0.25 - sw * 0.5).max(1.0),
                f * 0.25 + sw * 0.5,
                rgb,
                rgb,
            );
            c.stroke_line(f * 0.62, f * 0.62, f * 0.84, f * 0.84, sw * 1.1, rgb);
        }
        ClipIcon::Pause => {
            c.stroke_line(f * 0.36, f * 0.24, f * 0.36, f * 0.76, sw * 1.5, rgb);
            c.stroke_line(f * 0.64, f * 0.24, f * 0.64, f * 0.76, sw * 1.5, rgb);
        }
        ClipIcon::Play => {
            c.stroke_line(f * 0.32, f * 0.22, f * 0.76, f * 0.50, sw * 1.3, rgb);
            c.stroke_line(f * 0.76, f * 0.50, f * 0.32, f * 0.78, sw * 1.3, rgb);
            c.stroke_line(f * 0.32, f * 0.22, f * 0.32, f * 0.78, sw * 1.3, rgb);
        }
        ClipIcon::Lock => {
            c.stroke_circle_directional(
                f * 0.50,
                f * 0.36,
                (f * 0.18 - sw * 0.5).max(1.0),
                f * 0.18 + sw * 0.5,
                rgb,
                rgb,
            );
            c.stroke_line(f * 0.26, f * 0.46, f * 0.74, f * 0.46, sw * 1.2, rgb);
            c.stroke_line(f * 0.26, f * 0.46, f * 0.26, f * 0.82, sw * 1.2, rgb);
            c.stroke_line(f * 0.74, f * 0.46, f * 0.74, f * 0.82, sw * 1.2, rgb);
            c.stroke_line(f * 0.26, f * 0.82, f * 0.74, f * 0.82, sw * 1.2, rgb);
        }
        ClipIcon::Snippet => {
            c.stroke_line(f * 0.20, f * 0.18, f * 0.66, f * 0.18, sw, rgb);
            c.stroke_line(f * 0.66, f * 0.18, f * 0.80, f * 0.32, sw, rgb);
            c.stroke_line(f * 0.80, f * 0.32, f * 0.80, f * 0.82, sw, rgb);
            c.stroke_line(f * 0.20, f * 0.18, f * 0.20, f * 0.82, sw, rgb);
            c.stroke_line(f * 0.20, f * 0.82, f * 0.80, f * 0.82, sw, rgb);
            c.stroke_line(f * 0.32, f * 0.46, f * 0.66, f * 0.46, sw, rgb);
            c.stroke_line(f * 0.32, f * 0.64, f * 0.56, f * 0.64, sw, rgb);
        }
        ClipIcon::DemoThumb => {
            // Crisp miniature BeOS Calendar preview thumbnail for --demo showcase
            c.stroke_line(f * 0.08, f * 0.14, f * 0.40, f * 0.14, f * 0.14, 0xFFCB00);
            c.stroke_line(f * 0.08, f * 0.24, f * 0.92, f * 0.24, sw, 0xC6C6C6);
            c.stroke_line(f * 0.08, f * 0.24, f * 0.08, f * 0.88, sw, 0xC6C6C6);
            c.stroke_line(f * 0.92, f * 0.24, f * 0.92, f * 0.88, sw, 0xC6C6C6);
            c.stroke_line(f * 0.08, f * 0.88, f * 0.92, f * 0.88, sw, 0xC6C6C6);
            c.stroke_line(f * 0.32, f * 0.26, f * 0.32, f * 0.86, sw * 0.8, 0xD8DCE3);
            c.stroke_line(f * 0.42, f * 0.40, f * 0.82, f * 0.40, f * 0.10, 0x4A90E2);
            c.stroke_line(f * 0.42, f * 0.58, f * 0.72, f * 0.58, f * 0.10, 0x2EA056);
            c.stroke_line(f * 0.42, f * 0.74, f * 0.80, f * 0.74, f * 0.10, 0xFFCB00);
        }
    }

    c
}
