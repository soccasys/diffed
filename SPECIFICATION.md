# Specification (What & Why)

## Document Overview

- **[1. Problem Statement & Motivation](#1-problem-statement--motivation):** Why existing local diff tools and web code-review UIs leave a gap for local human code review.
- **[2. Core Design Principles](#2-core-design-principles):** Five non-negotiable principles governing product and UX trade-offs.
- **[3. Functional Requirements](#3-functional-requirements):** Numbered behavioral contract (`FR-1`–`FR-21`) covering comparison sources, visual text & image diff presentation, navigation/filtering, live review workflow, UI/UX standards, and deferred scope.
- **[4. Non-Functional Requirements](#4-non-functional-requirements):** Concrete latency, platform, safety, resource, and testability constraints.
- **[5. Explicit Non-Goals](#5-explicit-non-goals):** Capabilities deliberately excluded to keep `diffed` sharp and maintainable.

---

## 1. Problem Statement & Motivation

Engineers conducting code reviews locally face an awkward split between two categories of tools:

- **Traditional desktop diff tools (such as Meld)** excel at inspecting two files or directory trees side by side, but they treat version control as an afterthought. Reviewing a multi-commit feature branch, stepping commit-by-commit through a contiguous range, tracking which files have already been reviewed, or watching live working-tree updates requires manual workarounds or fragile external scripts.
- **Web-based code-review interfaces (such as GitHub or GitLab)** provide structured multi-file review flows, but require pushing branches to a remote, depend on browser performance, cannot inspect uncommitted working-tree or staged changes, and cannot compare arbitrary local files or directories. With the rise of local AI-assisted coding and offline branch review, humans increasingly need a fast, dedicated local review environment *before* code ever reaches a remote forge.

**Thesis:** `diffed` is a native, strictly read-only graphical diff and local code review application—implemented in Rust with GPUI—that combines Meld-grade visual comparison of arbitrary files and directories with first-class inspection of Git pending changes, single commits, and contiguous commit ranges.

---

## 2. Core Design Principles

1. **Read-Only Safety:** `diffed` never modifies compared files, working trees, the Git index, or repository history. Opening any directory or repository in `diffed` is guaranteed to be side-effect-free.
2. **Human Review Clarity First:** Visual layout prioritizes rapid comprehension over raw patch fidelity—row-aligned side-by-side panes, intraline highlights, syntax coloring, collapsible context, and an overview change bar work together to minimize cognitive load.
3. **Keyboard-First, Instantaneous Ergonomics:** Jumping between hunks, files, and commits, searching within diffs, filtering noise, and marking files reviewed must feel immediate and require minimal pointer travel.
4. **Honest Handling of Imperfect Inputs:** Large files, binary blobs, non-UTF-8 encodings, renames, symlinks, deleted files, and rapidly changing working trees degrade gracefully with explicit indicators rather than crashing, freezing, or silently truncating.
5. **Local-First & Comment-Ready:** Everything runs locally and offline with zero network calls or telemetry. Even though inline review comments are deferred past v1, v1 deliberately adopts row-aligned side-by-side coordinates and clean file/revision identity so comments can be layered on later without re-architecting the review UX.

---

## 3. Functional Requirements

### 3.1 Comparison Sources & Target Selection

- **FR-1 (Git Pending Changes):** When opened on a Git repository, `diffed` must allow inspecting pending local changes across distinct scopes:
  - **Working Tree (Unstaged):** Index vs. working tree (optionally including untracked non-ignored files as newly added files).
  - **Staged (Index):** `HEAD` vs. Git index.
  - **All Pending Changes:** `HEAD` vs. working tree (including untracked non-ignored files).
- **FR-2 (Git Single Commits, Tags/Branches & Contiguous Ranges):** In a Git repository, `diffed` must allow inspecting:
  - Any single commit against its first parent (or empty tree for root commits).
  - Any contiguous commit range using standard Git revision semantics (`A..B` two-dot range diff and `A...B` three-dot merge-base diff).
  - Interactive selection of a single commit or a contiguous span of commits from a scrollable, filterable repository commit list inside the UI (annotated with tag/branch pills). When selecting two endpoints interactively in the commit picker, the selected range must be **inclusive** of both endpoints (regardless of click order, and including root commits).
  - Interactive comparison of Git tags and branches (lightweight and annotated tags, local and remote branches, plus `HEAD`) via a Base → Target picker supporting explicit Two-Dot (`..`) and Three-Dot (`...`) range semantics.
- **FR-3 (Combined Range vs. Commit-by-Commit Step-Through):**
  - *The "Why":* Reviewers inspecting a multi-commit branch often want the big picture first (net changes across the branch) and then need to walk individual commits to understand author intent or verify commit hygiene without stepping blindly.
  - *The "What":* When a contiguous multi-commit range is active, `diffed` must display the full commit list alongside `All Changes (Combined)` so the reviewer can switch directly between the combined range diff and any individual commit, or step forward/backward with boundary-aware previous/next controls (disabled at the first/last commit).
- **FR-4 (Arbitrary 2-Way File Diff & `git difftool` Support):** `diffed` must compare any two arbitrary local files outside a Git repository. It must work cleanly as a drop-in `git difftool` (accepting two file path arguments, handling temporary files created by Git, and exiting cleanly with status code `0` when the window closes).
- **FR-5 (Arbitrary 2-Way Directory Diff):** `diffed` must recursively compare any two arbitrary local directories outside Git, presenting added, deleted, modified, and (optionally) identical entries in a browsable tree/list and opening any selected file pair in the side-by-side diff view.
- **FR-6 (CLI Launch & In-App Target Switching):** Users must be able to launch directly into a specific target from the command line (e.g., current repo pending changes, a Git revision/range, or two file/directory paths) *and* switch comparison targets—changing pending scope, picking different commits/ranges, or opening another repository/file/directory pair—inside the running GUI without restarting.

### 3.2 Side-by-Side Visual Diff Presentation

- **FR-7 (Row-Aligned Side-by-Side Diff View):**
  - *The "Why":* Classic Meld uses unpadded continuous panes connected by curved ribbons, which looks fluid for quick scans but misaligns horizontal line anchors and complicates future inline review comments. Padded row-aligned panes keep corresponding unchanged lines horizontally locked and give every diff row a stable anchor coordinate.
  - *The "What":* File diffs must render in two synchronized side-by-side panes (left = base/old, right = target/new) using virtual filler rows on the shorter side of asymmetric hunks so unchanged lines remain horizontally aligned. Both panes must display accurate per-side line numbers, synchronized vertical and horizontal scrolling, and distinct visual styling for added, deleted, and modified lines.
- **FR-8 (Intraline Change Highlighting):** Within modified line pairs, `diffed` must highlight fine-grained word/token insertions and deletions, coalescing trivial whitespace/punctuation gaps between adjacent edits into clean continuous blocks and suppressing choppy intraline boxes on wholesale unrelated line rewrites so changes remain easy to scan.
- **FR-9 (Syntax Highlighting):** `diffed` must apply language-aware syntax highlighting to source code in both panes based on file extension/filename, toned down by default (`Muted` intensity, with `Full` and `Off` options in `View ▾`) so syntax colors never fight with red/green diff and intraline highlights.
- **FR-10 (Overview Change Bar):** The diff viewport must include a vertical overview strip alongside the scrollbar indicating the relative positions of added, deleted, and modified regions across the entire file, allowing the user to click or drag to jump directly to any region.
- **FR-11 (Context Folding & Expansion):** Unchanged regions outside a configurable number of surrounding context lines must be collapsible (with a default collapsed state or one-action toggle), displaying an inline separator indicating the hidden line count, controls to expand incrementally (e.g., +20 lines up/down) or expand the full gap, and—when code follows the fold inside an enclosing function, method, class/impl, or document section—the enclosing scope context header (similar to `git diff`'s hunk context) on the left of the strip.
- **FR-12 (Special Files & Edge-Case Representation):** `diffed` must detect and represent non-standard file changes cleanly without rendering garbage bytes or crashing:
  - Non-image binary files: display a clear binary-file banner with left/right byte sizes (and hash/type if available); supported image formats render visually per `FR-21`.
  - Pure renames and copies (in Git mode): show the old-to-new path transition and similarity percentage (and render any content edits normally if modified).
  - File mode / executable bit changes and symlinks (showing symlink target diffs).
  - Non-UTF-8 text files: decode lossily with a visible encoding warning banner rather than failing to display.
  - Empty or one-sided files (added/deleted): render cleanly without spurious empty-line mismatches.
- **FR-21 (Side-by-Side Image & SVG Diff):**
  - *The "Why":* UI assets, icons, diagrams, and generated screenshots frequently change alongside code. Falling back to a "Binary File" placeholder forces reviewers out of `diffed` into external viewers, while inspecting `.svg` files purely as XML obscures visual regressions.
  - *The "What":* When comparing supported raster images (`PNG`, `JPEG`, `WebP`, `GIF`, `BMP`, `TIFF`, `ICO`, `PNM`) or vector `SVG` files—detected reliably from file content/magic bytes (so extensionless `git difftool` temp files work seamlessly)—`diffed` must render side-by-side **Before** and **After** views with:
    - Fixed two-column Before / After layout (displaying explicit missing-side placeholders for added or deleted images so left = base / right = target spatial semantics never shift).
    - Summary and per-side metadata: format, pixel dimensions (calling out dimension changes), frame count for animated images, byte delta, and identical-file indication.
    - Synchronized viewport controls: shared proportional **Fit** scaling (scaled to the larger width/height across both sides, capped at 100% by default so dimension changes stay proportionally visible without blurring small icons), synchronized zoom (`Fit`, `1:1` / `100%`, zoom in/out, double-click toggle, `Ctrl/Cmd+Scroll`), synchronized drag and scroll panning, and a transparency backdrop toggle (`Checkerboard`, `Dark`, `Light`).
    - **SVG dual-mode inspection:** `.svg` files open in visual side-by-side Image view by default with a 1-click **`Image` / `Source`** toggle (`v`) to inspect the full syntax-highlighted XML text diff.
    - **Graceful guardrails:** oversized raw files or extreme pixel dimensions (decompression bombs) defer decoding behind a safety banner with explicit opt-in; a corrupt or non-image opposite side renders an explicit error card without hiding a valid image on the other side.

### 3.3 Navigation, Search & Noise Controls

- **FR-13 (Changed-File Directory Tree Explorer & Filtering):** For multi-file comparisons (Git and directory diffs), `diffed` must present changed entries as a collapsible directory tree (default, with a 1-click toggle to a flat list) supporting:
  - Single-child directory compaction (e.g., `crates/diffed-core/src` collapsed to one row).
  - Status badges (`A`, `M`, `D`, `R`, `C`, `?`, `T`, `=`) and per-file diff stats (`+N / -M`).
  - Clear representation of removed and renamed items: deleted files shown in-place with red `D` styling (and wholly-deleted directories marked with `D`), same-directory renames shown as `old.rs → new.rs`, single cross-directory moves annotated with `← old/dir`, and whole moved directories (2+ files sharing the same old directory prefix) annotated directly on the directory row without duplicate entries.
  - Folder-level review rollups (`✓` when all descendants are reviewed, `!` when any descendant changed since review, or `X/Y` partial count) and instant path filtering (auto-expanding matching folders while filtering).
- **FR-14 (Keyboard-First Navigation, Review Keys & Contextual Help):** Users must be able to navigate entirely by keyboard using natural arrow/modifier bindings and single-letter review/view toggles (paused automatically while typing or inside modals): next/previous hunk (`Alt+Down`/`Alt+Up`, auto-focusing Hunk 1 on file open, stopping at the first/last hunk with boundary-aware controls, and visually marking the active hunk across the diff rows and overview bar), first/last hunk (`Home`/`End`, `g`/`G`), smooth vertical and horizontal scrolling (`←`/`→`/`↑`/`↓`, `PageUp`/`PageDown`), next/previous file (`Alt+Right`/`Alt+Left`), toggle file reviewed (`r`), hide reviewed (`R`), toggle Tree/Flat (`x`), focus file filter (`f`), open search (`/`), open target picker (`o`), step next/previous commit in range mode (`Ctrl/Cmd+Right`/`Ctrl/Cmd+Left`, `>`/`<`), cycle fold/whitespace/syntax/theme (`z`/`w`/`s`/`t`), and open a contextual keyboard shortcuts help modal (`?`).
- **FR-15 (In-Diff Text Search):** Users must be able to search for text within the active file diff (`Ctrl+F` / `Cmd+F`), highlighting all matches across left and right panes, showing current match index and total match count, and stepping forward/backward through matches. Jumping to a match inside a collapsed unchanged region must automatically expand that region.
- **FR-16 (Diff Noise Controls):** Users must be able to toggle:
  - Whitespace handling (exact diff, ignore trailing/EOL whitespace, ignore all whitespace changes).
  - Showing or hiding identical files (in 2-way directory diff mode).
  - Folding vs. showing full file context.

### 3.4 Local Code Review Workflow & Live Reload

- **FR-17 (Session-Scoped Reviewed-File Tracking & Guided Progression):** In multi-file views (Git and directory diffs), users must be able to mark or unmark individual files as "reviewed" for the duration of the current window session, with a persistent progress indicator (e.g., `5 / 14 reviewed`) and a toggle to hide already-reviewed files. Marking the active file reviewed automatically advances to the next unreviewed file to keep the review flowing smoothly.
- **FR-18 (Automatic Stale-Review Invalidation):**
  - *The "Why":* During local review of live edits or AI-generated changes, a file the human already signed off on may be modified again on disk. Leaving its checkmark intact creates a dangerous blind spot.
  - *The "What":* Reviewed marks must be bound to a content fingerprint of that file's diff. Whenever a live reload or target update changes a reviewed file's diff content, `diffed` must automatically clear its reviewed mark and display a visible "changed since reviewed" indicator until the user inspects or re-marks it.
- **FR-19 (Live Auto-Reload):** When viewing Git pending changes, Git refs (such as a branch tip or `HEAD`), or arbitrary files/directories on disk, `diffed` must watch for relevant filesystem and Git metadata changes, recompute affected diffs automatically in the background (debounced to avoid thrashing during burst writes), and preserve the user's currently selected file and approximate scroll position whenever that file still exists.
- **FR-20 (Commit Context Header):** When viewing a single Git commit or a commit range, `diffed` must display the relevant commit metadata: abbreviated/full commit hash, subject line (with expandable full commit message body), author, and commit timestamp.

### 3.5 Primary User Workflow

```mermaid
stateDiagram-v2
    [*] --> Launch : CLI args or GUI open
    Launch --> TargetSelect : No target specified
    Launch --> MultiFileReview : Git repo / range / 2 directories
    Launch --> SingleFileDiff : 2 arbitrary files / git difftool

    TargetSelect --> MultiFileReview : Pick repo, pending scope, commits, or dir pair
    TargetSelect --> SingleFileDiff : Pick file pair

    state MultiFileReview {
        [*] --> InspectFile
        InspectFile --> InspectFile : Next/Prev hunk, search, fold, filter
        InspectFile --> InspectFile : Mark/unmark reviewed
        InspectFile --> CommitStep : Toggle range commit-by-commit
        CommitStep --> InspectFile : Return to combined range diff
        InspectFile --> LiveRefresh : Disk or Git ref changed
        LiveRefresh --> InspectFile : Recompute diff & invalidate stale reviewed marks
    }

    MultiFileReview --> TargetSelect : Switch target/commits in-app
    SingleFileDiff --> SingleFileDiff : Live reload on file change
    SingleFileDiff --> TargetSelect : Open new comparison
```

### 3.6 UI/UX Standards & Guidelines

- **Colorblind-Safe Indicators:** Never rely on red/green hue alone; pair color tints with explicit gutter symbols (`+`, `-`, `~`), status letters (`A`, `M`, `D`, `R`, `?`), and distinct contrast levels in both light and dark themes.
- **Layout Stability:** Live reloads, search bar toggles, and context expansions must never cause unexpected scroll jumps or lose the user's active file when it remains part of the diff.
- **Platform Conventions:** Respect native modifier keys (`Cmd` on macOS, `Ctrl` on Linux/Windows), native path separators, and HiDPI / fractional display scaling across Linux (Wayland & X11), macOS, and Windows.
- **Progressive Disclosure:** Secondary panels (full commit message body, search bar, noise filters, commit picker) remain compact or collapsible so the side-by-side diff canvas occupies maximum screen real estate by default.

### 3.7 Deferred / Future Scope (Post-v1)

The following capabilities are explicitly planned for future milestones and are **out of scope for v1**:

- **Inline Review Comments:** Anchoring human review comments to specific files, lines, or hunks, plus exporting structured review feedback (e.g., for humans or AI coding agents).
- **Persistent Review Sessions:** Saving reviewed-file state and comments on disk across application restarts.
- **Unified Diff View Mode:** Single-column inline diff presentation as an alternative to side-by-side.
- **Optional Continuous Curved-Band Layout:** A classic Meld unpadded layout mode with Bezier center-gutter connectors.

---

## 4. Non-Functional Requirements

- **NFR-1 (Implementation Platform Constraint):** `diffed` must be implemented in Rust using **GPUI** as its native GPU-accelerated GUI framework.
- **NFR-2 (Cross-Platform First-Class Support):** Linux (Wayland and X11), macOS, and Windows are all first-class v1 targets, including proper handling of OS path conventions, case-insensitive filesystems, `LF` vs. `CRLF` line endings, and platform keyboard modifiers.
- **NFR-3 (Responsiveness & Frame Smoothness):**
  - Cold launch to first interactive frame on a warm OS cache: **< 300 ms**.
  - Switching between typical source files (up to 5,000 lines) to rendered side-by-side diff: **< 50 ms**.
  - Scrolling through large virtualized diffs (50,000+ rows): maintain **≥ 60 fps** with zero UI-thread blocking during diff computation, syntax parsing, or filesystem watching.
- **NFR-4 (Strict Read-Only & Offline Guarantee):** Zero write syscalls against any user workspace, compared file/directory, or `.git` directory. Zero outbound network connections or telemetry.
- **NFR-5 (Scalability & Graceful Degradation):** Must handle large repositories (500+ changed files) and large individual files (50,000+ lines or multi-megabyte generated files) without exhausting memory or freezing. Files exceeding configurable size or line-length thresholds must degrade gracefully (e.g., disabling intraline diff or syntax highlighting with an explicit banner, or requiring explicit opt-in to render huge blobs).
- **NFR-6 (Headless Testability):** All non-rendering domain logic—Git inspection, directory traversal, diffing, intraline alignment, row padding, search, filtering, and review-state invalidation—must be cleanly decoupled from GPUI so automated tests run fast and deterministically in headless CI environments without a display server.

---

## 5. Explicit Non-Goals

- **No Text Editing:** Diff panes are strictly read-only. Editing code belongs in the user's editor or IDE.
- **No 3-Way Merge or Conflict Resolution:** `diffed` is not a `git mergetool` or 3-way merge editor.
- **No Git Write Operations:** No staging/unstaging hunks, discarding working-tree changes, creating commits, switching branches, rebasing, stashing, or pushing/pulling.
- **No Full Git Client / History Graph:** `diffed` focuses on selecting and reviewing commits/ranges, not full DAG visualization, repository administration, or `git blame` exploration.
- **No Remote Forge Integration:** No GitHub, GitLab, Bitbucket, or Gerrit API synchronization in v1.
- **No Non-Git VCS Support in v1:** Version-control features target Git exclusively (arbitrary file and directory diffs remain VCS-agnostic).
