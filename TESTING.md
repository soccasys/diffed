# Testing Strategy & Test Plan

## 1. Testing Strategy

`diffed`'s architecture enforces a hard boundary between `diffed-core` (pure Rust domain logic with zero GPUI dependencies) and the `diffed` GPUI desktop shell. This boundary is our primary verification lever:

- **Fast, deterministic headless core tests** verify the overwhelming majority of product risk—Git commit/range semantics, directory comparison, Histogram diffing, row alignment, UTF-8 intraline spans, `syntect` guardrails, context folding math, search, whitespace filters, and stale-review invalidation—without requiring a GPU, Wayland/X11 server, or OS windowing system (`NFR-6`).
- **Real-repository & real-filesystem integration tests** exercise `gix`, directory walkers, and `notify` debouncing against programmatically generated temporary Git repos and directory trees across Linux, macOS, and Windows.
- **Headless GPUI interaction tests** verify `WorkspaceView` flows (search auto-expanding collapsed folds, review toggling, CLI resolution) using GPUI's `#[gpui::test]` (`TestAppContext`).
- **Manual cross-platform visual QA** validates the properties automated headless suites cannot fully guarantee: 60+ fps perceived scrolling, HiDPI text crispness with `Liberation Mono`, Wayland/X11/macOS/Windows window decorations, colorblind readability, and real `git difftool` handoff.

```mermaid
flowchart BT
    L1["Layer 1: Unit & Property Invariant Tests (diffed-core)<br/>Milliseconds, deterministic, zero I/O or GPU"]
    L2["Layer 2: Real Git & Filesystem Integration Tests (diffed-core)<br/>Temp repos via gix, dir walks, debounced watcher"]
    L3["Layer 3: Headless GPUI View & CLI Tests (diffed)<br/>#[gpui::test] TestAppContext: search-expand, review state, CLI"]
    L4["Layer 4: Cross-Platform Manual Visual & Interactive QA<br/>Linux (Wayland/X11), macOS, Windows, git difftool, 60fps check"]

    L1 --> L2 --> L3 --> L4
```

---

## 2. Automated Test Suites

Run the full automated suite (use `-j 1` on memory-constrained machines):

```bash
cargo test --workspace -j 1
cargo clippy --workspace --all-targets -j 1 -- -D warnings
```

| Suite / Module | Scope & Verified Behaviors | Flagship / Property Tests |
| :--- | :--- | :--- |
| `diffed_core::diff` | Histogram line diff, virtual filler padding, binary/non-UTF-8/size guardrails, whitespace modes, multibyte UTF-8 intraline spans with word-aligned prefix/suffix trimming, lazy deferred large-hunk rows, whitespace-gap bridging & unrelated-rewrite suppression (`FR-7`, `FR-8`, `FR-12`, `FR-16`) | `prop_alignment_reconstructs_both_sides` (`proptest` verifying Core Invariant 2 & UTF-8 span boundaries), `intraline_bridges_spaces_and_suppresses_unrelated_rewrites`, `intraline_trims_long_lines_and_defers_large_hunks_without_warning`, `binary_and_non_utf8_and_large_guards` |
| `diffed_core::highlight` | `syntect` syntax highlighting, 4 KiB long-line guardrail, cancellable prefix-shared highlighting, disjoint UTF-8-safe span merging across syntax/intraline/search layers (`FR-9`, `NFR-5`) | `highlights_rust_and_guards_long_lines`, `cancellable_highlighter_aborts_immediately_when_cancelled`, `merge_styled_runs_partitions_utf8_cleanly` |
| `diffed_core::image` | Magic-byte & SVG format detection (including extensionless temp paths), header dimension probing, decompression-bomb byte/pixel guardrails, one-sided/corrupt-side isolation, shared proportional Fit scaling, synchronized zoom/pan clamping (`FR-21`, `NFR-5`) | `detects_raster_formats_by_magic_bytes_without_extension`, `detects_svg_and_extracts_dimensions_and_respects_source_toggle`, `enforces_decompression_bomb_and_byte_limits_until_forced`, `shared_proportional_fit_scale_preserves_relative_sizes_and_clamps_pan`, `prop_hostile_bytes_never_panic_image_detection` (`proptest` verifying Core Invariant 6) |
| `diffed_core::fold` | Segment projection, `DisplayRowIndex` $\leftrightarrow$ `AlignedRowIndex` monotonicity, incremental expand, search auto-visibility (`FR-11`, `FR-15`) | `fold_projection_maps_and_expands_monotonically` |
| `diffed_core::context` | Language-aware fold strip scope/function context headers (`impl`/`class` + `fn`/`def`/methods, multi-line signatures, closed-scope isolation, trailing-fold suppression, Markdown headings & TOML sections) (`FR-11`) | `rust_impl_and_multiline_fn_context_and_trailing_fold_is_none`, `closed_previous_function_does_not_leak_into_top_level_or_sibling_fn`, `python_class_and_def_context`, `typescript_class_method_ignores_control_flow_blocks`, `markdown_nested_headings_and_toml_section_context` |
| `diffed_core::search` | Unicode-safe case-insensitive & case-sensitive search, match cycling, active match span lookup (`FR-15`) | `case_insensitive_unicode_search_returns_valid_byte_ranges`, `diff_search_cycles_matches_and_tracks_active_span` |
| `diffed_core::review` | Session reviewed-file tracking, `ContentDigest` reconciliation, automatic stale-review invalidation (`FR-17`, `FR-18`) | `stale_review_invalidation_clears_only_changed_files` |
| `diffed_core::tree` | Compacted single-child directory tree, whole-directory rename detection, same-dir & cross-dir file rename labels, wholly-deleted subtree detection, folder review rollups, and collapse/force-expand projection (`FR-13`) | `compacts_single_child_directories_and_rolls_up_review_and_deletions`, `detects_moved_directory_and_formats_single_file_renames_cleanly`, `collapse_hides_children_unless_force_expand_is_active` |
| `diffed_core::source::fs` | Arbitrary 2-way file diffs, recursive 2-way directory diffs, identical-file toggle (`FR-4`, `FR-5`, `FR-16`) | `dir_diff_detects_added_deleted_modified_and_identical`, `file_pair_loads_content_and_exits_cleanly_with_one_missing` |
| `diffed_core::source::git` | Read-only `gix` pending scopes (`AllPending`, `Unstaged`, `Staged` + untracked files in existing & newly created nested subdirectories respecting root/nested `.gitignore` and overriding `status.showUntrackedFiles = no`), single commits, `A..B` two-dot & `A...B` merge-base ranges, inclusive root-commit ranges (`<root>^..tip`), commit-by-commit stepping, recent commits, and `list_refs` (lightweight/annotated tags, local/remote branches, non-commit tag skipping, date-descending sort) (`FR-1`–`FR-3`, `FR-20`, `NFR-4`) | `git_pending_single_commit_and_range_step_are_strictly_read_only` (Core Invariant 1), `git_pending_detects_subdirectory_changes_and_respects_gitignore`, `git_three_dot_merge_base_and_recent_commits`, `list_refs_handles_tags_branches_remotes_and_is_strictly_read_only` |
| `diffed_core::watcher` | Debounced `notify` filesystem watching coalescing burst writes, dynamic `.gitignore`-aware watching of existing and newly created nested subdirectories, `.gitignore` edit resync, ripgrep `.ignore` exclusion, and watch-cap truncation reporting (`FR-19`) | `watcher_debounces_burst_edits_into_reload_signal`, `git_pending_watcher_detects_existing_and_newly_created_subdirectories_and_respects_gitignore`, `walk_non_ignored_dirs_ignores_ripgrep_dot_ignore_and_reports_truncation` |
| `diffed::cli` | CLI target resolution for 2-way files, 2-way directories, and flags (`FR-4`–`FR-6`) | `resolves_two_files_and_two_directories_from_cli` |
| `diffed::icon` | Embedded app icon decoding (zero-residue transparent corners + opaque center), titlebar badge, multi-size `.ico`, `.icns`, Linux `.desktop`, and macOS `Info.plist` integrity | `embedded_app_icons_decode_cleanly`, `platform_icon_containers_and_metadata_are_valid` |
| `diffed::workspace` | Headless GPUI `WorkspaceView` rendering/state harness via `#[gpui::test]` (keybindings, bundled fonts, search auto-expand, reviewed auto-advance, sidebar tree/flat scroll-row alignment, smooth arrow tap/cruise/snap kinematics, contextual `?` help modal sections, side-by-side image & SVG Image/Source decoding & viewport controls, inclusive picker range ordering, tabbed tag/branch comparison, ref disambiguation/filtering, and `last_repo_root` persistence) (`FR-2`, `FR-6`, `FR-11`, `FR-13`–`FR-15`, `FR-17`, `FR-21`) | `headless_gpui_search_expands_fold_and_review_auto_advances`, `headless_gpui_sidebar_row_index_accounts_for_dir_headers_and_collapsed_reveal`, `headless_gpui_press_smooth_scroll_schedules_next_frame_without_panicking`, `headless_gpui_image_diff_and_svg_source_toggle`, `headless_gpui_tabbed_picker_selects_tags_and_preserves_repo_root`, `picker_ref_disambiguation_and_filtering_work_accurately`, `contextual_help_sections_adapt_to_image_range_and_single_file_modes`, `smooth_scroll_tap_hold_cruise_and_line_boundary_stop`, `inclusive_picker_range_is_order_independent_and_inclusive` |

---

## 3. Core Invariants

Every implementation and refactor **must** preserve these seven non-negotiable invariants:

1. **Strict Read-Only Safety (`NFR-4`):** No code path in `diffed-core` or `diffed` may create, modify, delete, or lock any file inside an inspected repository (`.git/` or working tree) or compared directory/file pair. Integration tests assert unchanged directory/repo tree digests before and after inspection.
2. **Aligned Row Monotonicity & Lossless Reconstruction (`FR-7`):** For any text diff, extracting all non-filler left rows from `Vec<AlignedRow>` yields strictly increasing line numbers $1..L_{\text{left}}$ matching the exact left file lines; extracting all non-filler right rows yields strictly increasing line numbers $1..L_{\text{right}}$ matching the exact right file lines.
3. **UTF-8 Span & Boundary Safety (`FR-8`, `FR-9`, `FR-15`):** Every intraline highlight range, `syntect` token range, and search match range must satisfy `start <= end <= line.len()` with both endpoints on valid UTF-8 character boundaries. Merging any combination of span layers produces sorted, non-overlapping runs covering `0..line.len()` without panicking.
4. **Folding Bijection & Search Visibility (`FR-11`, `FR-15`):** Mapping between `DisplayRowIndex` and `AlignedRowIndex` remains strictly monotonic across arbitrary fold/expand sequences. Expanding a collapsed region never alters underlying `AlignedRow` content, and navigating to any `SearchMatch` leaves that match's row visible in the active projection.
5. **Stale-Review Invalidation Soundness (`FR-17`, `FR-18`):** Whenever a snapshot reload produces a different `ContentDigest` for a file previously marked reviewed, its reviewed mark is cleared unconditionally and flagged `ChangedSinceReviewed`. Reloading an identical diff preserves its reviewed mark.
6. **Zero Panics & Bounded Degradation on Hostile Inputs (`FR-12`, `FR-21`, `NFR-5`):** Binary files, malformed/corrupt images, decompression-bomb image headers, arbitrary invalid UTF-8 byte sequences, 0-byte files, symlink loops, 100 KiB single-line minified files, and files deleted mid-read never panic, deadlock, or block the UI thread; heavy passes (`syntect`, intraline diff, full image decode) enforce their configured size/line/pixel limits deterministically.
7. **Generation-Token Ordering (`FR-19`):** Completing a background snapshot or file-diff task with an older `GenerationId` never overwrites UI or review state belonging to a newer generation.

---

## 4. Manual / Interactive QA Checklist

- [ ] **Window Decorations & Wayland/X11 Chrome:** Launch `diffed` on Linux (GNOME Wayland CSD, KDE/Sway Wayland SSD, and X11), macOS, and Windows; confirm title bar, drag-to-move, double-click maximize, minimize/maximize/close buttons, and window resizing all work reliably.
- [ ] **Cross-Platform Rendering & HiDPI:** Verify `Liberation Mono` renders crisply on standard and fractional-scale monitors, side-by-side rows stay horizontally aligned, and native shortcuts (`Cmd` on macOS, `Ctrl` on Linux/Windows) work.
- [ ] **Git Pending, Tags/Branches & Range Review:** Open a repo with staged, unstaged, untracked, renamed, binary, and mode-changed files; switch pending scopes from the top-left sidebar rail, then open the tabbed target picker (`Ctrl/Cmd+P`) to compare two tags (`v0.1.0..v1.0.0`), switch between `..` and `...` on branches (`main...HEAD`), and toggle between `Combined` and `Commit k/N` stepping.
- [ ] **Live Auto-Reload & Stale Review Invalidation:** Mark 2 files reviewed, edit one externally, and verify the diff refreshes automatically, scroll position stays stable on unaffected lines, and only the modified file loses its reviewed mark with the amber `!` stale indicator.
- [ ] **2-Way File, Directory & `git difftool` Handoff:** Run `diffed dirA dirB` (verify `Identical` toggle and drill-down) and invoke `git difftool --extcmd="diffed"` (verify single-file mode and clean exit code `0` on window close).
- [ ] **Search, Folding & Overview Bar:** Search for text inside a collapsed unchanged section (`Ctrl/Cmd+F`) and confirm auto-expansion; click on the overview change bar to jump across a 10,000+ line diff smoothly.
- [ ] **Colorblind & Theme Readability:** Toggle Dark and Light themes (`t`); confirm added/deleted/modified rows remain unambiguously distinguishable via gutter symbols (`+`, `-`, `~`) and status badges (`A`, `M`, `D`, `R`, `?`) without relying on hue alone.
- [ ] **Side-by-Side Image & SVG Diff:** Compare modified raster images (PNG with transparency, JPEG, WebP, GIF) with matching and differing dimensions, added/deleted images, and `.svg` files; confirm proportional Fit scaling shows size changes accurately, zoom (`+`/`-`/`1:1`/`Fit`/`Ctrl+Scroll`/double-click) and drag-pan stay synchronized across Before/After panes, `Check`/`Dark`/`Light` transparency backdrops switch cleanly, `.svg` toggles seamlessly between `Image` and `Source` (`v`), and live edits refresh without losing zoom/pan.
- [ ] **Large & Pathological Files:** Open a 50,000-line file, a single-line 500 KiB minified JS file, a binary archive, and a corrupted or oversized image; verify UI remains responsive and degradation banners are clear.

---

## 5. Planned Test Expansion

1. **Expanded Property-Based Tests (`proptest`):** Add property suites covering random fold/expand sequences (Core Invariant 4) and random overlapping span merges across syntax/intraline/search layers (Core Invariant 3).
2. **Performance Benchmarks (`criterion`):** Track diff + alignment + intraline + folding latency on 5,000-line and 50,000-line fixtures to enforce `NFR-3` (`< 50 ms` typical file switch) in CI.
3. **Structured Fuzzing (`cargo-fuzz`):** Fuzz raw byte ingestion, UTF-8 lossy decoding, intraline tokenization, and `syntect` guardrails against panics and pathological regex inputs.
4. **Cross-Platform CI Matrix:** Run `cargo test --workspace -j 1` across Linux, macOS, and Windows runners, covering `CRLF` and case-insensitive filesystem edge cases.
