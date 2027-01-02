# aw-tauri

[![Build](https://github.com/ActivityWatch/aw-tauri/actions/workflows/build.yml/badge.svg)](https://github.com/ActivityWatch/aw-tauri/actions/workflows/build.yml)

The next-gen module manager and desktop shell for [ActivityWatch](https://activitywatch.net/), built with [Tauri](https://tauri.app/). Replaces the legacy [aw-qt](https://github.com/ActivityWatch/aw-qt) (Python/Qt).

## Why aw-tauri?

- **Simpler builds** — No more PyInstaller. `npx tauri build` produces deb, rpm, AppImage, .app, and MSI from one codebase.
- **Embedded server** — Runs aw-server-rust in-process; no separate server binary needed.
- **Modern stack** — Rust + WebView instead of Python + Qt, with native code-signing and updater support.
- **Cross-platform** — Builds for Linux, macOS, and Windows including ARM64.
- **Mobile future** — Tauri supports iOS and Android, enabling future mobile ActivityWatch builds.

## What it does

aw-tauri bundles everything needed to run ActivityWatch into a single application:

- **Embedded server** — Runs `aw-server-rust` in-process (no separate server binary needed)
- **Module manager** — Discovers, starts, stops, and monitors watcher processes (aw-watcher-afk, aw-watcher-window, etc.)
- **System tray** — Tray icon with menu to open the dashboard, toggle modules, and access config/log folders
- **WebView dashboard** — Opens the aw-webui dashboard in a native window
- **Crash recovery** — Exponential backoff restart for crashed modules (3 retries, then one every 10 minutes)
- **Single instance** — Only one aw-tauri process runs at a time via lockfile detection
- **Autostart** — OS-native autostart registration (macOS AppleScript, Linux XDG, Windows registry), toggleable from the tray menu
- **Cross-platform** — Builds for Linux (deb, rpm, AppImage), macOS (.app), and Windows (MSI) including ARM64

## Prerequisites

- [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/) (system dependencies)
- [Node.js](https://nodejs.org/) (for Tauri CLI and aw-webui build)
- [Rust](https://rustup.rs/) (stable toolchain)

## Quick start

```sh
# Clone with submodules (aw-webui)
git clone --recursive https://github.com/ActivityWatch/aw-tauri.git
cd aw-tauri

# Install Node dependencies
npm install

# Run in development mode
make dev

# Build release binary
make build
```

### Bundle release identity

The enclosing ActivityWatch release build supplies `AW_VERSION` at compile time
(for example, `AW_VERSION=v0.14.2 make build`). The embedded server reports this
exact value from `/api/0/info`, which also drives the dashboard footer, in GUI,
mini and daemon modes. Research tags retain their `-research` suffix. Without
this input, development builds retain the server's own version; aw-tauri's
`0.1.0` package/config version is not an ActivityWatch release version.

Run `python3 tests/test_release_version.py` for the standalone compile-input
regression, including unset/empty input, stable, prerelease and research tags.

## Configuration

aw-tauri reads its config from a TOML file:

| Platform | Path |
|----------|------|
| Linux    | `~/.config/activitywatch/aw-tauri/config.toml` |
| macOS    | `~/Library/Application Support/activitywatch/aw-tauri/config.toml` |
| Windows  | `%APPDATA%\activitywatch\aw-tauri\config.toml` |

Named profiles (`--profile research`) isolate config, data, logs and the
single-instance lock under a sibling appname (`activitywatch-research` instead
of `activitywatch`). `default` and `testing` keep the paths above so existing
installs are not orphaned. `--testing` is an alias for `--profile testing`.
Spawned modules inherit `AW_PROFILE`. Custom profiles take `port` from their
own config (or `--port`); two instances cannot share 5600. Enabling **Start at
login** registers a distinct entry that relaunches the same named profile.

A default config is generated on first run. Example:

```toml
port = 5600
discovery_paths = [
  "/home/user/.local/bin",
  "/home/user/.local/share/activitywatch/aw-tauri/modules",
  "/home/user/aw-modules",
]

[autostart]
enabled = true
minimized = true
modules = [
  "aw-watcher-afk",
  "aw-watcher-window",
]

[module_args]
"aw-watcher-vscode" = "--poll-interval 30"
```

`aw-sync` is not included by default — sync is still in preview, so add it to
`autostart.modules` (e.g. `{ name = "aw-sync", args = "daemon" }`) yourself to
opt in.

**Key settings:**
- `port` — Server port (default: 5600)
- `discovery_paths` — Additional directories to search for `aw-*` module binaries
- `autostart.enabled` — Register for OS autostart on login. Also toggleable at runtime via **Start at login** in the tray menu, which updates the OS registration *and* writes the new value back here. Editing it by hand takes effect on the next launch, in both directions (setting it to `false` removes an already-registered login item)
- `autostart.minimized` — Start minimized to tray. When `autostart.enabled` is `true`, setting this to `false` opens the dashboard on launch. When `autostart.enabled` is `false`, the dashboard stays hidden regardless of this setting; open it from the tray menu.
- `autostart.modules` — Modules to start automatically. Each entry can be a string (`"aw-watcher-afk"`) or an object with args (`{ name = "aw-sync", args = "daemon" }`). `aw-sync` is opt-in, not included by default
- `module_args` — Default args by module name, used when a module is launched from the tray menu or restarted after a crash. Lets you set args for a module *without* adding it to `autostart.modules` (e.g. `aw-watcher-vscode` above is launched manually from the tray, but still gets its args). If a module is listed in both places, the inline args on its `autostart.modules` entry take precedence.
- Args strings are split on whitespace; use single or double quotes around an arg that contains spaces. On Windows, the argument splitter keeps backslashes as-is. TOML escaping still applies: for example, use `aw-sync = '--sync-dir "C:\Program Files\x"'` under `[module_args]` to keep backslashes literally. Double-quoted TOML strings require backslashes to be doubled. On macOS and Linux, shell rules apply after TOML parsing, and a backslash escapes the next character.

**Note:** On Linux, the default watcher is `aw-awatcher` (covers window + AFK on both X11 and Wayland) when it is installed, e.g. bundled in a self-contained deb/rpm/AppImage. If it isn't found on first run, X11 falls back to the Python `aw-watcher-afk` + `aw-watcher-window` pair, and Wayland keeps `aw-awatcher` (the Python window watcher can't see Wayland windows).

### Migrating Windows argument strings

Windows no longer interprets POSIX backslash escapes after TOML decoding. If an
existing argument string uses `a\ b` for a space, change it to `"a b"`. If it
uses `\"` for a literal double quote, put that quote inside single-quoted
argument text instead. For example, this complete TOML setting passes JSON as
one argument with its double quotes intact:

```toml
[module_args]
my-module = '''--format '{"a": 1}' '''
```

Adjacent quoted segments form one argument, so both quote types can be included:
argument text `'it'"'"'s "quoted"'` produces `it's "quoted"`. Backslashes remain
literal even inside quotes. Configs that doubled backslashes to work around the
old splitter should remove the extra backslashes (except those required by TOML
basic-string escaping). macOS and Linux keep their existing POSIX shell rules.

## Logging

Logs are written to:

| Platform | Path |
|----------|------|
| Linux    | `~/.cache/activitywatch/aw-tauri/log/aw-tauri.log` |
| macOS    | `~/Library/Logs/activitywatch/aw-tauri/aw-tauri.log` |
| Windows  | `%LOCALAPPDATA%\activitywatch\Logs\aw-tauri\aw-tauri.log` |

aw-tauri runs aw-server-rust in-process, so the server's log (imports, database
migrations, rejected requests) is `aw-server-rust.log` in the same folder, not a
separate `aw-server-rust` log folder as under aw-qt. **Open log folder** in the
tray shows both files.

Log rotation happens automatically at 32 MB, keeping the 5 most recent rotated logs.

**Environment variables:**
- `AW_DEBUG=1` — Enable debug-level logging
- `AW_TRACE=1` — Enable trace-level logging (very verbose)
- `AW_PROFILE=<name>` — Fallback profile when `--profile` is not passed. The launcher also *exports* this so spawned modules inherit it.

## Architecture

```
┌─────────────────────────────────────────────┐
│                  aw-tauri                    │
│                                             │
│  ┌───────────┐  ┌─────────────────────────┐ │
│  │ Tray Icon │  │   WebView (aw-webui)    │ │
│  │  + Menu   │  │                         │ │
│  └─────┬─────┘  └─────────────────────────┘ │
│        │                                    │
│  ┌─────┴──────────────────────────────────┐ │
│  │          Module Manager                │ │
│  │  (discover, start, stop, restart)      │ │
│  └─────┬──────────────────────────────────┘ │
│        │                                    │
│  ┌─────┴──────────────────────────────────┐ │
│  │       aw-server-rust (embedded)        │ │
│  │         Rocket HTTP on :5600           │ │
│  └────────────────────────────────────────┘ │
└─────────────────────────────────────────────┘
        │
        │ spawns child processes
        ▼
┌──────────────┐  ┌──────────────────┐  ┌─────────────┐
│ aw-watcher-  │  │ aw-watcher-      │  │aw-sync      │
│ afk          │  │ window           │  │ daemon      │
│              │  │                  │  │(opt-in)     │
└──────────────┘  └──────────────────┘  └─────────────┘
```

### Source layout

```
aw-tauri/
├── src-tauri/
│   ├── src/
│   │   ├── main.rs        # Entry point — calls lib::run()
│   │   ├── lib.rs         # Application setup: Tauri builder, server, tray, config
│   │   ├── manager.rs     # Module manager: discovery, lifecycle, crash recovery
│   │   ├── autostart.rs   # Start-at-login: OS registration kept in sync with config
│   │   ├── appimage_copy.rs # Linux: runs the AppImage from a copy on disk, not its mount
│   │   ├── dirs.rs        # Platform-specific directory resolution
│   │   ├── profile.rs     # --profile / AW_PROFILE resolution
│   │   └── logging.rs     # Log setup with fern, rotation at 32 MB
│   ├── build.rs           # Build script — requires AW_WEBUI_DIR env var
│   ├── Cargo.toml         # Rust dependencies
│   ├── capabilities/      # Tauri v2 capability declarations
│   └── .cargo/config.toml # Sets AW_WEBUI_DIR to ../aw-webui/dist
├── aw-webui/              # Git submodule → ActivityWatch/aw-webui
├── Makefile               # Build orchestration
├── package.json           # Node.js config (Tauri CLI)
└── .pre-commit-config.yaml
```

### Key modules

**`lib.rs`** — The core of the application. Sets up:
- Config loading from TOML (with first-run defaults)
- aw-server-rust embedded via `build_rocket()` on an async Tauri runtime
- WebView window navigated to `http://localhost:{port}/`
- System tray with Open Dashboard / Modules submenu / Start at login / Quit
- Single-instance enforcement via lockfile watching

**`autostart.rs`** — Start-at-login control on top of `tauri-plugin-autostart`:
- Reconciles the OS login item with `[autostart] enabled` at startup, in both directions
- Backs the **Start at login** tray item and the `get_autostart_enabled` / `set_autostart_enabled` commands
- Every mutation applies the OS change, reads it back to confirm, then persists it to the config file — rolling the OS change back if the write fails, so the two can't drift apart
- Persists by patching the `enabled` key in place, preserving comments and formatting elsewhere in the file

**`manager.rs`** — Process manager for ActivityWatch modules:
- **Discovery**: Scans `PATH` + configured `discovery_paths` for executables matching `aw-*` prefix. On Unix, checks execute permission; on Windows, looks for `.exe` files. Excludes known non-module binaries (aw-tauri, aw-client, aw-server, etc.)
- **Lifecycle**: Starts modules as child processes, tracks PIDs, handles start/stop from tray menu
- **Crash recovery**: On non-zero exit, restarts with exponential backoff (2s, 4s, 8s). After 3 restarts without a stable minute, notifies the user and tries again every 10 minutes, until the module runs or is switched off
- **Parent monitoring** (Unix): Creates a pipe so child processes are terminated if the parent dies
- **Job objects** (Windows): Assigns children to a job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
- **aw-notify special handling**: Runs with `--output-only` flag, parses JSON notification output, and uses Tauri's notification API to display them natively

**`dirs.rs`** — Platform-aware directory resolution for config, data, logs, and runtime paths. Uses the `dirs` crate for standard locations. Includes Android stubs for future mobile support.

**`logging.rs`** — Logging via `fern` with colored console output. Log rotation at 32 MB with 5 rotated copies kept.

### Module discovery paths

aw-tauri searches for `aw-*` executables in these locations:

| Platform | Paths |
|----------|-------|
| Linux    | `~/bin`, `~/.local/bin`, `$XDG_DATA_HOME/activitywatch/aw-tauri/modules`, `~/aw-modules`, install resources (`../lib/aw-tauri/modules` next to the binary; `$APPDIR/...` for AppImage), `$PATH` |
| macOS    | `~/aw-modules`, app bundle `Contents/Resources[/modules]` (resolved from `current_exe()`), `$PATH` |
| Windows  | install dir of `aw-tauri.exe` (resolved from `current_exe()`, searched with highest priority), `C:\Users\{user}\aw-modules`, `C:\Users\{user}\AppData\Local\Programs\ActivityWatch-Tauri`, `C:\Users\{user}\AppData\Local\Programs\ActivityWatch` (classic aw-qt install), `%PATH%` |

Install-relative paths are always searched at runtime (not only the snapshot written into `config.toml` on first run), so upgrades find modules bundled into the package.

Additional paths can be added via `discovery_paths` in the config.

## Development

### Prerequisites

Install [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/) for your platform, plus Node.js and Rust.

### Commands

```sh
make dev        # Run in development mode (hot-reload for Rust)
make build      # Build release binary
make format     # Format Rust code (cargo fmt)
make check      # Run cargo check + clippy
make precommit  # Run format + check (same as pre-commit hooks)
make package    # Package built binary into dist/
```

### How the build works

1. `npm install` — Installs Tauri CLI
2. `make prebuild` — Initializes aw-webui submodule, builds aw-webui (`cd aw-webui && make build`), generates tray icons
3. `AW_WEBUI_DIR` env var (set in `src-tauri/.cargo/config.toml`) points the build to `aw-webui/dist/`
4. `npm run tauri build` — Compiles Rust code + bundles into platform-specific packages

### Pre-commit hooks

The repo uses [pre-commit](https://pre-commit.com/) with these hooks:
- `cargo fmt` — Rust formatting
- `cargo clippy -- -D warnings` — Lint with warnings as errors
- `cargo check` — Compilation check
- `end-of-file-fixer` — Ensure files end with newline
- `check-added-large-files` — Block files > 500 KB

### Running tests

```sh
cd src-tauri && cargo test
```

The Linux port-conflict smoke test runs a built binary against a local test server, and checks that a dialog stays open until dismissed and that aw-tauri then exits with code 1. It requires `python3-dbus`, `python3-gi`, `dbus-run-session`, Xvfb and `xdotool`; the script starts an isolated bus and home directory:

```sh
/usr/bin/python3 tests/port-conflict-linux.py /absolute/path/to/aw-tauri
```

## Troubleshooting

### Port already in use

If another application owns the server port, aw-tauri shows a dialog that says so, and exits when you close it. When the local `/api/0/info` endpoint identifies an ActivityWatch server, the dialog suggests quitting the other instance (such as aw-qt). Otherwise, it suggests stopping the application or choosing a different `--port`. The same dialog appears if a server takes the port while aw-tauri is starting. Mini mode has no window, so it sends the same text as a notification.

If this happens at login, both apps are set to start. On Linux and Windows, turn on "Start at login" in the app you want to keep: aw-tauri then removes aw-qt's startup entry of the same profile and shows a notification. An entry you have switched off yourself is left alone. On first start, if aw-tauri cannot confirm its own login entry, it also leaves aw-qt's entry alone rather than risk disabling the only working entry. An aw-qt release that does not do the same for aw-tauri leaves both entries on, so to go back to it, also turn off "Start at login" in aw-tauri.

On macOS, aw-tauri leaves the classic app's login entries untouched. Turn off
"Start at login" in the app you do not want before enabling it in the other
app. Automatic takeover on macOS is deferred until approval state, launchd
overrides and actual login behavior have been validated natively.

### Modules not discovered

Check that your watcher binaries are in one of the [discovery paths](#module-discovery-paths) or add a custom path to `discovery_paths` in your config. On Unix, ensure the binaries have execute permission.

### AppImage: a copy in the data directory

The AppImage unpacks itself once per version into `~/.local/share/activitywatch/aw-tauri/appimage` (about 320 MB) and runs from there. Programs that run from an AppImage's mount can prevent the computer from suspending. The copy of a previous version is removed at the next start after nothing runs from it any more. You can delete the directory while ActivityWatch is not running.

### Blank webview

If the dashboard shows a blank page, the aw-webui assets may not have been built. Run `cd aw-webui && make build` and restart.

## License

[MPL-2.0](LICENSE.txt)
