# Testing Strategy & Test Plan

> **Status:** Pre-implementation verification plan. No test suites or runnable Cargo targets exist yet; this document defines the testing strategy, planned verification layers, non-negotiable Core Invariants, and manual QA plan that implementation must uphold.

## 1. Testing Strategy

`diffed`'s architecture enforces a hard boundary between `diffed-core` (pure Rust domain logic with zero GPUI dependencies) and the `diffed` GPUI desktop shell. This boundary is our primary verification lever:

- **Fast, deterministic headless core tests** verify the overwhelming majority of product risk—Git commit/range semantics, directory comparison, Histogram diffing, row alignment, UTF-8 intraline spans, `syntect` guardrails, context folding math, search, whitespace filters, and stale-review invalidation—without requiring a GPU, Wayland/X11 server, or OS windowing system (`NFR-6`).
- **Real-repository & real-filesystem integration tests** exercise `gix`, directory walkers, and `notify` debouncing against programmatically generated temporary Git repos and directory trees across Linux, macOS, and Windows.
- **Headless GPUI interaction tests** verify keyboard navigation, focus routing, target switching, and UI state synchronization using GPUI's built-in headless test context.
- **Manual cross-platform visual QA** validates the properties automated headless suites cannot fully guarantee: 60+ fps perceived scrolling, HiDPI text crispness with the bundled monospace font, colorblind readability, and real `git difftool` handoff.

```mermaid
flowchart BT
    L1["Layer 1: Unit & Property Invariant Tests (diffed-core)<br/>Milliseconds, deterministic, zero I/O or GPU"]
    L2["Layer 2: Real Git & Filesystem Integration Tests (diffed-core)<br/>Temp repos via gix/git, dir walks, debounced watcher"]
    L3["Layer 3: Headless GPUI View & Keybind Tests (diffed)<br/>GPUI TestAppContext: navigation, search-expand, live reload UI"]
    L4["Layer 4: Cross-Platform Manual Visual & Interactive QA<br/>Linux (Wayland/X11), macOS, Windows, git difftool, 60fps check"]

    L1 --> L2 --> L3 --> L4
```

---

## 2. Planned Verification Suites

*(Planned layout — exact Cargo test commands and verified suite coverage tables will be added here once the workspace and test suites are implemented.)*

| Planned Suite / Area | Target Crate | Planned Scope & Verified Behaviors |
| :--- | :--- | :--- |
| **Diff & Row Alignment** | `diffed-core` | Histogram line diff, virtual filler padding, symmetric/asymmetric hunks, empty/one-sided files, `LF`/`CRLF` handling, whitespace noise modes (`FR-7`, `FR-16`). |
| **Intraline & Span Merging** | `diffed-core` | Tokenized word/char intraline spans, bounded-hunk fallback, merging syntax + intraline + search spans on multi-byte UTF-8 and emoji lines (`FR-8`, `FR-9`, `FR-15`). |
| **Context Folding & Search** | `diffed-core` | Segment projection, `DisplayRowIndex` $\leftrightarrow$ `AlignedRowIndex` bijection, incremental expand up/down/all, auto-expansion when jumping to hidden search matches (`FR-11`, `FR-15`). |
| **Hostile Inputs & Guardrails** | `diffed-core` | Binary detection, non-UTF-8 lossy decode banners, oversized files ($> 10\text{ MiB}$), pathological minified lines ($> 4\text{ KiB}$) bypassing `syntect` without stalling (`FR-12`, `NFR-5`). |
| **Review State & Concurrency** | `diffed-core` | Session reviewed-file tracking, `ContentDigest` stale-review invalidation (`FR-17`, `FR-18`), generation-token rejection of out-of-order async results. |
| **Git Provider Integration (`gix`)** | `diffed-core` | Temp repos covering unstaged/staged/untracked pending scopes, root commits, single commits, `A..B` two-dot and `A...B` merge-base ranges, commit-by-commit stepping, renames, symlinks, file-mode changes, and strict read-only verification (`FR-1`–`FR-3`, `FR-12`, `FR-20`). |
| **Directory & Live Reload Integration** | `diffed-core` | Recursive 2-way directory trees, identical-file toggling, symlink-cycle safety, debounced `notify` reload on file/ref edits, graceful handling of deleted active files (`FR-4`, `FR-5`, `FR-19`). |
| **GPUI Interaction Harness** | `diffed` | Keyboard-first hunk/file/commit stepping, file filtering, search bar focus/navigation, target switcher, and `git difftool` CLI argument parsing (`FR-6`, `FR-13`, `FR-14`). |

---

## 3. Core Invariants

Every implementation and refactor **must** preserve these seven non-negotiable invariants:

1. **Strict Read-Only Safety (`NFR-4`):** No code path in `diffed-core` or `diffed` may create, modify, delete, or lock any file inside an inspected repository (`.git/` or working tree) or compared directory/file pair. Integration tests must assert unchanged directory/repo tree state and timestamps before and after inspection.
2. **Aligned Row Monotonicity & Lossless Reconstruction (`FR-7`):** For any text diff, extracting all non-filler left rows from `Vec<AlignedRow>` yields strictly increasing line numbers $1..L_{\text{left}}$ matching the exact left file lines; extracting all non-filler right rows yields strictly increasing line numbers $1..L_{\text{right}}$ matching the exact right file lines.
3. **UTF-8 Span & Boundary Safety (`FR-8`, `FR-9`, `FR-15`):** Every intraline highlight range, `syntect` token range, and search match range must satisfy `start <= end <= line.len()` with both endpoints on valid UTF-8 character boundaries. Merging any combination of span layers must produce sorted, non-overlapping runs covering `0..line.len()` without panicking.
4. **Folding Bijection & Search Visibility (`FR-11`, `FR-15`):** Mapping between `DisplayRowIndex` and `AlignedRowIndex` must remain strictly monotonic across arbitrary fold/expand sequences. Expanding a collapsed region must never alter the underlying `AlignedRow` content, and navigating to any `SearchMatch` must leave that match's row visible in the active projection.
5. **Stale-Review Invalidation Soundness (`FR-17`, `FR-18`):** Whenever a snapshot reload produces a different `ContentDigest` for a file previously marked reviewed, its reviewed mark must be cleared unconditionally and flagged `ChangedSinceReviewed`. Conversely, reloading an identical diff must preserve its reviewed mark.
6. **Zero Panics & Bounded Degradation on Hostile Inputs (`FR-12`, `NFR-5`):** Binary files, arbitrary invalid UTF-8 byte sequences, 0-byte files, symlink loops, 100 KiB single-line minified files, and files deleted mid-read must never panic, deadlock, or block the UI thread; heavy passes (`syntect`, intraline diff) must enforce their configured size/line limits deterministically.
7. **Generation-Token Ordering (`FR-19`):** Completing a background snapshot or file-diff task with an older `GenerationId` must never overwrite UI or review state belonging to a newer generation.

---

## 4. Manual / Interactive QA Checklist (Planned for Release Verification)

- [ ] **Cross-Platform Rendering (Linux Wayland & X11, macOS, Windows):** Launch `diffed` on standard and HiDPI / fractional-scale monitors; confirm bundled monospace font renders crisply, side-by-side rows stay horizontally aligned, and native shortcuts (`Cmd` on macOS, `Ctrl` on Linux/Windows) work.
- [ ] **Git Pending & Range Review:** Open a repo with staged, unstaged, untracked, renamed, binary, and mode-changed files; switch pending scopes, then switch in-app to a multi-commit `main...HEAD` range and toggle between Combined and Commit-by-Commit stepping.
- [ ] **Live Auto-Reload & Stale Review Invalidation:** Mark 2 files reviewed, edit one of them externally (and commit or amend in a terminal), and verify the diff refreshes automatically, scroll position stays stable on unaffected lines, and only the modified file loses its reviewed mark with a changed-since-reviewed indicator.
- [ ] **2-Way File, Directory & `git difftool` Handoff:** Run `diffed dirA dirB` (verify identical-file toggle and drill-down) and configure `git difftool` to invoke `diffed "$LOCAL" "$REMOTE"` (verify immediate open and clean exit code `0` on window close).
- [ ] **Search, Folding & Overview Bar:** Search for text inside a collapsed unchanged section (`Ctrl+F` / `Cmd+F`) and confirm auto-expansion; click and drag on the overview change bar to jump across a 10,000+ line diff at smooth frame rates.
- [ ] **Colorblind & Theme Readability:** Inspect light and dark themes; confirm added/deleted/modified rows remain unambiguously distinguishable via gutter symbols (`+`, `-`, `~`) and status badges without relying on red/green hue alone.
- [ ] **Large & Pathological Files:** Open a 50,000-line file, a single-line 500 KiB minified JS file, and a binary archive; verify UI remains responsive and degradation banners are clear.

---

## 5. Planned Test Expansion

Once initial v1 crates and suites are in place, expand automated verification in priority order:

1. **Property-Based Tests (`proptest`):** Fuzz random line edits, arbitrary UTF-8 strings (including multi-byte combining marks and emoji), and random fold/expand operation sequences against Core Invariants 2, 3, and 4.
2. **Performance Benchmarks (`criterion`):** Track diff + alignment + intraline + folding latency on 5,000-line and 50,000-line fixtures to enforce `NFR-3` (`< 50 ms` typical file switch) in CI.
3. **Structured Fuzzing (`cargo-fuzz`):** Fuzz raw byte ingestion, UTF-8 lossy decoding, intraline tokenization, and `syntect` guardrails against panics and quadratic/exponential blowups.
4. **Cross-Platform CI Matrix:** Run headless `diffed-core` and GPUI test suites across Linux, macOS, and Windows runners, including `CRLF` and case-insensitive filesystem edge cases.
