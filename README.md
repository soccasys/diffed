# diffed

> **Status:** Early design phase (pre-implementation). Documentation below describes the planned v1 target scope.

`diffed` is a planned native, strictly read-only graphical diff and local code review application written in Rust with [GPUI](https://www.gpui.rs/). It bridges classic Meld-style visual comparison of arbitrary files and directories with first-class local Git code review across pending changes, single commits, and contiguous commit ranges—offline, fast, and without mutating your working tree or repository.

## Planned v1 Highlights (Target Scope)

- **Unified Local Diffing:** Inspect Git pending changes (unstaged, staged, untracked, combined), single commits, contiguous commit ranges (`A..B` / `A...B`), or any two arbitrary files or directories on disk (including drop-in `git difftool` usage).
- **Combined & Commit-by-Commit Review:** Toggle smoothly between the cumulative diff of a commit range and stepping through each commit individually.
- **Row-Aligned Side-by-Side Diffs:** Synchronized side-by-side panes with syntax highlighting, intraline word/character highlights, collapsible unchanged context, an overview change bar, and in-diff text search.
- **Live Local Review Ergonomics:** Automatic background reload when files or Git refs change on disk, plus session-scoped reviewed-file checkmarks that automatically invalidate if a file's diff changes underneath you.
- **Strictly Read-Only & Cross-Platform:** Zero mutations to files or Git state, targeting Linux (Wayland/X11), macOS, and Windows.

## Documentation

- [`SPECIFICATION.md`](SPECIFICATION.md) — **What & Why:** Problem statement, core design principles, numbered v1 functional requirements (`FR-1`–`FR-20`), non-functional requirements, deferred future scope (such as inline review comments), and explicit non-goals.
- [`ARCHITECTURE.md`](ARCHITECTURE.md) — **How (Target Architecture):** Planned Cargo workspace boundary (`diffed-core` vs. raw GPUI shell), canonical coordinates and crate boundaries (`gix`, `imara-diff`, `syntect`), diff/alignment/folding pipeline, live-reload concurrency model, and graceful degradation semantics.
- [`TESTING.md`](TESTING.md) — **Verification Plan:** Headless-first testing strategy, testing pyramid, planned verification suites, seven non-negotiable Core Invariants, and release QA checklist.

*(Once crate scaffolding selects exact bundled monospace font and syntax assets, `THIRD_PARTY_LICENSES.md` and `LICENSES/` will be added to track third-party attribution.)*

## License

Planned license: MIT *(license file to be added with initial crate scaffolding)*.
