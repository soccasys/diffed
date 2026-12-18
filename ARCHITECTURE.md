# Architecture (How)

This document describes the module boundaries, canonical data contracts, pipelines, window decoration handling, and resilience mechanisms implemented across the `diffed` Cargo workspace to satisfy [`SPECIFICATION.md`](SPECIFICATION.md).

## Document Overview

- **[1. High-Level Layered Architecture](#1-high-level-layered-architecture):** Workspace separation between the headless Rust core (`diffed-core`) and the raw GPUI desktop shell (`diffed`).
- **[2. Core Standards, Conventions & Canonical Units](#2-core-standards-conventions--canonical-units):** Coordinate frames, UTF-8 byte spans, path/EOL normalization, and single-purpose crate boundaries.
- **[3. Comparison Sources & Target Resolution](#3-comparison-sources--target-resolution):** Unified `DiffSource` abstraction across `gix` Git views, arbitrary files, and arbitrary directories.
- **[4. Diff, Alignment, Intraline & Folding Pipeline](#4-diff-alignment-intraline--folding-pipeline):** End-to-end per-file transformation pipeline, complexity bounds, and `syntect` guardrails.
- **[5. Live Reload, Concurrency & Review State Lifecycle](#5-live-reload-concurrency--review-state-lifecycle):** Async worker coordination, generation tokens, debounced file watching, and stale-review invalidation.
- **[6. GPUI Presentation & Rendering Architecture](#6-gpui-presentation--rendering-architecture):** Virtualized rendering, view hierarchy, bundled monospace font loading, and CLI/runtime option precedence.
- **[7. Failure Modes & Graceful Degradation](#7-failure-modes--graceful-degradation):** Explicit handling of hostile inputs, large files, watcher limits, and Git edge cases.

---

## 1. High-Level Layered Architecture

`diffed` is designed as a **Cargo workspace** with a strict one-way dependency boundary between two crates:

1. **`diffed-core` (Headless Domain Engine — zero GPUI or display dependencies):** Owns all Git access, filesystem scanning, diff computation, row alignment, intraline diffing, syntax tokenization, context folding, in-diff search, file watching, and session review state. Keeping `diffed-core` completely free of UI types guarantees fast headless compilation and deterministic CI testing (`NFR-6`).
2. **`diffed` (GPUI Desktop Application):** Thin presentation and orchestration shell built directly on crates.io `gpui` primitives (with a lean internal widget set and no third-party UI component kit). Owns CLI argument parsing, window lifecycle, keyboard dispatch, theme styling, virtualized row rendering, and bundled font assets.

```mermaid
flowchart TD
    CLI["CLI & App Entrypoint<br/>(diffed)"] --> Shell["GPUI Views & Widgets<br/>(Workspace, FileList, DiffPane, OverviewBar)"]
    Shell --> Coord["Async Coordinator & Generation Guard<br/>(GPUI BackgroundExecutor)"]
    Coord --> Core["diffed-core: Diff, Alignment, Fold & Search"]
    Coord --> Review["diffed-core: Session Review State"]
    Coord --> Highlight["diffed-core: Syntax Highlighting<br/>(syntect + guardrails)"]
    Core --> Source["diffed-core: Read-Only DiffSource Trait"]
    Source --> GitAdapter["GitProvider (gix)"]
    Source --> FsAdapter["FsProvider (2-way File & Dir)"]
    Coord --> Watcher["diffed-core: Debounced Watcher (notify)"]
```

**Dependency Rule:** `diffed` depends on `diffed-core`; `diffed-core` **never** depends on `gpui` or `diffed`. All adapters behind `DiffSource` expose strictly read-only operations (`NFR-4`).

---

## 2. Core Standards, Conventions & Canonical Units

Consistent canonical representations across `diffed-core` prevent off-by-one bugs, Unicode slicing panics, and cross-platform path mismatches:

| Domain | Canonical Representation | Contract / Rationale |
| :--- | :--- | :--- |
| **Line Numbers** | Internal `0`-based `usize`; display `LineNumber(u32)` (`1`-based) | Display conversion happens only at formatting/UI boundaries; never mix 0-based and 1-based integers in diff algorithms. |
| **Aligned Rows** | `AlignedRowIndex(usize)` (`0`-based, monotonic) | Indexes the full unfolded side-by-side row table. Every row has `left: Option<SideLine>` and `right: Option<SideLine>`. |
| **Visible Rows** | `DisplayRowIndex(usize)` (`0`-based) | Indexes rows currently visible after context folding; includes both `AlignedRow` entries and `FoldSeparator` banner rows. |
| **Intraline & Syntax Spans** | `Range<usize>` UTF-8 byte offsets within a single line | Always validated on UTF-8 char boundaries (`line.is_char_boundary(i)`). Never store UTF-16 or char-count offsets in core. |
| **Stable Line Anchor** | `(FileIdentity, Side, LineNumber)` + `AlignedRowIndex` | Comment-ready coordinate contract so post-v1 inline comments can attach to exact file/side/line anchors without redesigning `AlignedRow`. |
| **Paths** | `RelPath` (UTF-8 forward-slash normalized display path) + OS-native `PathBuf` for disk I/O | Consistent sorting, filtering, and cross-platform display on Linux, macOS, and Windows while preserving lossless OS path resolution. |
| **Line Endings** | Strip `\r\n`, `\n`, or `\r` into line text + per-line `EolKind` enum | Prevents spurious `\r` rendering glitches on Windows while allowing exact vs. ignore-EOL whitespace comparisons (`FR-16`). |
| **Content Fingerprint** | `ContentDigest([u8; 32])` (BLAKE3 over normalized diff inputs/options) | Fast, deterministic fingerprint used to invalidate stale reviewed-file marks (`FR-18`) and deduplicate unchanged reloads. |

### Approved Single-Purpose Crate Boundaries

- **GUI Framework:** `gpui` (published crates.io releases) with a minimal internal widget module (no external GPUI component library).
- **Git Engine:** `gix` (gitoxide), pure Rust, strictly read-only access.
- **Line & Intraline Diff:** `imara-diff` (Histogram algorithm for line diffs; bounded token-level diff for modified line pairs).
- **Syntax Highlighting:** `syntect` (TextMate grammars, pure Rust) wrapped behind a `Highlighter` facade with strict size/line-length guards.
- **Filesystem Watching:** `notify` (with debouncing and ignore-aware directory filtering).
- **Content Hashing:** `blake3` for diff content fingerprinting and directory comparison fast paths.

---

## 3. Comparison Sources & Target Resolution

All four v1 comparison modes (`FR-1`–`FR-5`) produce the same canonical `DiffSnapshot` through a unified read-only `DiffSource` trait, keeping the diff engine and UI largely mode-agnostic.

### Canonical Target & Snapshot Model

- **`ComparisonTarget`:**
  - `GitPending { repo_root, scope: Unstaged | Staged | AllPending, include_untracked: bool }`
  - `GitCommit { repo_root, commit_id }`
  - `GitRange { repo_root, base_spec, tip_spec, semantics: TwoDot | ThreeDot, view: Combined | CommitStep(usize) }`
  - `FilePair { left: PathBuf, right: PathBuf }`
  - `DirPair { left: PathBuf, right: PathBuf, show_identical: bool }`
- **`DiffSnapshot`:**
  - `target: ComparisonTarget`
  - `commit_context: Option<CommitContext>` (metadata for active commit or range + ordered commit list for `CommitStep` navigation per `FR-3` and `FR-20`)
  - `entries: Vec<ChangedFileEntry>` (stable `FileIdentity`, display `RelPath`, `ChangeStatus`, optional rename source path & similarity %, cached/lazy `LineStats`, and `ContentDigest`)
- **Lazy Content Loading:** Opening a large repo or directory builds the `entries` manifest first so the file list renders immediately. Full left/right file bytes are loaded on demand when a file is selected (with bounded LRU caching for recently inspected files).

### `gix` Integration & Thread-Safety Contract

- `gix::Repository` is `!Sync`, so the coordinator holds a shared `gix::ThreadSafeRepository` and calls `.to_thread_local()` on background worker threads.
- **Zero Mutation Enforcement:** `GitProvider` only invokes read-only object database, index-read, tree-diff, rev-parse, and status queries; it never writes lockfiles (`.git/index.lock`), refs, or objects.
- **Range Commit Enumeration (`FR-3`):** When a `GitRange` opens, `GitProvider` resolves the boundary commits (computing the merge-base for `A...B` three-dot ranges) and collects the ordered commit sequence once. Toggling between `Combined` and `CommitStep(k)` switches the active tree-pair lookup without re-walking history.

### 2-Way Directory Comparison (`FR-5`)

- Walks both directories concurrently on a background worker, aligning entries by `RelPath`.
- Uses a two-stage equality check: compare file type and byte length first; if lengths match, stream-hash both files with `blake3` (never loading giant identical files fully into memory) to classify entries as `Identical` vs. `Modified`.
- Symlinks are never blindly followed into cycles; symlink targets are compared as explicit `Symlink` entries (`FR-12`).

---

## 4. Diff, Alignment, Intraline & Folding Pipeline

Every selected file pair flows through a deterministic, cancellable pipeline in `diffed-core`:

```mermaid
flowchart LR
    Raw["Raw Left & Right Bytes"] --> Guard["Binary, Size & UTF-8 Guard"]
    Guard --> Split["Line Split & Whitespace Normalization"]
    Split --> LineDiff["Histogram Line Diff<br/>(imara-diff)"]
    LineDiff --> Align["Row-Aligned Padding<br/>(AlignedRow Table)"]
    Align --> Intra["Bounded Intraline Diff<br/>(Tokenized Modified Pairs)"]
    Intra --> Syn["Guarded Syntax Highlight<br/>(syntect off UI thread)"]
    Syn --> Fold["Context Folding Projection<br/>(DisplayRow Map)"]
    Fold --> Render["Virtualized GPUI Viewport<br/>+ Overview Change Bar"]
```

### Stage Contracts & Complexity Bounds

1. **Binary, Size & Encoding Guard (`FR-12`, `NFR-5`):**
   - Inspect the first 8 KiB for NUL bytes to classify binary files; binary pairs short-circuit immediately to a `BinaryDiffSummary` (left/right sizes, digest) without allocating line arrays.
   - Decode UTF-8 directly when valid; otherwise apply `String::from_utf8_lossy` and attach a `NonUtf8Warning` banner flag so the file still renders honestly.
   - Enforce explicit degradation thresholds (default constants, tunable in code):
     - `MAX_FULL_DIFF_BYTES = 10 MiB`: above this threshold, show a large-file warning requiring explicit opt-in to diff.
     - `MAX_SYNTAX_BYTES = 2 MiB` and `MAX_SYNTAX_LINE_BYTES = 4,096`: above these limits, disable `syntect` on the file or oversized line so TextMate regex backtracking can never stall worker threads.
2. **Line Diff & Row-Aligned Padding (`FR-7`, `FR-16`):**
   - Run Histogram diff (`imara-diff`) over lines normalized according to the active `WhitespaceMode` (`Exact`, `IgnoreTrailingEol`, `IgnoreAll`).
   - Emit contiguous `DiffHunk`s and construct the canonical `Vec<AlignedRow>`:
     - Unchanged lines emit 1-to-1 `(Some(l), Some(r))` rows.
     - Modified hunks with $n_L$ left lines and $n_R$ right lines emit $\max(n_L, n_R)$ aligned rows: the first $\min(n_L, n_R)$ rows are paired `(Some(l), Some(r))` modified rows, followed by $|n_L - n_R|$ padded rows with `None` virtual filler on the shorter side.
   - Total aligned rows satisfy:
     $$R \le L_{\text{left}} + L_{\text{right}}$$
     with $O(L_{\text{left}} + L_{\text{right}})$ alignment construction time and memory.
3. **Bounded Intraline Diff (`FR-8`):**
   - Computed only for paired modified rows inside hunks where $\max(n_L, n_R) \le M_{\max}$ (default $M_{\max} = 200$) and both line lengths $\le B_{\max}$ (default $B_{\max} = 4,096$ bytes).
   - Tokenize paired lines into words, identifiers, whitespace runs, and punctuation, then diff tokens with `imara-diff` to produce sorted, non-overlapping UTF-8 byte ranges (`Vec<Range<usize>>`) per side. Hunks exceeding bounds fall back cleanly to whole-line diff tinting.
4. **Syntax Highlighting & Span Merging (`FR-9`):**
   - `syntect` tokenizes left and right files independently on a background thread (skipping lines $> 4,096$ bytes), returning sorted UTF-8 byte ranges tagged with semantic style IDs.
   - For any visible line, syntax spans, intraline spans, and active search-match spans are merged in a single linear sweep of complexity $O(S_{\text{syn}} + S_{\text{intra}} + S_{\text{search}})$ into disjoint `StyledRun` slices before shaping in GPUI.
5. **Context Folding Projection (`FR-11`):**
   - Built as a lightweight segment table (`Vec<FoldSegment>`) over the immutable `Vec<AlignedRow>`, recording visible ranges and collapsed unchanged ranges (with configurable surrounding context $C$, default $C = 3$ lines).
   - Expanding a gap (incrementally by $\pm 20$ lines or completely) updates only the segment table in $O(K)$ time (where $K$ is the segment count) without recomputing the diff or syntax highlights.
   - Mapping `DisplayRowIndex` $\leftrightarrow$ `AlignedRowIndex` uses binary search over cumulative visible offsets in $O(\log K)$ time.
6. **Overview Change Bar & In-Diff Search (`FR-10`, `FR-15`):**
   - The overview bar precomputes normalized vertical intervals `[start_ratio, end_ratio]` per hunk (`Added`, `Deleted`, `Modified`) once per diff so painting the scrollbar strip is $O(H)$ with zero per-row scanning.
   - In-diff search scans the full `AlignedRow` table (including folded rows) to build `Vec<SearchMatch { aligned_row, side, byte_range }>`. Navigating to a match inside a collapsed `FoldSegment` automatically splits/expands that segment before scrolling to the match (`FR-15`).

---

## 5. Live Reload, Concurrency & Review State Lifecycle

All I/O, Git queries, directory walks, diff calculations, and syntax highlighting run off the GPUI main thread via GPUI's background executor. Out-of-order updates are prevented by monotonic **generation tokens**:

- `snapshot_gen: u64`: incremented whenever the comparison target changes or a debounced reload fires.
- `file_diff_gen: u64`: incremented whenever the user selects another file, changes whitespace options, or a new snapshot updates the active file.

A background task checks its captured generation token before committing state to GPUI entities; stale results are silently discarded.

```mermaid
sequenceDiagram
    participant FS as Filesystem / .git
    participant W as Debounced Watcher
    participant UI as GPUI Coordinator
    participant BG as Background Worker
    participant RS as Session Review State

    FS->>W: File or ref change event
    W->>UI: Debounced ReloadSignal (200 ms)
    UI->>UI: Increment snapshot_gen
    UI->>BG: Rebuild DiffSnapshot (read-only)
    BG-->>UI: New DiffSnapshot (with ContentDigests)
    UI->>UI: Verify snapshot_gen is current
    UI->>RS: Reconcile digests for reviewed files
    RS-->>UI: Clear stale marks & flag ChangedSinceReviewed
    UI->>BG: Recompute active file diff (if digest changed)
    BG-->>UI: Updated FileDiff
    UI->>UI: Swap view & preserve active file + scroll anchor
```

### Watcher Strategy & Linux `inotify` Resilience

- **Git modes:** Watch `.git/HEAD`, `.git/index`, `.git/refs/` (and `.git/packed-refs`) plus non-ignored working-tree directories (when in `GitPending` mode), explicitly skipping `.git/objects/` and `.gitignore`-matched directories (e.g., `target/`, `node_modules/`).
- **File/Dir modes:** Watch the two compared files (or parent dirs for atomic rename-saves) or the two compared directory roots.
- **Debouncing:** Coalesce burst writes (such as formatter runs, builds, or AI agent multi-file edits) with a 150–250 ms debounce window.
- **Scroll Preservation:** Capture the top visible `(Side, LineNumber)` (or `AlignedRowIndex`) before applying a live reload and restore the closest matching row after updating the diff.

### Session-Scoped Review State (`FR-17`, `FR-18`)

- Stored strictly in memory for the lifetime of the window (`HashMap<FileIdentity, ReviewRecord>`), creating zero state files on disk.
- Marking a file reviewed records its current `ContentDigest`.
- On any snapshot refresh, `ReviewState::reconcile(&new_snapshot)` compares each reviewed entry's recorded digest against its new digest:
  - Digest unchanged $\rightarrow$ keep `Reviewed`.
  - Digest changed $\rightarrow$ transition to `ChangedSinceReviewed` (clearing the reviewed checkmark and surfacing a visual badge until inspected or re-marked).

---

## 6. GPUI Presentation & Rendering Architecture

### Planned View Hierarchy (Raw GPUI)

- **`WorkspaceView` (Root Entity):** Owns active `ComparisonTarget`, `DiffSnapshot`, `ReviewState`, runtime preferences, and global keyboard action bindings.
- **`TopBarView`:** Target switcher trigger, pending-scope / commit-range controls (including Combined vs. `Commit k of N` stepper), commit metadata summary (`FR-20`), noise filter toggles (`FR-16`), and review progress counter (`X / Y reviewed`).
- **`FileListView`:** Resizable left sidebar with filter input (`FR-13`), hide-reviewed toggle, and virtualized list/tree of `ChangedFileEntry` rows showing status badges, diff stats, and reviewed/stale-review indicators.
- **`DiffView`:** Main side-by-side canvas built on GPUI's virtualized `uniform_list` (fixed line height per row for $O(1)$ scroll math and $\ge 60\text{ fps}$ scrolling on 50,000+ rows per `NFR-3`), rendering:
  - Synchronized left and right panes (line number gutter, `+`/`-`/`~` indicator, syntax + intraline styled text, or hatched virtual filler row).
  - Inline collapsible gap rows (`Expand +20 up`, `Expand all`, `Expand +20 down`).
  - Floating in-diff search bar (`Ctrl+F` / `Cmd+F`) when active.
  - Custom-painted **`OverviewBar`** adjacent to the vertical scrollbar (`FR-10`).
- **`TargetPickerModal`:** Keyboard-navigable overlay to switch Git commits, contiguous commit ranges, pending scopes, or open new repositories/file/directory pairs without leaving the app (`FR-6`).

### Window Decorations & Linux/Wayland CSD Chrome (`crates/diffed/src/window_chrome.rs`)

- At window creation, `main_window_options` requests `WindowDecorations::Server` with `is_resizable: true`, `is_minimizable: true`, `is_movable: true`, `app_id: Some("diffed")`, and `TitlebarOptions { title, appears_transparent: false, .. }`.
- When the OS or Wayland compositor grants server-side decorations (`Decorations::Server`, e.g., X11, KDE Plasma Wayland, Sway, macOS, Windows), native title bar controls are used and kept in sync via `window.set_window_title(...)`.
- When running under a Wayland compositor without `xdg-decoration` support (such as GNOME/Mutter), GPUI reports `Decorations::Client { tiling }`. `window_chrome.rs` detects this dynamically per frame and renders:
  - A full client-side title bar with draggable title region (`WindowControlArea::Drag`, left-click `start_window_move`, double-click `zoom_window`, right-click `show_window_menu`).
  - Explicit **Minimize** (`window.minimize_window()`), **Maximize/Restore** (`window.zoom_window()`), and **Close** (`window.remove_window()`) buttons annotated with `WindowControlArea::Min` / `Max` / `Close`.
  - Outer border framing and edge resize hit-zones (`window.start_window_resize(ResizeEdge)`) when floating/untiled.

### Bundled Monospace Font & Asset Loading (`crates/diffed/src/assets.rs`)

- `diffed` embeds `LiberationMono-Regular.ttf` and `LiberationMono-Bold.ttf` directly inside the binary and registers them through `DiffedAssets` (`gpui::AssetSource`) plus `cx.text_system().add_fonts(...)` at startup, ensuring consistent monospace glyph metrics across Linux, macOS, and Windows.
- Attribution and verbatim SIL OFL 1.1 license notices are tracked in [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) and [`LICENSES/`](LICENSES/).

### Runtime Options & Precedence (No Config Files in v1)

Because v1 deliberately uses no on-disk configuration files, runtime preferences (theme, whitespace mode, context line count, hide-identical, hide-reviewed) follow a simple three-tier precedence:

```text
In-App Runtime Toggle  >  CLI Flag  >  Built-in Default
```

CLI launch supports:
- `diffed` (open current Git repo's pending changes, or target picker if not in a repo)
- `diffed <rev-or-range>` (single commit, `A..B`, or `A...B`)
- `diffed <left-path> <right-path>` (2-way file diff, 2-way directory diff, or drop-in `git difftool` invocation exiting `0` on window close)

---

## 7. Failure Modes & Graceful Degradation

| Failure / Edge Case | Architectural Behavior | User-Visible Feedback |
| :--- | :--- | :--- |
| **Not a Git repo / invalid revision** | Target resolver returns typed `TargetError`; never panics. | Inline error banner + Target Picker stays usable to choose a valid repo, revision, or file/dir pair. |
| **Binary file detected** | Short-circuit before line splitting and highlighting. | Clear binary-file summary card (left/right sizes, type/mode change). |
| **Non-UTF-8 text file** | Decode via lossy UTF-8 (`U+FFFD`) and diff normally. | Non-intrusive banner noting non-UTF-8 encoding was decoded lossily. |
| **Huge file ($> 10\text{ MiB}$) or minified line ($> 4\text{ KiB}$)** | Skip heavy passes automatically (`syntect` / intraline) or require explicit user confirmation before diffing giant blobs. | Explicit banner explaining which pass was disabled to preserve responsiveness, with opt-in action where safe. |
| **File deleted or renamed during live reload** | Snapshot reconciles entries cleanly; if active file disappeared, keep diff pane safe without dangling indices. | Banner indicating the previously viewed file is no longer in the diff; select next valid entry or keep empty state cleanly. |
| **`gix` edge case (unsupported smudge filter, broken submodule, unreadable object)** | Per-entry error isolation inside `DiffSnapshot` so one broken entry never aborts the entire review. | Entry displays an inline warning badge with the underlying read error while all other files remain inspectable. |
| **OS file-watcher limit exceeded (e.g., Linux `inotify` cap)** | Watcher degrades gracefully to disabled state without crashing the app. | Dismissible status indicator noting live reload is paused, with manual reload (`F5` / `Cmd+R`) always available. |
| **`git difftool` ephemeral temp files** | Read both files promptly into memory on startup so even if external temp paths behave oddly, the view stays intact until window close. | Opens directly into single-file side-by-side diff; exits cleanly with status `0`. |
