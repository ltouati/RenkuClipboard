# RenkuClipboard (`Clipboard`)

[![CI](https://github.com/ltouati/RenkuClipboard/actions/workflows/ci.yml/badge.svg)](https://github.com/ltouati/RenkuClipboard/actions/workflows/ci.yml)

Search your clipboard history, transform text in one click, and paste reusable snippets from anywhere on RenkuOS.

![Clipboard Manager — Light mode](docs/screenshots/clipboard-main-light.png)

| Clipboard Manager — Dark mode (French) | Quick Paste (`Alt+Shift+V`) — Light mode |
| :---: | :---: |
| ![Clipboard Manager Dark French](docs/screenshots/clipboard-main-dark-fr.png) | ![Quick Paste Light](docs/screenshots/clipboard-quick-paste-light.png) |
| **Quick Paste — Dark mode (French)** | |
| ![Quick Paste Dark French](docs/screenshots/clipboard-quick-paste-dark-fr.png) | |

## What it does

- **Quick Paste from anywhere (`Alt+Shift+V`):** Opens a compact floating picker registered in Haiku's global shortcuts. Type to filter, pick with `1`–`9` or arrow keys, and press `Enter` to copy (or `Shift+Enter` for plain text).
- **Automatic clip sorting & native scrolling:** Groups copied text, PNG images (with thumbnails), links, line-numbered code, and color swatches (`HEX` / `RGB` / `HSL`), with a native draggable vertical scrollbar and blinking carets that disarm to 0 Hz when unfocused.
- **One-click transforms & snippet collections:** Clean up text immediately (`Trim Whitespace`, `UPPERCASE`, `lowercase`, `Format JSON`, `URL Decode`, `One Line`) and organize recurring commands, replies, or signatures in color-coded snippet collections.
- **Truthful password exclusion & local privacy:** Ignores concealed clipboard items, detected secrets/API keys, and excluded password managers. The footer status indicator honestly reports whether password exclusion is active or disabled, alongside one-click **Pause** and `7` / `30` / `90`-day retention.
- **Desktop integration & event-driven capture:** Includes a RenkuShell Control Center toggle widget, a RenkuSpotLight search plugin (`clip <query>`), and an event-driven clipboard watcher that wakes on changes without polling.
- **5 languages out of the box:** English, French, German, Spanish, and Japanese, automatically matching your Haiku Locale settings in Light or Dark mode.

## Quick Start

Install the package on RenkuOS (`x86_64`):

```sh
pkgman install renku_clipboard
```

Open **Applications → Clipboard** (or press `Alt+Shift+V` anywhere for Quick Paste). To run from Terminal:

```sh
renku-clipboard                # Open Clipboard Manager
renku-clipboard --quick-paste  # Open the Quick-Paste overlay
```

## Keyboard Shortcuts

All `Alt+` shortcuts also accept `Ctrl` / `Cmd`.

| Action | Shortcut |
| :--- | :--- |
| Open Quick Paste (global) | `Alt+Shift+V` |
| Copy selected / Copy as plain text | `Enter` / `Shift+Enter` |
| Quick-copy visible row (empty search) | `1`–`9` |
| Navigate clips | `Up` / `Down` |
| Focus search | `Alt+F` |
| Copy selected / Edit clip text | `Alt+C` / `Alt+E` |
| Pin or unpin clip | `Alt+P` |
| New snippet / New collection | `Alt+N` / `Alt+L` |
| Filter All / Pinned / Images / Links / Code / Colors | `Alt+1`–`Alt+6` |
| Delete clip / Close overlay or modal | `Delete` / `Esc` |
| Quit | `Alt+Q` |

<details>
<summary><strong>Command-Line Options</strong></summary>

```sh
# GUI options
renku-clipboard --quick-paste             # Compact floating Quick-Paste picker
renku-clipboard --demo                    # Launch with sample clips (read-only)
renku-clipboard --dark | --light          # Override Dark or Light appearance
renku-clipboard --locale <en|fr|de|es|ja> # Override UI language
renku-clipboard --data-dir <DIR>          # Use an isolated clipboard data directory
renku-clipboard --install-shortcuts       # Register global Alt+Shift+V shortcut
renku-clipboard --install-autostart       # Start background capture at boot
renku-clipboard --uninstall-autostart     # Disable background capture at boot

# Headless CLI subcommands
renku-clipboard list [--kind text|image|link|code|color] [--pinned] [--snippets] [--query <Q>] [--json]
renku-clipboard record (--text <T> | --stdin | --image <PNG_PATH>) [--label <L>] [--source <APP>] [--pin] [--force]
renku-clipboard copy --id <ID> [--plain]
renku-clipboard transform --id <ID> --op <trim|upper|lower|json|urldecode|oneline|plain> [--apply]
renku-clipboard pin --id <ID> [--unpin]
renku-clipboard delete --id <ID>
renku-clipboard clear [--all]
renku-clipboard snippet-add --title <T> (--text <BODY> | --stdin) [--collection <ID>]
renku-clipboard collection-add --name <N>
renku-clipboard pause | resume | status [--json]
renku-clipboard watch-daemon [--max-secs <N>]
renku-clipboard autostart-status [--json]
```

</details>

<details>
<summary><strong>Building from Source</strong></summary>

Run host unit tests and lints on Linux:

```sh
cargo test --locked --workspace --target x86_64-unknown-linux-gnu
cargo clippy --locked --workspace --target x86_64-unknown-linux-gnu --all-targets -- -D warnings
```

Cross-compile and build the `.hpkg` archive for RenkuOS (`x86_64`):

```sh
HAIKU_SYSROOT=/path/to/cross-tools-x86_64/sysroot \
  cargo build --locked --workspace -Z build-std=std,panic_unwind --release --target x86_64-unknown-haiku

./scripts/build-hpkg.sh
```

</details>

<details>
<summary><strong>Architecture &amp; Privacy/Security</strong></summary>

- **`crates/renku-clipboard-core`** (`#![forbid(unsafe_code)]`): History store, content classifier, secret shield, Quick Transforms, hardened `O_NOFOLLOW` + `0600` atomic local storage, and embedded + disk-overlay `.catkeys` localization.
- **`crates/renku-clipboard-sys`**: Isolated Haiku `libbe` C++ FFI bridge for `be_clipboard` text/PNG/concealed markers (`application/x-vnd.RenkuOS-Concealed`, `org.nspasteboard.ConcealedType`, `x-kde-passwordManagerHint`) and atomic `shortcuts_settings` updates.
- **`crates/renku-clipboard-app`**: GPUI Clipboard Manager, Quick-Paste overlay, event-driven watcher thread with immediate drop wakeup, and CLI.
- **`crates/renku-clipboard-cc-widget`** & **`crates/renku-clipboard-spotlight`**: Native RenkuShell Control Center widget and RenkuSpotLight plugin.

</details>

## License

MIT — see [LICENSE](LICENSE).
