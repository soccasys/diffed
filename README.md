# diffed

`diffed` is a native, strictly read-only graphical diff and local code review application written in Rust with [GPUI](https://www.gpui.rs/). It bridges classic Meld-style visual comparison of arbitrary files and directories with first-class local Git code review across pending changes, single commits, and contiguous commit ranges—offline, fast, and without mutating your working tree or repository.

## Highlights

- **Unified Local Diffing:** Inspect Git pending changes (`All`, `Unstaged`, `Staged`, plus untracked files), single commits, contiguous commit ranges (`A..B` / `A...B`), or any two arbitrary files or directories on disk (including drop-in `git difftool` usage).
- **Combined & Commit-by-Commit Review:** Toggle smoothly between the cumulative diff of a commit range and stepping through each commit individually (`Commit k/N`).
- **Row-Aligned Side-by-Side Diffs:** Synchronized virtualized side-by-side panes with `syntect` syntax highlighting, word/token intraline highlights, collapsible unchanged context (`↑ +20`, `Expand all`, `↓ +20`), an interactive overview change bar, and in-diff text search (`Ctrl+F` / `Cmd+F`).
- **Live Local Review Ergonomics:** Debounced background reload when files or Git refs change on disk, plus session-scoped reviewed-file checkmarks that automatically invalidate if a file's diff changes underneath you.
- **Strictly Read-Only & Cross-Platform:** Zero mutations to files or Git state, bundling `Liberation Mono` for consistent metrics across Linux (Wayland & X11 with automatic server/client-side window decorations), macOS, and Windows.

## Quick Start

### Prerequisites

- **Rust toolchain:** Rust `1.95+` (`cargo`, `rustc`, edition `2024`).
- **Linux:** Wayland and/or X11 libraries plus Vulkan/GPU drivers required by GPUI (`wgpu`).
- **macOS / Windows:** Standard native platform SDKs required by GPUI.

### Build & Run

```bash
# Build the workspace (use -j 1 on memory-constrained systems)
cargo build -p diffed -j 1

# Run on pending changes in the current Git repository
cargo run -p diffed -j 1
```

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
| `Alt+Down` / `n` | Jump to next hunk |
| `Alt+Up` / `p` | Jump to previous hunk |
| `Home` / `End` | Jump to first / last hunk |
| `]` / `Alt+Right` | Next changed file |
| `[` / `Alt+Left` | Previous changed file |
| `Ctrl/Cmd+Right` / `Ctrl/Cmd+Left` | Next / previous commit in range step-through mode |
| `r` | Toggle reviewed status on the active file |
| `Ctrl/Cmd+F` | Open in-diff search (`Enter` / `F3` next, `Shift+Enter` / `Shift+F3` prev) |
| `Ctrl/Cmd+P` | Open in-app target & commit picker |
| `Ctrl/Cmd+L` | Focus file path filter |
| `F5` / `Ctrl/Cmd+R` | Reload active comparison target |
| `z` | Toggle context folding |
| `w` | Cycle whitespace mode (`Exact` → `Ignore EOL/WS` → `Ignore All WS`) |
| `t` | Toggle Dark / Light theme |
| `Shift+Left` / `Shift+Right` | Pan diff horizontally |
| `Esc` | Close active overlay or exit text input |
| `Ctrl/Cmd+Q` | Quit `diffed` |

## Documentation

- [`SPECIFICATION.md`](SPECIFICATION.md) — **What & Why:** Problem statement, core design principles, numbered v1 functional requirements (`FR-1`–`FR-20`), non-functional requirements, deferred future scope (such as inline review comments), and explicit non-goals.
- [`ARCHITECTURE.md`](ARCHITECTURE.md) — **How:** Cargo workspace boundary (`diffed-core` vs. raw GPUI `diffed`), canonical coordinates, `gix`/`imara-diff`/`syntect` pipeline, Wayland/CSD window chrome, live-reload concurrency model, and degradation semantics.
- [`TESTING.md`](TESTING.md) — **Verification:** Headless-first testing strategy, automated test suites, seven non-negotiable Core Invariants, and cross-platform manual QA checklist.
- [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) — Attribution index for bundled fonts (`Liberation Mono`, SIL OFL 1.1) and embedded crate assets.

## Project Layout

```text
diffed/
├── Cargo.toml                     # Workspace manifest (edition 2024)
├── crates/
│   ├── diffed-core/               # Headless Rust core (zero GPUI deps)
│   │   └── src/
│   │       ├── types.rs           # Canonical IDs, line numbers, digests, options
│   │       ├── diff.rs            # Histogram diff, row alignment, intraline spans
│   │       ├── highlight.rs       # Guarded syntect highlighter & UTF-8 span merger
│   │       ├── fold.rs            # O(log K) context folding projection
│   │       ├── search.rs          # Unicode-safe in-diff search
│   │       ├── review.rs          # Session review state & stale-digest invalidation
│   │       ├── watcher.rs         # Debounced notify watcher (.gitignore-aware)
│   │       └── source/            # Unified DiffSource (gix Git + 2-way FS)
│   └── diffed/                    # Raw GPUI desktop application
│       ├── assets/fonts/          # Bundled Liberation Mono Regular & Bold
│       └── src/
│           ├── main.rs            # Entrypoint & GPUI application bootstrap
│           ├── cli.rs             # clap CLI & target resolution
│           ├── assets.rs          # Embedded AssetSource & font registration
│           ├── theme.rs           # Colorblind-safe Dark & Light themes
│           ├── window_chrome.rs   # Server/Client decorations & Wayland CSD chrome
│           └── workspace.rs       # WorkspaceView, FileList, DiffView, OverviewBar, Picker
└── LICENSES/                      # Verbatim third-party license texts
```

## License

Licensed under the [MIT License](LICENSE). See [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) for bundled font and embedded asset notices.
