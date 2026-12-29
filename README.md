# RenkuClipboard (`Clipboard`)

[![CI](https://github.com/ltouati/RenkuClipboard/actions/workflows/ci.yml/badge.svg)](https://github.com/ltouati/RenkuClipboard/actions/workflows/ci.yml)

Native BeOS-style **Clipboard History & Snippets Manager** (`apps/Clipboard`) and **`Alt+Shift+V` Quick-Paste Overlay** for **RenkuOS / Haiku**, built on **GPUI** (`renku-gpui`).

Designed for instant keyboard-first recall across text, PNG images, links, code snippets, and color swatches — with automatic password exclusion, 1-click Quick Transforms, reusable Snippet collections, **RenkuShell Control Center** integration, **RenkuSpotLight** search, and 5-locale `.catkeys` localization.

## Screenshots

| Clipboard Manager (Light, EN) | Clipboard Manager (Dark, FR) |
| :---: | :---: |
| [![Clipboard Main Light EN](https://raw.githubusercontent.com/ltouati/RenkuClipboard/e2e-screenshots/screenshots/clipboard_main_light_en.png)](https://github.com/ltouati/RenkuClipboard/blob/e2e-screenshots/screenshots/clipboard_main_light_en.png) | [![Clipboard Main Dark FR](https://raw.githubusercontent.com/ltouati/RenkuClipboard/e2e-screenshots/screenshots/clipboard_main_dark_fr.png)](https://github.com/ltouati/RenkuClipboard/blob/e2e-screenshots/screenshots/clipboard_main_dark_fr.png) |

| Quick-Paste Overlay (`Alt+Shift+V`, Light, EN) | Quick-Paste Overlay (Dark, FR) |
| :---: | :---: |
| [![Quick Paste Light EN](https://raw.githubusercontent.com/ltouati/RenkuClipboard/e2e-screenshots/screenshots/clipboard_quick_paste_light_en.png)](https://github.com/ltouati/RenkuClipboard/blob/e2e-screenshots/screenshots/clipboard_quick_paste_light_en.png) | [![Quick Paste Dark FR](https://raw.githubusercontent.com/ltouati/RenkuClipboard/e2e-screenshots/screenshots/clipboard_quick_paste_dark_fr.png)](https://github.com/ltouati/RenkuClipboard/blob/e2e-screenshots/screenshots/clipboard_quick_paste_dark_fr.png) |

## Features

- **Smart Content Classification:** Automatically categorizes captured clips into **Plain Text**, **Images** (`image/png` with inline thumbnails & full previews), **Links**, **Code** (syntax line-numbered preview), and **Colors** (live swatch with 1-click **Copy HEX / RGB / HSL**).
- **Compact `Alt+Shift+V` Quick-Paste Overlay:** Globally registered via Haiku's `shortcuts_settings` on install; search instantly, pick with `1`–`9` or arrows, press `Enter` to copy or `Shift+Enter` for plain text.
- **Quick Transforms:** One-click `Trim Whitespace`, `UPPERCASE`, `lowercase`, `Format JSON`, `URL Decode`, and `One Line` transforms that update and copy immediately.
- **Reusable Snippet Collections:** Pin frequently used commands, replies, and signatures in color-coded collections (`Git & Shell`, `Work Replies`, `Signatures`, plus custom collections).
- **Privacy First:** Respects concealed/transient `be_clipboard` markers (`application/x-vnd.RenkuOS-Concealed`, `org.nspasteboard.ConcealedType`, `x-kde-passwordManagerHint`), automatically excludes passwords/API keys/private keys and excluded apps (`Passwords`, `KeePassXC`), supports one-click **Pause Capture**, and configurable `7 / 30 / 90` day retention with `0600` atomic local storage.
- **Desktop Integration:** **RenkuShell Control Center** toggle widget (`Capturing` / `Paused`), **RenkuSpotLight** search & copy plugin (`clip <query>`), 5-locale `.catkeys` (`en`, `fr`, `de`, `es`, `ja`), Light/Dark Haiku theme support, custom HVIF Deskbar icon, and full CLI (`renku-clipboard`).

## Keyboard Shortcuts

All `Alt+` shortcuts also accept `Ctrl` / `Cmd`.

| Action | Shortcut |
| :--- | :--- |
| Global Quick-Paste Overlay | `Alt+Shift+V` |
| Copy Selected / Copy Plain Text | `Enter` / `Shift+Enter` |
| Copy Selected (Menu) / Edit Text | `Alt+C` / `Alt+E` |
| Pin / Unpin | `Alt+P` |
| New Snippet / Add Collection | `Alt+N` / `Alt+L` |
| Focus Search | `Alt+F` |
| Filter All / Pinned / Images / Links / Code / Colors | `Alt+1` – `Alt+6` |
| Quick Pick Row (Quick-Paste mode) | `1` – `9` |
| Navigate / Delete / Close | `Up` / `Down` / `Del` / `Esc` |
| Quit | `Alt+Q` |

## CLI Usage

```bash
renku-clipboard list --kind code --json
renku-clipboard record --text "cargo test --locked --workspace" --source Terminal
renku-clipboard record --image /tmp/screenshot.png --label "Build Preview.png"
renku-clipboard transform --id <CLIP_ID> --op json --apply
renku-clipboard snippet-add --title "SSH Deploy" --text "ssh user@renku.local 'renku-auto-update'"
renku-clipboard pause
renku-clipboard resume
renku-clipboard status --json
renku-clipboard --install-shortcuts
```

## Installation (RenkuOS `x86_64`)

Prebuilt `.hpkg` archives and SHA-256 checksums are published on the [GitHub Releases](https://github.com/ltouati/RenkuClipboard/releases) page, or install via `renku-auto-update`:

```bash
renku-auto-update --only clipboard
```

Or install manually:

```bash
pkgman install -y renku_clipboard-<version>-1-x86_64.hpkg
```

## Building, Testing & Packaging

### Host Unit Tests & Clippy
```bash
cargo test --locked --workspace --target x86_64-unknown-linux-gnu
cargo clippy --locked --workspace --target x86_64-unknown-linux-gnu --all-targets -- -D warnings
```

### Cross-Compile & Package `.hpkg` for RenkuOS `x86_64`
```bash
HAIKU_SYSROOT=/path/to/cross-tools-x86_64/sysroot \
  cargo build --locked --workspace -Z build-std=std,panic_unwind --release --target x86_64-unknown-haiku

VERSION=0.1.0~dev1 bash scripts/build-hpkg.sh
```

### Automated QEMU E2E Testing
GitHub Actions runs [tests/e2e/run-e2e.sh](tests/e2e/run-e2e.sh) inside a live RenkuOS `x86_64` QEMU image built from `renku-reverse-venus`, verifying smart classification, secret/password rejection, Quick Transforms, PNG clip storage & GC, Control Center toggle widget, SpotLight search, `Alt+Shift+V` shortcut registration, and Light/Dark + EN/FR visual rendering before publishing each `.hpkg` release.

## Project Layout

- `crates/renku-clipboard-sys/` — Isolated Haiku `libbe` C++ FFI bridge (`be_clipboard` text/PNG/concealed read-write & `shortcuts_settings` atomic writer)
- `crates/renku-clipboard-core/` — Pure-Rust `#![forbid(unsafe_code)]` history store, smart classifier, secret shield, Quick Transforms, hardened `O_NOFOLLOW` I/O, and `.catkeys` i18n
- `crates/renku-clipboard-app/` — GPUI **Clipboard** 3-pane manager + **Quick-Paste** floating overlay and `renku-clipboard` CLI
- `crates/renku-clipboard-cc-widget/` — **RenkuShell Control Center** capture toggle widget
- `crates/renku-clipboard-spotlight/` — **RenkuSpotLight** clipboard search & copy plugin
- `data/catalogs/` — Synchronized 5-locale `.catkeys` translation catalogs (`en`, `fr`, `de`, `es`, `ja`)
- `packaging/`, `scripts/` & `tests/e2e/` — Validated HVIF `.rdef`, post-install shortcut hook, `.hpkg` builder, and QEMU E2E harness

## License

MIT — see [LICENSE](LICENSE).
