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
- **Image Metadata Probing:** `imagesize` (zero-dependency pure Rust) in `diffed-core` for header-only raster dimension probing prior to full pixel decoding; GPUI's built-in raster & `resvg`/`usvg` SVG decoders run off-thread in `diffed`.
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
- **Zero Mutation Enforcement:** `GitProvider` only invokes read-only object database, index-read, tree-diff, rev-parse, and status queries; it never writes lockfiles (`.git/index.lock`), refs, or objects. For `GitPending` snapshots with `include_untracked = true` (and non-`Staged` scope), `gix`'s dirwalk is configured explicitly with `EmissionMode::Matching` so untracked files inside newly created nested subdirectories are emitted individually (even if Git config sets `status.showUntrackedFiles = no`) while enforcing root/nested `.gitignore`, `.git/info/exclude`, and global excludes.
- **Range Commit Enumeration, Ref Discovery & Inclusive Picker Ranges (`FR-2`, `FR-3`):** When a `GitRange` opens, `GitProvider` resolves the boundary commits (computing the merge-base for `A...B` three-dot ranges) and collects the ordered commit sequence once. Interactive multi-commit selection in the target picker produces an **inclusive** range (`older^..newer`, order-independent); `resolve_optional_range_base` maps `<root>^` on a parentless root commit to `None` (empty tree) so inclusive ranges starting at the initial commit work seamlessly. `GitDiffSource::list_refs()` enumerates `HEAD`, lightweight and annotated tags (preserving annotated tag summaries and tagger timestamps while skipping non-commit tags), local branches, and non-symbolic remote branches strictly read-only, sorted with `HEAD` first followed by newest date descending. Toggling between `Combined` and `CommitStep(k)` switches the active tree-pair lookup without re-walking history.

### 2-Way Directory Comparison (`FR-5`)

- Walks both directories concurrently on a background worker, aligning entries by `RelPath`.
- Uses a two-stage equality check: compare file type and byte length first; if lengths match, stream-hash both files with `blake3` (never loading giant identical files fully into memory) to classify entries as `Identical` vs. `Modified`.
- Symlinks are never blindly followed into cycles; symlink targets are compared as explicit `Symlink` entries (`FR-12`).

---

## 4. Diff, Alignment, Intraline & Folding Pipeline

Every selected file pair flows through a deterministic, cancellable pipeline in `diffed-core`:

```mermaid
flowchart LR
    Raw["Raw Left & Right Bytes"] --> Guard["Image, Binary, Size & UTF-8 Guard"]
    Guard -->|"Supported Image"| ImgDecode["Off-Thread Image/SVG Decode<br/>(GPUI RenderImage + Viewport)"]
    Guard -->|"Text"| Split["Line Split & Whitespace Normalization"]
    Split --> LineDiff["Histogram Line Diff<br/>(imara-diff)"]
    LineDiff --> Align["Row-Aligned Padding<br/>(AlignedRow Table)"]
    Align --> Intra["Bounded Intraline Diff<br/>(Tokenized Modified Pairs)"]
    Intra --> Syn["Guarded Syntax Highlight<br/>(syntect off UI thread)"]
    Syn --> Fold["Context Folding Projection<br/>(DisplayRow Map)"]
    Fold --> Render["Virtualized GPUI Viewport<br/>+ Overview Change Bar"]
```

### Stage Contracts & Complexity Bounds

1. **Image, Binary, Size & Encoding Guard (`FR-12`, `FR-21`, `NFR-5`):**
   - `diffed_core::image::classify_image_pair` inspects magic bytes first for raster images (`PNG`, `JPEG`, `WebP`, `GIF`, `BMP`, `TIFF`, `ICO`, plus extension-guarded `PNM`) and leading XML/root structure for `SVG` so extensionless `git difftool` temp paths are recognized without false positives on ordinary text or HTML.
   - Before decoding full pixel buffers, enforce explicit image safety guardrails (opt-in via `force_large`):
     - `max_image_bytes = 25 MiB`
     - `max_image_dimension = 16,384 px` and `max_image_pixels = 64 MP` (probed from headers via `imagesize` / `<svg>` attribute parsing to stop decompression bombs with zero pixel allocations).
   - For `SVG` pairs, `DiffOptions::prefer_image_view` (`true` by default) selects `FileDiffBody::Image`; toggling to `Source` sets `prefer_image_view = false` so the exact same pipeline computes a full text diff with XML syntax highlighting, folding, and in-diff search.
   - For non-image files, inspect the first 8 KiB for NUL bytes to classify binary files; binary pairs short-circuit immediately to a `BinaryDiffSummary` (left/right sizes, digest) without allocating line arrays.
   - Decode UTF-8 directly when valid; otherwise apply `String::from_utf8_lossy` and attach a `NonUtf8Warning` banner flag so the file still renders honestly.
   - Enforce explicit text degradation thresholds (default constants, tunable in code):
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
3. **Lazy On-Demand Intraline Diff with Word-Aligned Trimming (`FR-8`):**
   - No arbitrary hunk-size cutoff: an eager fast-path budget computes the first $M_{\max}$ (default $200$) modified pairs upfront so small files finish immediately, and any remaining modified rows mark `intraline_pending = true` so `WorkspaceView` computes and caches their intraline spans lazily per visible viewport row (`~5–10 µs`/row).
   - Before tokenizing, trim identical leading and trailing bytes in $O(N)$ (snapped to UTF-8 and word boundaries) so localized edits inside very long lines (e.g. a 10 KiB JSON or SVG line) still receive exact intraline highlights; only lines whose *differing middle* itself exceeds $B_{\max} = 4,096$ bytes (minified bundles) fall back to whole-line tinting.
   - Tokenize the differing slice into words, identifiers, whitespace runs, and punctuation, diff tokens with `imara-diff`, bridge trivial unchanged gaps (pure whitespace or $\le 3$-byte non-alphanumeric connectors) into continuous spans, and suppress choppy spans when $\ge 75\%$ of non-whitespace bytes changed on both sides.
4. **Two-Phase Async Syntax Highlighting & Span Merging (`FR-9`):**
   - File loading is split into two non-blocking phases: **Phase 1** loads bytes and computes the row-aligned diff + intraline spans (~1–5 ms) so the diff renders immediately; **Phase 2** runs `syntect` off the UI thread (`highlight_text_diff_cancellable`) with a per-line `AtomicBool` cancel flag and shares the identical leading unchanged prefix's `ParseState`/`HighlightState` across left and right sides.
   - `syntect` syntax/theme definitions are pre-warmed off-thread at startup (`warm_syntax_assets`), and `Cargo.toml` compiles `syntect`, `fancy-regex`, `regex-automata`, `flate2`, `imara-diff`, and `blake3` at `opt-level = 3` in dev builds to keep highlighting responsive even during local development.
   - Lines $> 4,096$ bytes and files $> 2\text{ MiB}$ skip `syntect` deterministically. For any visible line, syntax spans, intraline spans, and active search-match spans are merged in a single sweep into disjoint UTF-8-boundary-safe `StyledRun` slices before shaping in GPUI.
5. **Context Folding Projection (`FR-11`):**
   - Built as a lightweight segment table (`Vec<FoldSegment>`) over the immutable `Vec<AlignedRow>`, recording visible ranges and collapsed unchanged ranges (with configurable surrounding context $C$, default $C = 3$ lines).
   - Expanding a gap (incrementally by $\pm 20$ lines or completely) updates only the segment table in $O(K)$ time (where $K$ is the segment count) without recomputing the diff or syntax highlights.
   - Mapping `DisplayRowIndex` $\leftrightarrow$ `AlignedRowIndex` uses binary search over cumulative visible offsets in $O(\log K)$ time.
   - **Fold Scope Context (`diffed_core::context::fold_context_header`):** Each non-trailing fold strip scans upward (bounded at 2,000 lines, strictly in-memory) with language-aware scope/indentation tracking to surface the innermost enclosing function/method plus its enclosing container (`impl`/`class`/`struct`/parent Markdown heading, e.g. `impl WorkspaceView › pub fn step_file(…)`), omitting trailing end-of-file folds and avoiding leakage from closed sibling scopes.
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

- **Git modes:** Watch `.git/HEAD`, `.git/index`, `.git/refs/`, `.git/info/`, and `.git/packed-refs` (resolving `gitdir:` and `commondir` for linked worktrees) plus non-ignored working-tree directories in `GitPending` mode. `DiffWatcher` explicitly skips `.git/objects/`, `.git/logs/`, `.git/hooks/`, and `.gitignore`-matched directories (e.g., `target/`, `node_modules/`), disables ripgrep `.ignore` / ancestor-directory rules to match Git's ignore semantics strictly, dynamically registers/removes non-recursive watches as subdirectories are created, moved, deleted, or un-ignored via `.gitignore` / `.git/info/exclude`, and surfaces `WatchStatus::Degraded` if the watch cap (`16,384` directories) or OS `MaxFilesWatch` limit is reached.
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

### Implemented View Hierarchy (Raw GPUI)

- **`WorkspaceView` (Root Entity):** Owns active `ComparisonTarget`, `DiffSnapshot`, `ReviewState`, runtime preferences, generation tokens, and global keyboard action bindings (`cmd-*` on macOS, `ctrl-*` on Linux/Windows).
- **Unified Header Bar (`38 px`):** Calm top chrome combining brand icon/wordmark, flexible drag area (active `WindowControlArea::Drag` under Wayland CSD), review progress summary, `Find`, `View ▾` settings popover (Whitespace, Folding, Syntax Colors, Identical files, Theme, Reload, Keyboard Shortcuts), `?` shortcuts help button, and Wayland CSD min/max/close controls.
- **Left Sidebar (`300 px`):**
  - **Target selector section (top-left of window content):** Displays the active target trigger (`Ctrl/Cmd+P`) plus the conditional `GitPending` scope switch (`All | Unstaged | Staged`) directly underneath without consuming vertical diff canvas height. In single-file `FilePair` mode (where the sidebar is hidden), a compact target selector trigger sits on the left of the diff pane header.
  - **`COMMITS` section** (in `GitRange` / `GitCommit` modes): displays `All Changes (Combined)` plus every commit in the range with boundary-aware `‹`/`›` steppers and compact active-commit metadata (with expandable `Notes` body).
  - **`FILES` section:** displays `FILES (N)`, `Tree`/`Flat` toggle, `Hide ✓` toggle, path filter input (`Ctrl/Cmd+L`), and a virtualized `uniform_list` powered by `diffed_core::tree::build_file_tree`:
    - Collapses single-child folder chains (`a/b/c`), expands/collapses directories on click (auto-expanding while filtering or when navigating to a file in a collapsed folder), sorts directories before files, and keeps `Alt+Left`/`Alt+Right` and `Mark Reviewed →` auto-advance aligned with visual tree order.
    - Detects whole-directory renames (`≥ 2` files moved from the same old prefix) to annotate the folder row (`← old_dir`), displays same-dir file renames as `old → new` and single cross-dir moves with `← old/dir`, marks wholly-deleted subtrees with red `D`, and computes per-directory review rollups (`✓` / `!` / `X/Y`).
- **`DiffView`:** Main side-by-side canvas built on GPUI's virtualized `uniform_list` with a single uniform `DIFF_ROW_HEIGHT = 22.0 px` shared by both code rows and custom-painted **torn-paper sawtooth fold separators** (`PathBuilder` zigzag top/bottom edges + distinct slate `fold_bg` contrast + left-aligned enclosing function/scope context header + centered `↑ +20`, `Expand all`, `↓ +20` controls) so hidden-line discontinuities are unmistakable while filler blocks and hunks remain seamless with zero horizontal seams:
  - Toned-down syntax color blending (`SyntaxIntensity::Muted` default blending 36% on unchanged rows / 20% on changed rows toward base text, with `Full` and `Off` toggles in `View ▾`) so diff highlights stay visually dominant.
  - Focused file header (`34 px`) with boundary-aware hunk nav (`↑ Hunk k/N ↓`, auto-focusing Hunk 1 on file open and disabling arrows at ends) and one primary **`Mark Reviewed →`** CTA (auto-advancing to the next unreviewed file, with a **`Next Commit →`** prompt once all files in a stepped commit are reviewed).
  - Active hunk visual framing: 3 px left accent rail, subtle 1 px top/bottom overlay frame, brightened line numbers, accent-tinted center divider, click-to-focus on any hunk row, and a full-width accent marker on the active band in the **`OverviewBar`**.
  - Synchronized left and right panes with trackpad horizontal scroll, `Shift+wheel`, `Shift+Left/Right`, and a synced clickable horizontal scrollbar along the bottom.
  - Floating in-diff search bar (`Ctrl/Cmd+F`) and custom-painted interactive **`OverviewBar`** along the right edge (`FR-10`).
- **Side-by-Side Image Diff View (`crates/diffed/src/image_view.rs`, `FR-21`):**
  - Decodes raster images and SVGs off the UI thread on GPUI's background executor via `gpui::Image::to_image_data` + `SvgRenderer` (applying EXIF orientation on raster formats and 2× smooth rasterization on SVGs), guarded by `file_diff_gen`.
  - Explicitly reclaims GPU sprite-atlas textures via `cx.drop_image` whenever the active file is replaced or cleared.
  - Renders a fixed two-column **Before / After** split with a 32 px metadata & viewport control toolbar (format, dimension delta, byte delta, synced zoom `−`/`+`/`1:1`/`Fit`, and `Check`/`Dark`/`Light` backdrop toggle) plus 26 px colorblind-safe side headers (`- Before` / `+ After`).
  - Uses a clipped GPUI `canvas` backed by `diffed_core::ImageViewportState` so Fit mode computes one shared proportional scale (`min(avail_w / max_w, avail_h / max_h, 1.0)`), zoom/pan stay locked in sync across both panes (drag-to-pan, scroll-to-pan, `Ctrl/Cmd+Scroll` zoom, double-click Fit↔100%), and transparency backdrops paint strictly inside each image's framed bounds.
  - Preserves zoom, pan, and SVG `Image`/`Source` mode across live auto-reloads of the same file while resetting zoom/pan (and SVG view mode) on file switch and preserving the session's backdrop choice.
- **`TargetPickerModal` (`Ctrl/Cmd+P`):** Centered tabbed overlay backed by cached `last_repo_root` (so switching to a 2-way file/directory comparison never hides Git tabs):
  - **Pinned Pending strip** (when in a Git repo) with highlighted `All Pending | Unstaged | Staged` quick-switch pills.
  - **`Commits` tab:** Filterable virtualized `uniform_list` of up to 150 recent commits decorated with inline tag/branch badges, supporting single-commit selection and Shift-click **inclusive** multi-commit ranges (`older^..newer`).
  - **`Tags & Branches` tab:** Base → Target slot builder (`[Base]` `[.. | ...]` `[Target (default HEAD)]` `[⇄]` `[Compare]`) with explicit Two-Dot default, automatic canonical ref disambiguation on name collisions, search filter, and `All | Tags | Local | Remote` scope pills over a virtualized date-sorted ref list.
  - **Shared manual `Rev / Range` bar** on Git tabs for arbitrary Git specs (`HEAD~3..HEAD`, `v1.0..v2.0`, `main...HEAD`, SHAs) plus a dedicated **`Files & Folders`** tab with Left/Right path inputs and side swap (`FR-2`, `FR-6`).
- **Contextual Keyboard Shortcuts Modal (`?`), `Nav` Key-Context Isolation & Smooth Arrow Scroll (`FR-14`):** Navigation uses intuitive arrow/page/modifier keys (`←`/`→`/`↑`/`↓` smooth scroll, `PageUp`/`PageDown` half-page scroll, `Alt+↑`/`Alt+↓` hunks, `Alt+←`/`Alt+→` files, `Ctrl/Cmd+←`/`Ctrl/Cmd+→` or `<`/`>` commits, `Home`/`End` or `g`/`G` first/last hunk) paired with single-letter review & view toggles (`r`, `R`, `x`, `f`, `/`, `o`, `z`, `w`, `s`, `t`, `?`) bound exclusively in the `Nav` key context (and layout-independent `key_char` dispatch for shifted symbols like `?`, `/`, `<`, `>`, `G`, `R`) so they never fire while typing or behind modal overlays. Plain arrow keys (`←`/`↓`/`↑`/`→`) and `PageUp`/`PageDown` run a frame-rate-independent `SmoothScrollState` driven by GPUI's `on_next_frame` + `on_key_up` (bypassing OS key-repeat for steady continuous cruising while held and snapping cleanly onto `DIFF_ROW_HEIGHT` line boundaries vertically and integer columns horizontally on taps and release, cancelling immediately on blur, wheel scroll, hunk jump, or overlay open). Pressing `?` (or clicking `?` in the header) opens a contextual two-column cheat sheet that adapts to active mode (promoting `Image & SVG View` or `Commit Range` sections when active and omitting sidebar shortcuts in single-file mode).

### Window Decorations & Linux/Wayland CSD Chrome (`crates/diffed/src/window_chrome.rs`)

- At window creation, `main_window_options` requests `WindowDecorations::Server` with `is_resizable: true`, `is_minimizable: true`, `is_movable: true`, `app_id: Some("com.soccasys.diffed")`, `icon: window_icon_rgba()`, and `TitlebarOptions { title, appears_transparent: false, .. }`.
- Startup sets the canonical app identity (`cx.set_app_identity("com.soccasys.diffed", "Diffed")`) and applies the embedded macOS Dock icon (`apply_macos_dock_icon`) so bare CLI / `cargo run` launches display the app icon outside a `.app` bundle.
- Cross-platform icon packaging (`crates/diffed/src/icon.rs`, `crates/diffed/build.rs`, `crates/diffed/assets/icons/`, `assets/linux/`, `assets/macos/`):
  - **Linux:** `WindowOptions::icon` sets X11 `_NET_WM_ICON`; Wayland/X11 launchers match `app_id = "com.soccasys.diffed"` against `com.soccasys.diffed.desktop` and hicolor PNGs installed via `assets/linux/install-linux.sh`.
  - **Windows:** `crates/diffed/build.rs` embeds `diffed.ico` (resource ID `1` via `embed-resource`) directly into `diffed.exe`.
  - **macOS:** Release packaging wraps `diffed` inside `Diffed.app` with `diffed.icns` and `Info.plist`, while `apply_macos_dock_icon` covers direct CLI invocations.
  - **In-App:** `titlebar_icon_image()` renders an 18×18 brand badge alongside the `diffed` wordmark in the unified header bar.
- When the OS or Wayland compositor grants server-side decorations (`Decorations::Server`, e.g., X11, KDE Plasma Wayland, Sway, macOS, Windows), native title bar controls are used and kept in sync via `window.set_window_title(...)`.
- When running under a Wayland compositor without `xdg-decoration` support (such as GNOME/Mutter), GPUI reports `Decorations::Client { tiling }`. `window_chrome.rs` integrates directly into the **Unified Header Bar**:
  - `render_header_drag_spacer` turns the flexible header gap into `WindowControlArea::Drag` (left-click `start_window_move`, double-click `zoom_window`, right-click `show_window_menu`).
  - `render_csd_window_controls` appends explicit **Minimize** (`window.minimize_window()`), **Maximize/Restore** (`window.zoom_window()`), and **Close** (`window.remove_window()`) buttons annotated with `WindowControlArea::Min` / `Max` / `Close`.
  - `apply_csd_outer_frame` adds outer border framing and edge resize hit-zones (`window.start_window_resize(ResizeEdge)`) when floating/untiled.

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
| **Binary file detected** | Short-circuit non-image binaries before line splitting and highlighting. | Clear binary-file summary card (left/right sizes, type/mode change). |
| **Oversized image ($> 25\text{ MiB}$, $> 16{,}384\text{ px}$, or $> 64\text{ MP}$)** | Reject before full pixel decode using header-only dimension probing (`imagesize` / `<svg>`). | Deferred-load card explaining the byte or pixel safety limit with explicit `Load Diff Anyway` opt-in. |
| **Corrupted or mismatched image side** | Isolate decode/format errors per side (`DecodedImageSide::Invalid`). | Valid side renders normally while the invalid side displays an explicit decode error card with byte size. |
| **Non-UTF-8 text file** | Decode via lossy UTF-8 (`U+FFFD`) and diff normally. | Non-intrusive banner noting non-UTF-8 encoding was decoded lossily. |
| **Huge file ($> 10\text{ MiB}$) or minified line ($> 4\text{ KiB}$)** | Skip heavy passes automatically (`syntect` / intraline) or require explicit user confirmation before diffing giant blobs. | Explicit banner explaining which pass was disabled to preserve responsiveness, with opt-in action where safe. |
| **File deleted or renamed during live reload** | Snapshot reconciles entries cleanly; if active file disappeared, keep diff pane safe without dangling indices. | Banner indicating the previously viewed file is no longer in the diff; select next valid entry or keep empty state cleanly. |
| **`gix` edge case (unsupported smudge filter, broken submodule, unreadable object)** | Per-entry error isolation inside `DiffSnapshot` so one broken entry never aborts the entire review. | Entry displays an inline warning badge with the underlying read error while all other files remain inspectable. |
| **OS file-watcher limit exceeded (e.g., Linux `inotify` cap)** | Watcher degrades gracefully to disabled state without crashing the app. | Dismissible status indicator noting live reload is paused, with manual reload (`F5` / `Cmd+R`) always available. |
| **`git difftool` ephemeral temp files** | Read both files promptly into memory on startup so even if external temp paths behave oddly, the view stays intact until window close. | Opens directly into single-file side-by-side diff; exits cleanly with status `0`. |
