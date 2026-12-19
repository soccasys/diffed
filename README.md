# diffed

`diffed` is a native, strictly read-only graphical diff and local code review application written in Rust with [GPUI](https://www.gpui.rs/). It bridges classic Meld-style visual comparison of arbitrary files and directories with first-class local Git code review across pending changes, single commits, and contiguous commit ranges—offline, fast, and without mutating your working tree or repository.

## Highlights

- **Unified Local Diffing:** Inspect Git pending changes (`All`, `Unstaged`, `Staged`, plus untracked files), single commits, contiguous commit ranges (`A..B` / `A...B`), Git tags & branches (via the tabbed `Ctrl/Cmd+P` picker with scrollable `Commits`, `Tags & Branches`, and `Files & Folders` tabs), or any two arbitrary files or directories on disk (including drop-in `git difftool` usage).
- **Target Rail, Commits + Directory Tree Sidebar & Guided Review:** Switch comparison targets and pending scopes from the top-left of the sidebar (or diff header in single-file mode), view `All Changes (Combined)` alongside every commit in the range above a collapsible, compacted directory tree (with folder review rollups, deleted-subtree indicators, moved-directory & rename origin hints, and a `Tree`/`Flat` toggle), and click **`Mark Reviewed →`** (`r`) to auto-advance smoothly through unreviewed files.
- **Row-Aligned Side-by-Side Diffs:** Instant non-blocking diff rendering with asynchronous cancellable `syntect` syntax highlighting, word/token intraline highlights, whisper-quiet collapsible context separators showing the enclosing function/class/section header on the left alongside centered expand controls (`↑ +20`, `Expand all`, `↓ +20`), an interactive overview change bar, synced horizontal scrolling (`Shift+Scroll` / trackpad / scrollbar), and in-diff text search (`Ctrl/Cmd+F`).
- **Side-by-Side Image & SVG Diffs:** Compare `PNG`, `JPEG`, `WebP`, `GIF`, `BMP`, `TIFF`, `ICO`, `PNM`, and `SVG` files side by side with shared proportional Fit scaling, synchronized zoom & drag-pan, format/dimension/byte-delta metadata, a `Checkerboard` / `Dark` / `Light` transparency backdrop toggle, and a 1-click **`Image` / `Source`** toggle (`v`) for `.svg` files.
- **Focused Chrome & Cross-Platform Windowing:** Single unified 38 px header bar integrating Wayland client-side drag and min/max/close controls (with native server-side decorations where supported), plus a clean `View ▾` settings popover and bundled `Liberation Mono` across Linux, macOS, and Windows.
- **Strictly Read-Only & Live Reload:** Zero mutations to files or Git state, with debounced background reload and automatic stale-review invalidation if a reviewed file changes underneath you.

## Quick Start

### Prerequisites

- **Rust toolchain:** Rust `1.95+` (`cargo`, `rustc`, edition `2024`) when building from source.
- **Linux (Wayland & X11):**
  - **Runtime packages (Ubuntu / Debian):**
    ```bash
    sudo apt install \
      libxcb1 libxkbcommon0 libxkbcommon-x11-0 libwayland-client0 \
      libfontconfig1 libvulkan1 mesa-vulkan-drivers libegl1
    ```
  - **Build-time packages (Ubuntu / Debian, when compiling from source):**
    ```bash
    sudo apt install pkg-config libfreetype-dev libfontconfig1-dev libwayland-dev \
      libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libvulkan-dev
    ```
- **macOS:** Xcode Command Line Tools (`xcode-select --install`, for Metal).
- **Windows:** Visual Studio C++ Build Tools / Windows 10+ SDK (`x86_64-pc-windows-msvc`, for Direct3D 11).

### Build, Install & Run

Prebuilt binaries for Linux, macOS (`aarch64` & `x86_64`), and Windows are published on [GitHub Releases](https://github.com/soccasys/diffed/releases).

```bash
# Build the workspace (use -j 1 on memory-constrained systems)
cargo build --release -p diffed -j 1

# Or install `diffed` directly onto your PATH (~/.cargo/bin/diffed)
cargo install --path crates/diffed -j 1

# Optional (Linux): install desktop entry & hicolor icons for Wayland/X11 docks and app launchers
./assets/linux/install-linux.sh

# Run on pending changes in the current Git repository
cargo run -p diffed -j 1
```

On macOS release archives, drag `Diffed.app` into `/Applications` (a `diffed` CLI symlink to `Diffed.app/Contents/MacOS/diffed` is also included). On Windows, the Diffed application icon is embedded directly into `diffed.exe`.

### Run Tests & Lint

```bash
cargo test --workspace -j 1
cargo clippy --workspace --all-targets -j 1 -- -D warnings
```

## Usage Reference

### CLI Modes & Flags

```text
diffed [OPTIONS] [TARGET]...
```

- `diffed` — Inspect pending changes in the current Git repository (or open the in-app target picker if not in a repository).
- `diffed <path-to-repo>` — Inspect pending changes in the specified Git repository.
- `diffed <rev>` — Inspect a single Git commit (e.g., `diffed HEAD`, `diffed abc1234`).
- `diffed <base>..<tip>` — Inspect a two-dot contiguous commit range with Combined and Commit-by-Commit step-through.
- `diffed <base>...<tip>` — Inspect a three-dot merge-base commit range (`merge-base(base, tip)..tip`).
- `diffed <left> <right>` — Compare two arbitrary local files or two directories (compatible with `git difftool`).

**Options:**

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--scope <all\|unstaged\|staged>` | `all` | Pending scope when viewing working tree / index changes |
| `--whitespace <exact\|eol\|all>` | `exact` | Line-level whitespace normalization mode |
| `--context <N>` | `3` | Unchanged context lines kept visible around hunks when folded |
| `--no-fold` | `false` | Start with unchanged context fully expanded |
| `--show-identical` | `false` | Include identical files in 2-way directory diff mode |
| `--no-untracked` | `false` | Exclude untracked files in Git pending mode |
| `--theme <dark\|light>` | `dark` | Initial color theme |

**Using as `git difftool`:**

```bash
git difftool --extcmd="diffed"
```

### Keyboard Shortcuts

*(On macOS, `Ctrl` bindings marked `Ctrl/Cmd` use `Cmd`.)*

| Shortcut | Action |
| :--- | :--- |
| `Alt+Down` / `Alt+Up` | Jump to next / previous hunk |
| `Home` / `g` | Jump to first hunk |
| `End` / `G` | Jump to last hunk |
| `↓` / `↑` | Smooth-scroll diff pane down / up (hold to cruise; or pan zoomed image vertically) |
| `←` / `→` | Smooth-scroll diff pane left / right (hold to cruise; or pan zoomed image horizontally) |
| `PageDown` / `PageUp` | Smooth-scroll diff pane half-page down / up |
| `Shift+Scroll` / `Shift+Left` / `Shift+Right` | Pan both text diff panes horizontally |
| `Alt+Right` / `Alt+Left` | Next / previous changed file |
| `>` / `Ctrl/Cmd+Right` | Next commit in range step-through mode |
| `<` / `Ctrl/Cmd+Left` | Previous commit in range step-through mode |
| `r` | Mark active file reviewed & auto-advance to next unreviewed file (or unmark) |
| `R` | Toggle hide already-reviewed files (`Hide ✓`) |
| `x` | Toggle `Tree` / `Flat` file list |
| `f` / `Ctrl/Cmd+L` | Focus file path filter |
| `/` / `Ctrl/Cmd+F` | Open in-diff search (`Enter` / `F3` next, `Shift+Enter` / `Shift+F3` prev) |
| `o` / `Ctrl/Cmd+P` | Open tabbed target picker (`Commits`, `Tags & Branches`, `Files & Folders` + pinned Pending strip) |
| `F5` / `Ctrl/Cmd+R` | Reload active comparison target |
| `z` | Toggle context folding (also in `View ▾`) |
| `w` | Cycle whitespace mode (also in `View ▾`) |
| `s` | Cycle syntax color intensity (`Muted` / `Full` / `Off`, also in `View ▾`) |
| `t` | Toggle Dark / Light theme (also in `View ▾`) |
| `+` / `-` / `Ctrl/Cmd+Scroll` | Zoom both image diff panes in / out |
| `0` / `1` / Double-click | Reset image zoom to proportional `Fit` / `1:1` (100%) / toggle Fit↔100% |
| Drag / Scroll (on zoomed image) | Pan both image diff panes in sync |
| `b` | Cycle image transparency backdrop (`Check` / `Dark` / `Light`) |
| `v` | Toggle `.svg` files between visual `Image` view and XML `Source` diff |
| `?` | Toggle contextual keyboard shortcuts help modal |
| `Esc` | Close active overlay or exit text input |
| `Ctrl/Cmd+Q` | Quit `diffed` |

## Documentation

- [`SPECIFICATION.md`](SPECIFICATION.md) — **What & Why:** Problem statement, core design principles, numbered v1 functional requirements (`FR-1`–`FR-21`), non-functional requirements, deferred future scope (such as inline review comments), and explicit non-goals.
- [`ARCHITECTURE.md`](ARCHITECTURE.md) — **How:** Cargo workspace boundary (`diffed-core` vs. raw GPUI `diffed`), canonical coordinates, `gix`/`imara-diff`/`syntect` pipeline, Wayland/CSD window chrome, live-reload concurrency model, and degradation semantics.
- [`TESTING.md`](TESTING.md) — **Verification:** Headless-first testing strategy, automated test suites, seven non-negotiable Core Invariants, and cross-platform manual QA checklist.
- [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) — Attribution index for bundled fonts (`Liberation Mono`, SIL OFL 1.1) and embedded crate assets.

## Project Layout

```text
diffed/
├── Cargo.toml                     # Workspace manifest (edition 2024)
├── .github/workflows/             # CI (test + clippy) & cross-platform Release workflows
├── assets/
│   ├── linux/                     # Freedesktop com.soccasys.diffed.desktop & install-linux.sh
│   └── macos/                     # Diffed.app Info.plist template
├── crates/
│   ├── diffed-core/               # Headless Rust core (zero GPUI deps)
│   │   └── src/
│   │       ├── types.rs           # Canonical IDs, line numbers, digests, options
│   │       ├── diff.rs            # Histogram diff, row alignment, intraline spans
│   │       ├── image.rs           # Image/SVG sniffing, dimension guardrails & viewport math
│   │       ├── highlight.rs       # Guarded syntect highlighter & UTF-8 span merger
│   │       ├── fold.rs            # O(log K) context folding projection
│   │       ├── context.rs         # Language-aware enclosing scope/function headers for fold strips
│   │       ├── search.rs          # Unicode-safe in-diff search
│   │       ├── review.rs          # Session review state & stale-digest invalidation
│   │       ├── tree.rs            # Compacted directory tree, rename/delete hints & rollups
│   │       ├── watcher.rs         # Debounced notify watcher (.gitignore-aware)
│   │       └── source/            # Unified DiffSource (gix Git + 2-way FS)
│   └── diffed/                    # Raw GPUI desktop application
│       ├── build.rs               # Embeds Windows icon resource (ID 1) on Windows targets
│       ├── assets/
│       │   ├── fonts/             # Bundled Liberation Mono Regular & Bold
│       │   └── icons/             # Cross-platform app icons (PNGs, multi-size .ico + .rc, .icns)
│       └── src/
│           ├── main.rs            # Entrypoint, app identity/icon & GPUI bootstrap
│           ├── cli.rs             # clap CLI & target resolution
│           ├── assets.rs          # Embedded AssetSource & font registration
│           ├── icon.rs            # Embedded app icon loader (X11, macOS Dock, header badge)
│           ├── image_view.rs      # Off-thread GPUI image/SVG decoding & side-by-side canvas
│           ├── theme.rs           # Colorblind-safe Dark & Light themes
│           ├── window_chrome.rs   # Server/Client decorations & Wayland CSD chrome
│           └── workspace.rs       # WorkspaceView, FileList, DiffView, OverviewBar, Picker
└── LICENSES/                      # Verbatim third-party license texts
```

## License

Licensed under the [MIT License](LICENSE). See [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) for bundled font and embedded asset notices.
