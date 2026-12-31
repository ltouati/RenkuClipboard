// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

#![forbid(unsafe_code)]

use gpui::{
    AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowKind, WindowOptions,
    point, px, size,
};
use gpui_renku::RenkuPlatform;
use renku_clipboard_app::cli::{is_cli_subcommand, print_help, run_cli};
use renku_clipboard_app::daemon::{
    default_boot_launch_dir, resolve_daemon_binary, set_background_capture_in,
};
use renku_clipboard_app::shortcuts::install_clipboard_shortcuts;
use renku_clipboard_app::ui::{ClipboardLaunchConfig, ClipboardView, WindowMode};
use renku_clipboard_core::fs_util::{default_data_dir, validate_abs_path};
use renku_clipboard_core::i18n::Catalog;
use renku_clipboard_core::model::CLIPBOARD_APP_SIGNATURE;
use renku_kit::HaikuTheme;
use renku_window::WindowFlags;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = raw_args.first() {
        if first == "-h" || first == "--help" {
            print_help();
            return ExitCode::SUCCESS;
        }
        if is_cli_subcommand(first) {
            return match run_cli(first, &raw_args[1..]) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    ExitCode::FAILURE
                }
            };
        }
    }

    let mut force_dark: Option<bool> = None;
    let mut locale_override: Option<String> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut e2e_actions_path: Option<PathBuf> = None;
    let mut demo_mode = false;
    let mut quick_paste = false;
    let mut do_install_shortcuts = false;
    let mut do_install_autostart = false;
    let mut do_uninstall_autostart = false;
    let mut headless_frames: Option<u32> = None;

    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "--install-shortcuts" => do_install_shortcuts = true,
            "--install-autostart" => do_install_autostart = true,
            "--uninstall-autostart" => do_uninstall_autostart = true,
            "--quick-paste" => quick_paste = true,
            "--dark" => force_dark = Some(true),
            "--light" => force_dark = Some(false),
            "--demo" => demo_mode = true,
            "--locale" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --locale");
                    return ExitCode::FAILURE;
                };
                locale_override = Some(v.clone());
                i += 1;
            }
            "--data-dir" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --data-dir");
                    return ExitCode::FAILURE;
                };
                match validate_abs_path(v, "--data-dir") {
                    Ok(p) => data_dir = Some(p),
                    Err(e) => {
                        eprintln!("[ERROR] {e}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 1;
            }
            "--e2e-actions" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --e2e-actions");
                    return ExitCode::FAILURE;
                };
                match validate_abs_path(v, "--e2e-actions") {
                    Ok(p) => e2e_actions_path = Some(p),
                    Err(e) => {
                        eprintln!("[ERROR] {e}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 1;
            }
            "--headless-frames" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --headless-frames");
                    return ExitCode::FAILURE;
                };
                let Ok(n) = v.parse::<u32>() else {
                    eprintln!("[ERROR] invalid --headless-frames '{v}'");
                    return ExitCode::FAILURE;
                };
                headless_frames = Some(n.clamp(1, 300));
                i += 1;
            }
            other => {
                eprintln!("[ERROR] unknown option '{other}' (run with --help)");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    if do_install_shortcuts {
        return match install_clipboard_shortcuts() {
            Ok(msgs) => {
                for m in msgs {
                    println!("{m}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("[ERROR] {e}");
                ExitCode::FAILURE
            }
        };
    }

    if do_install_autostart && do_uninstall_autostart {
        eprintln!("[ERROR] --install-autostart and --uninstall-autostart cannot be used together");
        return ExitCode::FAILURE;
    }

    if do_install_autostart || do_uninstall_autostart {
        let launch_dir = default_boot_launch_dir();
        let bin = resolve_daemon_binary();
        let explicit_dir = data_dir.is_some();
        let resolved_dir = data_dir.unwrap_or_else(default_data_dir);
        let enable = do_install_autostart;
        return match set_background_capture_in(
            &launch_dir,
            &bin,
            &resolved_dir,
            explicit_dir,
            enable,
            cfg!(target_os = "haiku"),
        ) {
            Ok(msg) => {
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("[ERROR] {e}");
                ExitCode::FAILURE
            }
        };
    }

    let catalog = Catalog::load_for_locale(locale_override.as_deref());
    let platform = if let Some(frames) = headless_frames {
        RenkuPlatform::new_headless_software(frames)
    } else {
        match RenkuPlatform::new(CLIPBOARD_APP_SIGNATURE) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Failed to initialize RenkuPlatform: {e}");
                return ExitCode::FAILURE;
            }
        }
    };

    let mode = if quick_paste {
        WindowMode::QuickPaste
    } else {
        WindowMode::Main
    };

    let platform_for_window = platform.clone();
    Application::with_platform(platform).run(move |cx| {
        let mut theme = match force_dark {
            Some(true) => HaikuTheme::dark(),
            Some(false) => HaikuTheme::light(),
            None if headless_frames.is_some() => HaikuTheme::light(),
            None => HaikuTheme::from_system(),
        };
        if headless_frames.is_none() && force_dark.is_some() {
            let sys = HaikuTheme::from_system();
            theme.plain_font_size = sys.plain_font_size;
            theme.bold_font_size = sys.bold_font_size;
        }

        let ui_scale = (theme.plain_font_size / 12.0).clamp(1.0, 2.0);
        let (disp_w, disp_h) = cx
            .primary_display()
            .map(|d| {
                let sz = d.bounds().size;
                (f32::from(sz.width), f32::from(sz.height))
            })
            .unwrap_or((1280.0, 800.0));
        let max_w = (disp_w - 160.0).max(640.0);
        let max_h = (disp_h - 96.0).max(420.0);

        let (base_w, base_h) = match mode {
            WindowMode::Main => (900.0, 590.0),
            WindowMode::QuickPaste => (780.0, 500.0),
        };
        let win_w = (base_w * ui_scale).round().min(max_w);
        let win_h = (base_h * ui_scale).round().min(max_h);

        let title = match mode {
            WindowMode::Main => catalog.tr("Clipboard").to_string(),
            WindowMode::QuickPaste => catalog.tr("Quick Paste").to_string(),
        };

        let bounds = match mode {
            WindowMode::QuickPaste => Bounds::new(
                point(
                    px(((disp_w - win_w) * 0.5).max(16.0).round()),
                    px(((disp_h - win_h) * 0.22).max(40.0).round()),
                ),
                size(px(win_w), px(win_h)),
            ),
            WindowMode::Main => Bounds::centered(None, size(px(win_w), px(win_h)), cx),
        };
        let cfg = ClipboardLaunchConfig {
            mode,
            data_dir,
            demo_mode,
            e2e_actions_path,
        };

        let options = match mode {
            WindowMode::QuickPaste => WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: None,
                kind: WindowKind::PopUp,
                focus: true,
                show: true,
                ..Default::default()
            },
            WindowMode::Main => WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                focus: true,
                show: true,
                ..Default::default()
            },
        };

        match mode {
            WindowMode::QuickPaste => {
                platform_for_window
                    .open_window_with_flags(
                        WindowFlags(
                            WindowFlags::BORDERLESS.0
                                | WindowFlags::FLOATING.0
                                | WindowFlags::SHADOW.0,
                        ),
                        options,
                        cx,
                        move |window, cx| {
                            window.set_rem_size(px(16.0 * ui_scale));
                            cx.new(|cx| ClipboardView::new(theme, catalog, cfg, window, cx))
                        },
                    )
                    .detach();
            }
            WindowMode::Main => {
                cx.open_window(options, move |window, cx| {
                    window.set_rem_size(px(16.0 * ui_scale));
                    cx.new(|cx| ClipboardView::new(theme, catalog, cfg, window, cx))
                })
                .detach();
            }
        }
    });

    ExitCode::SUCCESS
}
