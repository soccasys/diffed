use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use diffed_core::{
    AlignedRow, AlignedRowIndex, AlignedRowKind, ByteSpan, ChangeStatus, ChangedFileEntry,
    CommitInfo, ComparisonTarget, DiffOptions, DiffSearchState, DiffSnapshot, DiffSource,
    DiffWatcher, DisplayRow, DisplayRowIndex, FileDiffBody, FileIdentity, FileReviewStatus,
    FileTreeRow, FoldProjection, GenerationId, GitDiffSource, GitRefInfo, GitRefKind,
    HighlightedDiff, IMAGE_PANE_PADDING, ImageBackdrop, ImageDimensions, ImageViewportState,
    ImageZoomMode, PendingScope, RangeSemantics, RangeViewMode, RelPath, ReviewState, Side,
    SideLine, ThemeKind, WatchSignal, WatchStatus, WhitespaceMode, ancestor_dir_prefixes,
    build_file_tree, compute_file_diff_with_path, compute_intraline_spans_bounded,
    fold_context_header, highlight_text_diff_cancellable, is_svg_pair, merge_styled_runs,
    open_source_for_target, parse_git_spec_target, tree_file_order, warm_syntax_assets,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Bounds, Context, FocusHandle, Focusable, FontStyle, FontWeight,
    HighlightStyle, InteractiveElement as _, IntoElement, KeyBinding, KeyDownEvent, KeyUpEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, PathBuilder,
    Pixels, Render, ScrollDelta, ScrollEvent, ScrollStrategy, SharedString, Styled as _, StyledText,
    UniformListScrollHandle, Window, actions, canvas, div, fill, img, point, px, size, uniform_list,
};

use crate::assets::MONO_FONT_FAMILY;
use crate::cli::LaunchConfig;
use crate::icon::titlebar_icon_image;
use crate::image_view::{
    DecodedImagePair, DecodedImageSide, decode_image_diff, format_image_diff_summary,
    format_side_meta, format_zoom_label, render_image_canvas,
};
use crate::theme::{SyntaxIntensity, UiTheme, blend_syntax_color};
use crate::window_chrome::{
    apply_csd_outer_frame, render_csd_window_controls, render_header_drag_spacer,
};

/// Fixed uniform height for every row inside the virtualized diff `uniform_list`
/// (both code rows and inline fold banners) so adjacent rows meet seamlessly with
/// zero horizontal gaps.
const DIFF_ROW_HEIGHT: f32 = 22.0;

/// Duration of a `d` / `u` half-page ease-out glide.
const SMOOTH_HALF_PAGE_DURATION_SECS: f32 = 0.135;

/// Tuning parameters for one axis of [`SmoothScrollState`].
#[derive(Debug, Clone, Copy)]
struct SmoothScrollConfig {
    /// Fundamental grid unit to snap onto (e.g. `DIFF_ROW_HEIGHT` vertically, `1.0` char horizontally).
    unit_step: f32,
    /// Single-tap distance in grid units.
    tap_units: f32,
    /// Single-tap ease-out duration in seconds.
    tap_duration_secs: f32,
    /// Hold time before transitioning into steady continuous cruising.
    hold_delay_secs: f32,
    /// Steady cruising speed in position units per second.
    cruise_speed_per_sec: f32,
    /// Ease-out braking duration on key release in seconds.
    stop_duration_secs: f32,
}

const VERTICAL_SCROLL_CFG: SmoothScrollConfig = SmoothScrollConfig {
    unit_step: DIFF_ROW_HEIGHT,
    tap_units: 3.0,
    tap_duration_secs: 0.11,
    hold_delay_secs: 0.11,
    cruise_speed_per_sec: 30.0 * DIFF_ROW_HEIGHT,
    stop_duration_secs: 0.105,
};

const HORIZONTAL_SCROLL_CFG: SmoothScrollConfig = SmoothScrollConfig {
    unit_step: 1.0,
    tap_units: 8.0,
    tap_duration_secs: 0.095,
    hold_delay_secs: 0.11,
    cruise_speed_per_sec: 64.0,
    stop_duration_secs: 0.09,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollDirection {
    /// Positive axis direction (Down for `↓`/`PageDown`, Right for `→`).
    Down,
    /// Negative axis direction (Up for `↑`/`PageUp`, Left for `←`).
    Up,
}

impl ScrollDirection {
    fn sign(self) -> f32 {
        match self {
            Self::Down => 1.0,
            Self::Up => -1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum SmoothScrollPhase {
    #[default]
    Idle,
    Glide {
        start_pos: f32,
        target_pos: f32,
        elapsed_secs: f32,
        duration_secs: f32,
    },
    Cruise {
        dir: ScrollDirection,
        speed: f32,
    },
}

/// Deterministic frame-rate-independent smooth scroll state machine for arrow keys and `PageUp`/`PageDown`.
///
/// Supports snappy eased single taps (accumulating rapid taps), stutter-free continuous cruising
/// while held (ignoring OS key-repeat), and tight ease-out braking onto exact grid boundaries
/// (lines vertically, character columns horizontally) on key release.
#[derive(Debug, Default)]
struct SmoothScrollState {
    held_down: bool,
    held_up: bool,
    active_hold: Option<(ScrollDirection, f32)>,
    phase: SmoothScrollPhase,
    last_frame: Option<Instant>,
    frame_scheduled: bool,
}

impl SmoothScrollState {
    fn is_animating(&self) -> bool {
        !matches!(self.phase, SmoothScrollPhase::Idle) || self.active_hold.is_some()
    }

    fn stop(&mut self) {
        self.held_down = false;
        self.held_up = false;
        self.active_hold = None;
        self.phase = SmoothScrollPhase::Idle;
        self.last_frame = None;
    }

    fn snap_to_unit(
        pos: f32,
        dir: ScrollDirection,
        max_pos: f32,
        unit_step: f32,
        snap: bool,
    ) -> f32 {
        let clamped = pos.clamp(0.0, max_pos);
        if !snap || max_pos <= 0.0 || unit_step <= 0.0 {
            return clamped;
        }
        let snapped = match dir {
            ScrollDirection::Down => (clamped / unit_step).ceil() * unit_step,
            ScrollDirection::Up => (clamped / unit_step).floor() * unit_step,
        };
        snapped.clamp(0.0, max_pos)
    }

    fn snap_nearest_unit(pos: f32, max_pos: f32, unit_step: f32, snap: bool) -> f32 {
        let clamped = pos.clamp(0.0, max_pos);
        if !snap || max_pos <= 0.0 || unit_step <= 0.0 {
            return clamped;
        }
        ((clamped / unit_step).round() * unit_step).clamp(0.0, max_pos)
    }

    /// Starts (or accumulates) an eased glide by `delta` in `dir`, landing on a grid boundary.
    #[allow(clippy::too_many_arguments)]
    fn trigger_step(
        &mut self,
        dir: ScrollDirection,
        delta: f32,
        duration_secs: f32,
        cur_pos: f32,
        max_pos: f32,
        unit_step: f32,
        snap: bool,
    ) {
        let base_pos = match self.phase {
            SmoothScrollPhase::Glide {
                start_pos,
                target_pos,
                ..
            } if (target_pos - start_pos) * dir.sign() > 0.0 => target_pos,
            _ => cur_pos,
        };
        let raw_target = base_pos + dir.sign() * delta;
        let target_pos = Self::snap_nearest_unit(raw_target, max_pos, unit_step, snap);
        if (target_pos - cur_pos).abs() < 0.05 {
            self.phase = SmoothScrollPhase::Idle;
            return;
        }
        self.phase = SmoothScrollPhase::Glide {
            start_pos: cur_pos,
            target_pos,
            elapsed_secs: 0.0,
            duration_secs,
        };
    }

    /// Handles initial press (`!is_held`) of a directional arrow key.
    fn press_hold_key(
        &mut self,
        dir: ScrollDirection,
        cur_pos: f32,
        max_pos: f32,
        cfg: SmoothScrollConfig,
        snap: bool,
    ) {
        match dir {
            ScrollDirection::Down => self.held_down = true,
            ScrollDirection::Up => self.held_up = true,
        }
        self.active_hold = Some((dir, 0.0));
        self.trigger_step(
            dir,
            cfg.tap_units * cfg.unit_step,
            cfg.tap_duration_secs,
            cur_pos,
            max_pos,
            cfg.unit_step,
            snap,
        );
    }

    /// Handles `KeyUpEvent` for a directional hold key, smoothly braking onto the next grid
    /// boundary when releasing from continuous cruise.
    fn release_hold_key(
        &mut self,
        dir: ScrollDirection,
        cur_pos: f32,
        max_pos: f32,
        cfg: SmoothScrollConfig,
        snap: bool,
    ) {
        match dir {
            ScrollDirection::Down => self.held_down = false,
            ScrollDirection::Up => self.held_up = false,
        }

        let fallback_dir = match dir {
            ScrollDirection::Down if self.held_up => Some(ScrollDirection::Up),
            ScrollDirection::Up if self.held_down => Some(ScrollDirection::Down),
            _ => None,
        };
        if let Some(other) = fallback_dir {
            self.active_hold = Some((other, 0.0));
            if matches!(self.phase, SmoothScrollPhase::Cruise { .. }) {
                self.phase = SmoothScrollPhase::Cruise {
                    dir: other,
                    speed: cfg.cruise_speed_per_sec * 0.5,
                };
            }
            return;
        }

        if self.active_hold.is_some_and(|(d, _)| d == dir) {
            self.active_hold = None;
        }

        if let SmoothScrollPhase::Cruise { dir: cdir, speed } = self.phase
            && cdir == dir
        {
            let brake = (speed * 0.055).clamp(cfg.unit_step, cfg.unit_step * 2.0);
            let raw_stop = (cur_pos + cdir.sign() * brake).clamp(0.0, max_pos);
            let target_pos = Self::snap_to_unit(raw_stop, cdir, max_pos, cfg.unit_step, snap);
            if (target_pos - cur_pos).abs() < 0.05 {
                self.phase = SmoothScrollPhase::Idle;
            } else {
                self.phase = SmoothScrollPhase::Glide {
                    start_pos: cur_pos,
                    target_pos,
                    elapsed_secs: 0.0,
                    duration_secs: cfg.stop_duration_secs,
                };
            }
        }
    }

    /// Advances the scroll animation by `dt_secs` and returns the new clamped position (`>= 0.0`).
    fn step(&mut self, dt_secs: f32, cur_pos: f32, max_pos: f32, cfg: SmoothScrollConfig) -> f32 {
        let dt = dt_secs.clamp(0.0, 0.05);

        if let Some((hold_dir, held_elapsed)) = &mut self.active_hold {
            *held_elapsed += dt;
            let dir = *hold_dir;
            if *held_elapsed >= cfg.hold_delay_secs
                && !matches!(self.phase, SmoothScrollPhase::Cruise { dir: d, .. } if d == dir)
            {
                let initial_speed = match self.phase {
                    SmoothScrollPhase::Glide {
                        start_pos,
                        target_pos,
                        elapsed_secs,
                        duration_secs,
                    } if duration_secs > 0.0 => {
                        let u = (elapsed_secs / duration_secs).clamp(0.0, 1.0);
                        let inst = 3.0 * (1.0 - u).powi(2) * (target_pos - start_pos).abs()
                            / duration_secs;
                        inst.clamp(cfg.cruise_speed_per_sec * 0.45, cfg.cruise_speed_per_sec)
                    }
                    _ => cfg.cruise_speed_per_sec * 0.5,
                };
                self.phase = SmoothScrollPhase::Cruise {
                    dir,
                    speed: initial_speed,
                };
            }
        }

        match &mut self.phase {
            SmoothScrollPhase::Idle => cur_pos.clamp(0.0, max_pos),
            SmoothScrollPhase::Glide {
                start_pos,
                target_pos,
                elapsed_secs,
                duration_secs,
            } => {
                *elapsed_secs += dt;
                let u = if *duration_secs <= 0.0 {
                    1.0
                } else {
                    (*elapsed_secs / *duration_secs).clamp(0.0, 1.0)
                };
                let eased = 1.0 - (1.0 - u).powi(3);
                let next = (*start_pos + (*target_pos - *start_pos) * eased).clamp(0.0, max_pos);
                let finished = u >= 1.0 || (next - *target_pos).abs() < 0.05;
                if finished {
                    let final_pos = target_pos.clamp(0.0, max_pos);
                    self.phase = SmoothScrollPhase::Idle;
                    final_pos
                } else {
                    next
                }
            }
            SmoothScrollPhase::Cruise { dir, speed } => {
                let target_speed = cfg.cruise_speed_per_sec;
                let alpha = 1.0 - (-dt / 0.05).exp();
                *speed += (target_speed - *speed) * alpha;
                (cur_pos + dir.sign() * (*speed) * dt).clamp(0.0, max_pos)
            }
        }
    }
}

actions!(
    diffed,
    [
        NextHunk,
        PrevHunk,
        FirstHunk,
        LastHunk,
        NextFile,
        PrevFile,
        NextCommit,
        PrevCommit,
        ToggleReviewed,
        ToggleHideReviewed,
        ToggleFileTree,
        OpenSearch,
        NextSearchMatch,
        PrevSearchMatch,
        OpenTargetPicker,
        FocusFileFilter,
        Reload,
        ToggleFold,
        CycleWhitespace,
        CycleSyntaxIntensity,
        ToggleTheme,
        ToggleHelp,
        CloseOverlay,
        QuitApp,
    ]
);

/// Registers cross-platform keyboard shortcuts (`cmd-*` on macOS, `ctrl-*` on
/// Linux and Windows) per `FR-14` and UI/UX standards.
pub fn register_keybindings(cx: &mut App) {
    #[cfg(target_os = "macos")]
    const NEXT_COMMIT: &str = "cmd-right";
    #[cfg(not(target_os = "macos"))]
    const NEXT_COMMIT: &str = "ctrl-right";

    #[cfg(target_os = "macos")]
    const PREV_COMMIT: &str = "cmd-left";
    #[cfg(not(target_os = "macos"))]
    const PREV_COMMIT: &str = "ctrl-left";

    #[cfg(target_os = "macos")]
    const OPEN_SEARCH: &str = "cmd-f";
    #[cfg(not(target_os = "macos"))]
    const OPEN_SEARCH: &str = "ctrl-f";

    #[cfg(target_os = "macos")]
    const OPEN_PICKER: &str = "cmd-p";
    #[cfg(not(target_os = "macos"))]
    const OPEN_PICKER: &str = "ctrl-p";

    #[cfg(target_os = "macos")]
    const FOCUS_FILTER: &str = "cmd-l";
    #[cfg(not(target_os = "macos"))]
    const FOCUS_FILTER: &str = "ctrl-l";

    #[cfg(target_os = "macos")]
    const RELOAD_KEY: &str = "cmd-r";
    #[cfg(not(target_os = "macos"))]
    const RELOAD_KEY: &str = "ctrl-r";

    #[cfg(target_os = "macos")]
    const QUIT_KEY: &str = "cmd-q";
    #[cfg(not(target_os = "macos"))]
    const QUIT_KEY: &str = "ctrl-q";

    cx.bind_keys([
        // Chorded / special shortcuts active across the workspace
        KeyBinding::new("alt-down", NextHunk, Some("Workspace")),
        KeyBinding::new("alt-up", PrevHunk, Some("Workspace")),
        KeyBinding::new("home", FirstHunk, Some("Workspace")),
        KeyBinding::new("end", LastHunk, Some("Workspace")),
        KeyBinding::new("alt-right", NextFile, Some("Workspace")),
        KeyBinding::new("alt-left", PrevFile, Some("Workspace")),
        KeyBinding::new(NEXT_COMMIT, NextCommit, Some("Workspace")),
        KeyBinding::new(PREV_COMMIT, PrevCommit, Some("Workspace")),
        KeyBinding::new(OPEN_SEARCH, OpenSearch, Some("Workspace")),
        KeyBinding::new("f3", NextSearchMatch, Some("Workspace")),
        KeyBinding::new("shift-f3", PrevSearchMatch, Some("Workspace")),
        KeyBinding::new(OPEN_PICKER, OpenTargetPicker, Some("Workspace")),
        KeyBinding::new(FOCUS_FILTER, FocusFileFilter, Some("Workspace")),
        KeyBinding::new("f5", Reload, Some("Workspace")),
        KeyBinding::new(RELOAD_KEY, Reload, Some("Workspace")),
        KeyBinding::new("escape", CloseOverlay, Some("Workspace")),
        KeyBinding::new(QUIT_KEY, QuitApp, Some("Workspace")),
        // Single-letter shortcuts active only in `Nav` mode
        // (suppressed whenever any text input or modal overlay is open)
        KeyBinding::new("r", ToggleReviewed, Some("Nav")),
        KeyBinding::new("x", ToggleFileTree, Some("Nav")),
        KeyBinding::new("f", FocusFileFilter, Some("Nav")),
        KeyBinding::new("o", OpenTargetPicker, Some("Nav")),
        KeyBinding::new("z", ToggleFold, Some("Nav")),
        KeyBinding::new("w", CycleWhitespace, Some("Nav")),
        KeyBinding::new("s", CycleSyntaxIntensity, Some("Nav")),
        KeyBinding::new("t", ToggleTheme, Some("Nav")),
    ]);
}

/// Which lightweight inline text field is currently capturing typing inside `WorkspaceView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveInput {
    None,
    FileFilter,
    SearchQuery,
    PickerCommitFilter,
    PickerRefFilter,
    PickerGitSpec,
    PickerLeftPath,
    PickerRightPath,
}

/// Active tab inside the comparison target picker modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerTab {
    Commits,
    Refs,
    Files,
}

/// Scope filter inside the `Refs` (Tags & Branches) picker tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefFilterScope {
    All,
    Tags,
    Local,
    Remote,
}

/// Which endpoint slot in the `Refs` tab (`Base` or `Target`) receives the next clicked ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefSlot {
    Base,
    Target,
}

type IntralinePair = (Vec<ByteSpan>, Vec<ByteSpan>);

/// Complete computed state for the currently selected file.
struct ActiveFileState {
    entry: ChangedFileEntry,
    body: FileDiffBody,
    decoded_image: Option<DecodedImagePair>,
    svg_toggleable: bool,
    highlighted: HighlightedDiff,
    fold: FoldProjection,
    search: DiffSearchState,
    active_hunk_index: Option<usize>,
    max_line_chars: usize,
    /// On-demand cache for modified rows whose intraline spans were deferred past the eager budget.
    intraline_cache: RefCell<HashMap<AlignedRowIndex, IntralinePair>>,
    lazy_intraline_skipped_long_line: Cell<bool>,
}

/// Root GPUI view orchestrating comparison targets, commits + files sidebar, side-by-side
/// diff canvas, overview change bar, synced horizontal scrollbar, View menu, in-diff search,
/// target picker, live auto-reload, and guided session review progression.
pub struct WorkspaceView {
    focus_handle: FocusHandle,
    theme: UiTheme,
    syntax_intensity: SyntaxIntensity,
    diff_options: DiffOptions,
    fold_enabled: bool,

    // Target & snapshot state
    target: Option<ComparisonTarget>,
    /// Cached Git repository root so switching to a 2-way file/dir comparison does not hide Git tabs.
    last_repo_root: Option<PathBuf>,
    source: Option<Arc<dyn DiffSource>>,
    snapshot: Option<DiffSnapshot>,
    snapshot_gen: GenerationId,
    file_diff_gen: GenerationId,
    loading_snapshot: bool,
    loading_file: bool,
    error_banner: Option<String>,
    watch_warning: Option<String>,
    _watcher: Option<DiffWatcher>,
    _watcher_task: Option<gpui::Task<()>>,

    // File list / directory tree & review state
    selected_file_id: Option<FileIdentity>,
    file_filter: String,
    hide_reviewed: bool,
    file_tree_mode: bool,
    collapsed_dirs: HashSet<String>,
    review_state: ReviewState,
    file_list_scroll: UniformListScrollHandle,

    // Active file diff state
    active_file: Option<ActiveFileState>,
    highlight_cancel: Arc<AtomicBool>,
    diff_scroll: UniformListScrollHandle,
    smooth_scroll: SmoothScrollState,
    smooth_hscroll: SmoothScrollState,
    horizontal_offset_chars: usize,
    horizontal_scroll_pos: f32,

    // Synchronized side-by-side image diff viewport state
    image_viewport: ImageViewportState,
    image_pane_size: Rc<Cell<(f32, f32)>>,
    image_drag_last: Option<(f32, f32)>,
    svg_source_mode: bool,

    // UI overlays & interactive inputs
    active_input: ActiveInput,
    view_menu_open: bool,
    help_open: bool,
    search_open: bool,
    search_query: String,
    search_case_sensitive: bool,
    commit_body_expanded: bool,

    // Target / commit / ref picker modal state
    picker_open: bool,
    picker_tab: PickerTab,
    picker_loading: bool,
    picker_recent_commits: Vec<CommitInfo>,
    picker_refs: Vec<GitRefInfo>,
    picker_commit_filter: String,
    picker_ref_filter: String,
    picker_ref_scope: RefFilterScope,
    picker_ref_active_slot: RefSlot,
    picker_ref_base: Option<GitRefInfo>,
    picker_ref_target: Option<GitRefInfo>,
    picker_ref_semantics: RangeSemantics,
    picker_commits_scroll: UniformListScrollHandle,
    picker_refs_scroll: UniformListScrollHandle,
    picker_git_spec: String,
    picker_left_path: String,
    picker_right_path: String,
    /// Index into `picker_recent_commits` marking the first endpoint of an inclusive multi-commit selection.
    picker_range_anchor: Option<usize>,
}

impl Focusable for WorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl WorkspaceView {
    pub fn new(config: LaunchConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let initial_repo_root = config
            .initial_target
            .as_ref()
            .and_then(|t| t.repo_root())
            .cloned();
        let initial_picker_open = config.initial_target.is_none();

        let mut view = Self {
            focus_handle,
            theme: UiTheme::for_kind(config.theme),
            syntax_intensity: SyntaxIntensity::Muted,
            diff_options: config.diff_options,
            fold_enabled: config.fold_enabled,

            target: None,
            last_repo_root: initial_repo_root,
            source: None,
            snapshot: None,
            snapshot_gen: GenerationId::default(),
            file_diff_gen: GenerationId::default(),
            loading_snapshot: false,
            loading_file: false,
            error_banner: config.startup_error,
            watch_warning: None,
            _watcher: None,
            _watcher_task: None,

            selected_file_id: None,
            file_filter: String::new(),
            hide_reviewed: false,
            file_tree_mode: true,
            collapsed_dirs: HashSet::new(),
            review_state: ReviewState::new(),
            file_list_scroll: UniformListScrollHandle::new(),

            active_file: None,
            highlight_cancel: Arc::new(AtomicBool::new(false)),
            diff_scroll: UniformListScrollHandle::new(),
            smooth_scroll: SmoothScrollState::default(),
            smooth_hscroll: SmoothScrollState::default(),
            horizontal_offset_chars: 0,
            horizontal_scroll_pos: 0.0,

            image_viewport: ImageViewportState::default(),
            image_pane_size: Rc::new(Cell::new((600.0, 480.0))),
            image_drag_last: None,
            svg_source_mode: false,

            active_input: if initial_picker_open {
                ActiveInput::PickerLeftPath
            } else {
                ActiveInput::None
            },
            view_menu_open: false,
            help_open: false,
            search_open: false,
            search_query: String::new(),
            search_case_sensitive: false,
            commit_body_expanded: false,

            picker_open: initial_picker_open,
            picker_tab: if initial_picker_open {
                PickerTab::Files
            } else {
                PickerTab::Commits
            },
            picker_loading: false,
            picker_recent_commits: Vec::new(),
            picker_refs: Vec::new(),
            picker_commit_filter: String::new(),
            picker_ref_filter: String::new(),
            picker_ref_scope: RefFilterScope::All,
            picker_ref_active_slot: RefSlot::Base,
            picker_ref_base: None,
            picker_ref_target: None,
            picker_ref_semantics: RangeSemantics::TwoDot,
            picker_commits_scroll: UniformListScrollHandle::new(),
            picker_refs_scroll: UniformListScrollHandle::new(),
            picker_git_spec: String::new(),
            picker_left_path: String::new(),
            picker_right_path: String::new(),
            picker_range_anchor: None,
        };

        // Pre-warm syntect syntax/theme definitions off the UI thread at startup.
        cx.background_spawn(async {
            warm_syntax_assets();
        })
        .detach();

        if let Some(target) = config.initial_target {
            view.set_target(target, true, window, cx);
        }

        view
    }

    /// Switches to a new [`ComparisonTarget`], restarting the file watcher and triggering
    /// an async read-only snapshot load guarded by `snapshot_gen`.
    pub fn set_target(
        &mut self,
        target: ComparisonTarget,
        reset_review: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if reset_review {
            self.review_state.clear();
            self.collapsed_dirs.clear();
            self.selected_file_id = None;
            self.clear_active_file(cx);
            self.horizontal_offset_chars = 0;
            self.horizontal_scroll_pos = 0.0;
            self.image_viewport.reset_for_new_file();
            self.image_drag_last = None;
            self.svg_source_mode = false;
        }
        self.stop_smooth_scroll();
        self.commit_body_expanded = false;
        self.picker_open = false;
        self.view_menu_open = false;
        self.help_open = false;
        self.active_input = ActiveInput::None;
        self.error_banner = None;

        window.set_window_title(&format!("diffed — {}", target.short_title()));
        if let Some(repo_root) = target.repo_root() {
            self.last_repo_root = Some(repo_root.clone());
        }
        self.target = Some(target.clone());
        self.start_watcher(&target, cx);
        self.reload_snapshot(false, cx);
    }

    fn effective_repo_root(&self) -> Option<PathBuf> {
        self.target
            .as_ref()
            .and_then(|t| t.repo_root())
            .cloned()
            .or_else(|| self.last_repo_root.clone())
    }

    /// Synchronously applies a pre-built snapshot and source (used by headless GPUI tests).
    #[cfg(test)]
    pub fn load_target_blocking_for_test(
        &mut self,
        target: ComparisonTarget,
        cx: &mut Context<Self>,
    ) {
        let source: Arc<dyn DiffSource> = Arc::from(open_source_for_target(&target).unwrap());
        let snapshot = source.build_snapshot(&target).unwrap();
        if let Some(repo_root) = target.repo_root() {
            self.last_repo_root = Some(repo_root.clone());
        }
        self.target = Some(target);
        self.source = Some(source.clone());
        self.apply_snapshot(snapshot, false, cx);
        if let Some(entry) = self.selected_entry().cloned() {
            let mut opts = self.diff_options;
            opts.prefer_image_view = !self.svg_source_mode;
            let content = source.load_content(&entry);
            let svg_toggleable = is_svg_pair(
                Some(&entry.path),
                content.left.as_deref(),
                content.right.as_deref(),
            );
            let body = build_file_diff_body(&entry.path, &content, &opts);
            let decoded_image = match &body {
                FileDiffBody::Image(img) => Some(decode_image_diff(img, &cx.svg_renderer())),
                _ => None,
            };
            let highlighted = match &body {
                FileDiffBody::Text(td) => diffed_core::highlight_text_diff(
                    &entry.path,
                    td,
                    self.theme.kind,
                    &opts,
                ),
                _ => HighlightedDiff::default(),
            };
            self.apply_file_diff(entry, body, decoded_image, svg_toggleable, highlighted, cx);
        }
    }

    fn start_watcher(&mut self, target: &ComparisonTarget, cx: &mut Context<Self>) {
        let (watcher, rx) = DiffWatcher::start(target, Duration::from_millis(200));
        self.watch_warning = match &watcher.status {
            WatchStatus::Active => None,
            WatchStatus::Degraded(msg) => Some(msg.clone()),
        };
        self._watcher = Some(watcher);

        let bg = cx.background_executor().clone();
        let task = cx.spawn(async move |weak, cx| {
            let mut rx = rx;
            loop {
                let (rx_next, signal) = bg
                    .spawn(async move {
                        let sig = rx.recv_timeout(Duration::from_millis(400));
                        (rx, sig)
                    })
                    .await;
                rx = rx_next;
                match signal {
                    Ok(WatchSignal::ReloadNeeded) => {
                        let keep_going = weak
                            .update(cx, |this, cx| {
                                this.reload_snapshot(true, cx);
                            })
                            .is_ok();
                        if !keep_going {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if weak.upgrade().is_none() {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        self._watcher_task = Some(task);
    }

    /// Rebuilds the active [`DiffSnapshot`] on a background worker thread.
    fn reload_snapshot(&mut self, preserve_scroll: bool, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };

        self.snapshot_gen = self.snapshot_gen.next();
        let gen_id = self.snapshot_gen;
        self.loading_snapshot = true;
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_spawn(async move {
                    let source = open_source_for_target(&target)?;
                    let snapshot = source.build_snapshot(&target)?;
                    let source: Arc<dyn DiffSource> = Arc::from(source);
                    Ok::<_, diffed_core::TargetError>((source, snapshot))
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                // Core Invariant 7: Discard stale generation completions.
                if this.snapshot_gen != gen_id {
                    return;
                }
                this.loading_snapshot = false;
                match result {
                    Ok((source, snapshot)) => {
                        this.error_banner = None;
                        this.source = Some(source);
                        this.apply_snapshot(snapshot, preserve_scroll, cx);
                    }
                    Err(err) => {
                        this.error_banner = Some(err.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn apply_snapshot(
        &mut self,
        snapshot: DiffSnapshot,
        preserve_scroll: bool,
        cx: &mut Context<Self>,
    ) {
        // Core Invariant 5: Reconcile reviewed digests and clear stale reviewed marks (`FR-18`).
        self.review_state
            .reconcile(snapshot.entries.iter().map(|e| (&e.id, e.digest)));

        let prev_entry_digest = self
            .active_file
            .as_ref()
            .map(|af| (af.entry.id.clone(), af.entry.digest));

        // Preserve active file selection if it still exists in the refreshed snapshot (`FR-19`).
        let still_exists = self
            .selected_file_id
            .as_ref()
            .is_some_and(|id| snapshot.entries.iter().any(|e| &e.id == id));

        if !still_exists {
            self.selected_file_id = snapshot.entries.first().map(|e| e.id.clone());
            self.active_file = None;
        }

        self.snapshot = Some(snapshot);

        if !still_exists {
            self.scroll_selected_file_into_view();
        }

        // Reload active file diff if selection changed or its content digest changed.
        if let Some(entry) = self.selected_entry().cloned() {
            let unchanged = preserve_scroll
                && prev_entry_digest
                    .as_ref()
                    .is_some_and(|(id, dig)| id == &entry.id && *dig == entry.digest);
            if !unchanged {
                self.load_file_diff(entry, preserve_scroll, cx);
            }
        } else {
            self.clear_active_file(cx);
        }

        cx.notify();
    }

    fn load_file_diff(
        &mut self,
        entry: ChangedFileEntry,
        preserve_scroll: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.source.clone() else {
            return;
        };

        let anchor_row = if preserve_scroll {
            self.active_file.as_ref().map(|_| {
                let top = self.diff_scroll.0.borrow().base_handle.offset().y;
                ((-f32::from(top) / DIFF_ROW_HEIGHT).max(0.0)) as usize
            })
        } else {
            None
        };

        // Cancel any in-flight syntax highlighting job immediately.
        self.highlight_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.highlight_cancel = cancel.clone();

        self.file_diff_gen = self.file_diff_gen.next();
        let gen_id = self.file_diff_gen;
        self.loading_file = true;
        let mut opts = self.diff_options;
        opts.prefer_image_view = !self.svg_source_mode;
        let theme_kind = self.theme.kind;
        let svg_renderer = cx.svg_renderer();
        cx.notify();

        // Two-phase async loading:
        // Phase 1 computes aligned text diffs (~1-5 ms) or decodes images off-thread.
        // Phase 2 fills in syntax highlighting asynchronously without blocking display.
        cx.spawn(async move |weak, cx| {
            let (entry, body, decoded_image, svg_toggleable) = cx
                .background_spawn(async move {
                    let content = source.load_content(&entry);
                    let svg_toggleable = is_svg_pair(
                        Some(&entry.path),
                        content.left.as_deref(),
                        content.right.as_deref(),
                    );
                    let body = build_file_diff_body(&entry.path, &content, &opts);
                    let decoded_image = match &body {
                        FileDiffBody::Image(img) => Some(decode_image_diff(img, &svg_renderer)),
                        _ => None,
                    };
                    (entry, body, decoded_image, svg_toggleable)
                })
                .await;

            let text_for_hl = match &body {
                FileDiffBody::Text(td) => Some((entry.path.clone(), td.clone())),
                _ => None,
            };

            let committed = weak
                .update(cx, |this, cx| {
                    // Core Invariant 7: Discard stale file diff completions.
                    if this.file_diff_gen != gen_id {
                        return false;
                    }
                    this.loading_file = false;
                    this.apply_file_diff(
                        entry,
                        body,
                        decoded_image,
                        svg_toggleable,
                        HighlightedDiff::default(),
                        cx,
                    );
                    if let Some(row) = anchor_row {
                        this.diff_scroll.scroll_to_item(row, ScrollStrategy::Top);
                    } else {
                        this.diff_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    }
                    true
                })
                .unwrap_or(false);

            if !committed {
                return;
            }

            if let Some((path, td)) = text_for_hl {
                let highlighted = cx
                    .background_spawn(async move {
                        highlight_text_diff_cancellable(&path, &td, theme_kind, &opts, &cancel)
                    })
                    .await;

                if let Some(hl) = highlighted {
                    let _ = weak.update(cx, |this, cx| {
                        if this.file_diff_gen != gen_id {
                            return;
                        }
                        if let Some(af) = this.active_file.as_mut() {
                            af.highlighted = hl;
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn clear_active_file(&mut self, cx: &mut Context<Self>) {
        if let Some(prev) = self.active_file.take()
            && let Some(img) = prev.decoded_image
        {
            img.release_from_gpui(cx);
        }
    }

    fn apply_file_diff(
        &mut self,
        mut entry: ChangedFileEntry,
        body: FileDiffBody,
        decoded_image: Option<DecodedImagePair>,
        svg_toggleable: bool,
        highlighted: HighlightedDiff,
        cx: &mut Context<Self>,
    ) {
        self.clear_active_file(cx);
        self.image_drag_last = None;
        let (fold, max_line_chars) = match &body {
            FileDiffBody::Text(td) => {
                entry.stats = Some(td.stats);
                if let Some(snap) = self.snapshot.as_mut()
                    && let Some(e) = snap.entries.iter_mut().find(|e| e.id == entry.id)
                {
                    e.stats = Some(td.stats);
                }
                let max_chars = td
                    .rows
                    .iter()
                    .map(|r| {
                        let l = r.left.as_ref().map_or(0, |s| s.text.chars().count());
                        let rt = r.right.as_ref().map_or(0, |s| s.text.chars().count());
                        l.max(rt)
                    })
                    .max()
                    .unwrap_or(0);
                (
                    FoldProjection::from_diff(td, self.diff_options.context_lines, self.fold_enabled),
                    max_chars,
                )
            }
            _ => (FoldProjection::unfolded(0), 0),
        };

        let mut search = DiffSearchState {
            query: self.search_query.clone(),
            case_sensitive: self.search_case_sensitive,
            ..Default::default()
        };
        if let FileDiffBody::Text(td) = &body {
            search.recompute(td);
        }

        self.horizontal_offset_chars = self
            .horizontal_offset_chars
            .min(max_line_chars.saturating_sub(20));
        self.horizontal_scroll_pos = self.horizontal_offset_chars as f32;

        let initial_hunk = match &body {
            FileDiffBody::Text(td) if !td.hunks.is_empty() => Some(0),
            _ => None,
        };

        self.active_file = Some(ActiveFileState {
            entry,
            body,
            decoded_image,
            svg_toggleable,
            highlighted,
            fold,
            search,
            active_hunk_index: initial_hunk,
            max_line_chars,
            intraline_cache: RefCell::new(HashMap::new()),
            lazy_intraline_skipped_long_line: Cell::new(false),
        });
        cx.notify();
    }

    fn filtered_entries(&self) -> Vec<&ChangedFileEntry> {
        let Some(snap) = &self.snapshot else {
            return Vec::new();
        };
        let needle = self.file_filter.to_lowercase();
        snap.entries
            .iter()
            .filter(|e| {
                if self.hide_reviewed && self.review_state.status(&e.id) == FileReviewStatus::Reviewed {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                e.path.as_str().to_lowercase().contains(&needle)
                    || e.old_path
                        .as_ref()
                        .is_some_and(|old| old.as_str().to_lowercase().contains(&needle))
            })
            .collect()
    }

    /// Filtered entries ordered to match the active sidebar layout (directory-tree order in Tree
    /// mode, flat lexicographic path order in Flat mode).
    fn ordered_filtered_entries(&self) -> Vec<&ChangedFileEntry> {
        let filtered = self.filtered_entries();
        if !self.file_tree_mode {
            return filtered;
        }
        let order = tree_file_order(&filtered, &self.review_state);
        order.into_iter().map(|ix| filtered[ix]).collect()
    }

    fn selected_entry(&self) -> Option<&ChangedFileEntry> {
        let id = self.selected_file_id.as_ref()?;
        self.snapshot
            .as_ref()?
            .entries
            .iter()
            .find(|e| &e.id == id)
    }

    /// Expands any collapsed ancestor directories containing `id` so the selected file is visible.
    fn reveal_file_in_tree(&mut self, id: &FileIdentity) {
        if self.collapsed_dirs.is_empty() {
            return;
        }
        for prefix in ancestor_dir_prefixes(id.path.as_str()) {
            self.collapsed_dirs.remove(&prefix);
        }
    }

    /// Finds the next unreviewed (or changed-since-reviewed) file after `after_id` in the
    /// active sidebar display order, wrapping around to the top if needed.
    fn next_unreviewed_file_after(&self, after_id: &FileIdentity) -> Option<(usize, FileIdentity)> {
        let entries = self.ordered_filtered_entries();
        if entries.is_empty() {
            return None;
        }
        let start = entries
            .iter()
            .position(|e| &e.id == after_id)
            .map_or(0, |i| i + 1);

        for offset in 0..entries.len() {
            let ix = (start + offset) % entries.len();
            let entry = entries[ix];
            if &entry.id != after_id
                && self.review_state.status(&entry.id) != FileReviewStatus::Reviewed
            {
                return Some((ix, entry.id.clone()));
            }
        }
        None
    }

    /// Builds the exact `(filtered_entries, visible_rows)` rendered by the sidebar's `uniform_list`,
    /// guaranteeing navigation scroll indices always match the rendered row indices 1:1.
    fn build_sidebar_rows(&self) -> (Vec<&ChangedFileEntry>, Vec<FileTreeRow>) {
        let filtered_refs = self.filtered_entries();
        let force_expand = !self.file_filter.is_empty();
        let tree_rows = if self.file_tree_mode {
            build_file_tree(
                &filtered_refs,
                &self.review_state,
                &self.collapsed_dirs,
                force_expand,
            )
        } else {
            filtered_refs
                .iter()
                .enumerate()
                .map(|(entry_index, entry)| {
                    let label = match &entry.old_path {
                        Some(old) => format!("{} → {}", old.file_name(), entry.path),
                        None => entry.path.as_str().to_string(),
                    };
                    FileTreeRow::File {
                        entry_index,
                        label,
                        origin_hint: None,
                        depth: 0,
                    }
                })
                .collect()
        };
        (filtered_refs, tree_rows)
    }

    /// Returns the exact 0-based row index of `target_id` inside the sidebar's `uniform_list`
    /// (accounting for interleaved directory header rows in Tree mode, filtering, and hide-reviewed).
    fn sidebar_row_index_for_file(&self, target_id: &FileIdentity) -> Option<usize> {
        let (filtered_refs, tree_rows) = self.build_sidebar_rows();
        tree_rows.iter().position(|row| match row {
            FileTreeRow::File { entry_index, .. } => filtered_refs
                .get(*entry_index)
                .is_some_and(|e| &e.id == target_id),
            FileTreeRow::Dir { .. } => false,
        })
    }

    /// Scrolls the sidebar file list so the currently selected file is guaranteed to stay visible.
    fn scroll_selected_file_into_view(&self) {
        if let Some(id) = self.selected_file_id.as_ref()
            && let Some(row_ix) = self.sidebar_row_index_for_file(id)
        {
            self.file_list_scroll
                .scroll_to_item(row_ix, ScrollStrategy::Center);
        }
    }

    fn select_file(&mut self, id: FileIdentity, cx: &mut Context<Self>) {
        if self.selected_file_id.as_ref() == Some(&id) {
            return;
        }
        self.stop_smooth_scroll();
        self.reveal_file_in_tree(&id);
        self.selected_file_id = Some(id);
        self.horizontal_offset_chars = 0;
        self.horizontal_scroll_pos = 0.0;
        self.diff_options.force_large = false;
        self.svg_source_mode = false;
        self.image_viewport.reset_for_new_file();
        self.image_drag_last = None;
        if let Some(entry) = self.selected_entry().cloned() {
            self.load_file_diff(entry, false, cx);
        }
        cx.notify();
    }

    fn step_file(&mut self, delta: isize, cx: &mut Context<Self>) {
        let entries: Vec<FileIdentity> = self
            .ordered_filtered_entries()
            .into_iter()
            .map(|e| e.id.clone())
            .collect();
        if entries.is_empty() {
            return;
        }
        let cur = self
            .selected_file_id
            .as_ref()
            .and_then(|id| entries.iter().position(|e| e == id))
            .unwrap_or(0);
        let len = entries.len() as isize;
        let next = ((cur as isize + delta).rem_euclid(len)) as usize;
        self.select_file(entries[next].clone(), cx);
        self.scroll_selected_file_into_view();
        cx.notify();
    }

    fn jump_hunk(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(af) = self.active_file.as_mut() else {
            return;
        };
        let FileDiffBody::Text(td) = &af.body else {
            return;
        };
        if td.hunks.is_empty() {
            return;
        }
        let next_idx = match af.active_hunk_index {
            Some(i) => {
                let target = i as isize + delta;
                if target < 0 || target >= td.hunks.len() as isize {
                    return;
                }
                target as usize
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    td.hunks.len() - 1
                }
            }
        };
        self.smooth_scroll.stop();
        af.active_hunk_index = Some(next_idx);
        let start_row = td.hunks[next_idx].start_row;
        if let Some(disp) = af.fold.ensure_aligned_row_visible(start_row) {
            self.diff_scroll
                .scroll_to_item(disp.0, ScrollStrategy::Center);
        }
        cx.notify();
    }

    /// Focuses the hunk containing `aligned_row`, if any, when clicked by the user.
    fn focus_hunk_at_row(&mut self, aligned_row: AlignedRowIndex, cx: &mut Context<Self>) {
        let Some(af) = self.active_file.as_mut() else {
            return;
        };
        let FileDiffBody::Text(td) = &af.body else {
            return;
        };
        if let Some(hunk_idx) = hunk_index_for_row(&td.hunks, aligned_row)
            && af.active_hunk_index != Some(hunk_idx)
        {
            af.active_hunk_index = Some(hunk_idx);
            cx.notify();
        }
    }

    fn jump_hunk_edge(&mut self, first: bool, cx: &mut Context<Self>) {
        let Some(af) = self.active_file.as_mut() else {
            return;
        };
        let FileDiffBody::Text(td) = &af.body else {
            return;
        };
        if td.hunks.is_empty() {
            return;
        }
        self.smooth_scroll.stop();
        let idx = if first { 0 } else { td.hunks.len() - 1 };
        af.active_hunk_index = Some(idx);
        let start_row = td.hunks[idx].start_row;
        if let Some(disp) = af.fold.ensure_aligned_row_visible(start_row) {
            self.diff_scroll
                .scroll_to_item(disp.0, ScrollStrategy::Center);
        }
        cx.notify();
    }

    /// Toggles reviewed status on the active file. When transitioning to `Reviewed`,
    /// automatically advances to the next unreviewed file for smooth inbox-style review.
    fn toggle_active_file_reviewed(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        let next_status = self
            .review_state
            .toggle_reviewed(entry.id.clone(), entry.digest);

        if next_status == FileReviewStatus::Reviewed
            && let Some((_ix, next_id)) = self.next_unreviewed_file_after(&entry.id)
        {
            self.select_file(next_id, cx);
            self.scroll_selected_file_into_view();
            return;
        }
        cx.notify();
    }

    fn step_range_commit(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ComparisonTarget::GitRange {
            repo_root,
            base_spec,
            tip_spec,
            semantics,
            view,
        }) = self.target.clone()
        else {
            return;
        };
        let count = self
            .snapshot
            .as_ref()
            .and_then(|s| s.commit_context.as_ref())
            .map_or(0, |c| c.range_commits.len());
        if count == 0 {
            return;
        }
        let next_idx = match view {
            RangeViewMode::Combined => {
                if delta >= 0 {
                    0
                } else {
                    count - 1
                }
            }
            RangeViewMode::CommitStep(i) => {
                let target_idx = i as isize + delta;
                if target_idx < 0 || target_idx >= count as isize {
                    return;
                }
                target_idx as usize
            }
        };
        self.set_target(
            ComparisonTarget::GitRange {
                repo_root,
                base_spec,
                tip_spec,
                semantics,
                view: RangeViewMode::CommitStep(next_idx),
            },
            false,
            window,
            cx,
        );
    }

    fn set_range_view_mode(
        &mut self,
        mode: RangeViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ComparisonTarget::GitRange {
            repo_root,
            base_spec,
            tip_spec,
            semantics,
            view,
        }) = self.target.clone()
        else {
            return;
        };
        if view == mode {
            return;
        }
        self.set_target(
            ComparisonTarget::GitRange {
                repo_root,
                base_spec,
                tip_spec,
                semantics,
                view: mode,
            },
            false,
            window,
            cx,
        );
    }

    fn set_pending_scope(
        &mut self,
        scope: PendingScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo_root) = self.effective_repo_root() else {
            return;
        };
        let reset_review = !matches!(self.target, Some(ComparisonTarget::GitPending { .. }));
        let include_untracked = match &self.target {
            Some(ComparisonTarget::GitPending {
                include_untracked, ..
            }) => *include_untracked,
            _ => true,
        };
        self.set_target(
            ComparisonTarget::GitPending {
                repo_root,
                scope,
                include_untracked,
            },
            reset_review,
            window,
            cx,
        );
    }

    fn toggle_show_identical(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ComparisonTarget::DirPair {
            left,
            right,
            show_identical,
        }) = self.target.clone()
        else {
            return;
        };
        self.set_target(
            ComparisonTarget::DirPair {
                left,
                right,
                show_identical: !show_identical,
            },
            false,
            window,
            cx,
        );
    }

    fn toggle_fold(&mut self, cx: &mut Context<Self>) {
        self.fold_enabled = !self.fold_enabled;
        if let Some(af) = self.active_file.as_mut()
            && let FileDiffBody::Text(td) = &af.body
        {
            af.fold =
                FoldProjection::from_diff(td, self.diff_options.context_lines, self.fold_enabled);
        }
        cx.notify();
    }

    fn set_whitespace_mode(&mut self, mode: WhitespaceMode, cx: &mut Context<Self>) {
        if self.diff_options.whitespace == mode {
            return;
        }
        self.diff_options.whitespace = mode;
        if let Some(entry) = self.selected_entry().cloned() {
            self.load_file_diff(entry, true, cx);
        }
        cx.notify();
    }

    fn cycle_whitespace(&mut self, cx: &mut Context<Self>) {
        self.set_whitespace_mode(self.diff_options.whitespace.next(), cx);
    }

    fn set_theme(&mut self, kind: ThemeKind, cx: &mut Context<Self>) {
        if self.theme.kind == kind {
            return;
        }
        self.theme = UiTheme::for_kind(kind);
        if let Some(entry) = self.selected_entry().cloned() {
            self.load_file_diff(entry, true, cx);
        }
        cx.notify();
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let next = match self.theme.kind {
            ThemeKind::Dark => ThemeKind::Light,
            ThemeKind::Light => ThemeKind::Dark,
        };
        self.set_theme(next, cx);
    }

    fn cycle_syntax_intensity(&mut self, cx: &mut Context<Self>) {
        self.syntax_intensity = self.syntax_intensity.next();
        cx.notify();
    }

    fn toggle_hide_reviewed(&mut self, cx: &mut Context<Self>) {
        self.hide_reviewed = !self.hide_reviewed;
        self.scroll_selected_file_into_view();
        cx.notify();
    }

    fn toggle_file_tree(&mut self, cx: &mut Context<Self>) {
        self.file_tree_mode = !self.file_tree_mode;
        self.scroll_selected_file_into_view();
        cx.notify();
    }

    fn toggle_help(&mut self, cx: &mut Context<Self>) {
        self.stop_smooth_scroll();
        self.view_menu_open = false;
        self.picker_open = false;
        self.help_open = !self.help_open;
        if self.help_open {
            self.active_input = ActiveInput::None;
        }
        cx.notify();
    }

    fn open_search(&mut self, cx: &mut Context<Self>) {
        self.stop_smooth_scroll();
        self.view_menu_open = false;
        self.help_open = false;
        self.picker_open = false;
        self.search_open = true;
        self.active_input = ActiveInput::SearchQuery;
        cx.notify();
    }

    fn stop_smooth_scroll(&mut self) {
        self.smooth_scroll.stop();
        self.smooth_hscroll.stop();
    }

    fn diff_scroll_pos_and_max(&self) -> (f32, f32) {
        let state = self.diff_scroll.0.borrow();
        let base = &state.base_handle;
        let cur = (-f32::from(base.offset().y)).max(0.0);
        let max = f32::from(base.max_offset().y).max(0.0);
        (cur, max)
    }

    fn set_diff_scroll_pos(&self, pos: f32) {
        let state = self.diff_scroll.0.borrow();
        let base = &state.base_handle;
        let current_x = base.offset().x;
        let max_y = f32::from(base.max_offset().y).max(0.0);
        base.set_offset(point(current_x, px(-pos.clamp(0.0, max_y))));
    }

    fn max_horizontal_offset_chars(&self) -> usize {
        self.active_file
            .as_ref()
            .map_or(0, |af| af.max_line_chars.saturating_sub(24))
    }

    fn press_smooth_scroll(
        &mut self,
        dir: ScrollDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_viewing_image() {
            let (left_dims, right_dims) = self.active_image_dims();
            let pane_size = self.image_pane_size.get();
            self.image_viewport.pan_by(
                (0.0, -dir.sign() * 84.0),
                left_dims,
                right_dims,
                pane_size,
                IMAGE_PANE_PADDING,
            );
            cx.notify();
            return;
        }
        let (cur_pos, max_pos) = self.diff_scroll_pos_and_max();
        self.smooth_scroll
            .press_hold_key(dir, cur_pos, max_pos, VERTICAL_SCROLL_CFG, true);
        self.schedule_smooth_scroll_frame(window, cx);
    }

    fn release_smooth_scroll(
        &mut self,
        dir: ScrollDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.smooth_scroll.held_down && !self.smooth_scroll.held_up {
            return;
        }
        let (cur_pos, max_pos) = self.diff_scroll_pos_and_max();
        self.smooth_scroll
            .release_hold_key(dir, cur_pos, max_pos, VERTICAL_SCROLL_CFG, true);
        if self.smooth_scroll.is_animating() || self.smooth_hscroll.is_animating() {
            self.schedule_smooth_scroll_frame(window, cx);
        }
    }

    fn press_smooth_hscroll(
        &mut self,
        dir: ScrollDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_viewing_image() {
            let (left_dims, right_dims) = self.active_image_dims();
            let pane_size = self.image_pane_size.get();
            self.image_viewport.pan_by(
                (-dir.sign() * 84.0, 0.0),
                left_dims,
                right_dims,
                pane_size,
                IMAGE_PANE_PADDING,
            );
            cx.notify();
            return;
        }
        let max_pos = self.max_horizontal_offset_chars() as f32;
        if max_pos <= 0.0 {
            return;
        }
        let cur_pos = self.horizontal_scroll_pos.clamp(0.0, max_pos);
        self.smooth_hscroll
            .press_hold_key(dir, cur_pos, max_pos, HORIZONTAL_SCROLL_CFG, true);
        self.schedule_smooth_scroll_frame(window, cx);
    }

    fn release_smooth_hscroll(
        &mut self,
        dir: ScrollDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.smooth_hscroll.held_down && !self.smooth_hscroll.held_up {
            return;
        }
        let max_pos = self.max_horizontal_offset_chars() as f32;
        let cur_pos = self.horizontal_scroll_pos.clamp(0.0, max_pos);
        self.smooth_hscroll
            .release_hold_key(dir, cur_pos, max_pos, HORIZONTAL_SCROLL_CFG, true);
        if self.smooth_scroll.is_animating() || self.smooth_hscroll.is_animating() {
            self.schedule_smooth_scroll_frame(window, cx);
        }
    }

    fn trigger_smooth_half_page(
        &mut self,
        dir: ScrollDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_viewing_image() {
            let (left_dims, right_dims) = self.active_image_dims();
            let pane_size = self.image_pane_size.get();
            self.image_viewport.pan_by(
                (0.0, -dir.sign() * (pane_size.1 * 0.45).max(160.0)),
                left_dims,
                right_dims,
                pane_size,
                IMAGE_PANE_PADDING,
            );
            cx.notify();
            return;
        }
        let half_px = {
            let state = self.diff_scroll.0.borrow();
            let h = f32::from(state.base_handle.bounds().size.height);
            if h > DIFF_ROW_HEIGHT * 4.0 {
                ((h / DIFF_ROW_HEIGHT) * 0.5).round().max(6.0) * DIFF_ROW_HEIGHT
            } else {
                15.0 * DIFF_ROW_HEIGHT
            }
        };
        let (cur_pos, max_pos) = self.diff_scroll_pos_and_max();
        self.smooth_scroll.trigger_step(
            dir,
            half_px,
            SMOOTH_HALF_PAGE_DURATION_SECS,
            cur_pos,
            max_pos,
            VERTICAL_SCROLL_CFG.unit_step,
            true,
        );
        self.schedule_smooth_scroll_frame(window, cx);
    }

    fn schedule_smooth_scroll_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let any_active = self.smooth_scroll.is_animating() || self.smooth_hscroll.is_animating();
        if self.smooth_scroll.frame_scheduled || !any_active {
            return;
        }
        self.smooth_scroll.frame_scheduled = true;
        self.smooth_scroll.last_frame.get_or_insert_with(Instant::now);
        cx.on_next_frame(window, |this, window, cx| {
            this.tick_smooth_scroll(window, cx);
        });
    }

    fn tick_smooth_scroll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.smooth_scroll.frame_scheduled = false;

        // Safety guard: never keep scrolling if the window lost focus or an overlay/input opened.
        if !window.is_window_active()
            || self.picker_open
            || self.help_open
            || self.view_menu_open
            || self.active_input != ActiveInput::None
            || self.is_viewing_image()
        {
            self.stop_smooth_scroll();
            return;
        }

        let now = Instant::now();
        let dt = self
            .smooth_scroll
            .last_frame
            .replace(now)
            .map_or(1.0 / 60.0, |prev| {
                now.saturating_duration_since(prev).as_secs_f32()
            });

        let mut changed = false;

        if self.smooth_scroll.is_animating() {
            let (cur_pos, max_pos) = self.diff_scroll_pos_and_max();
            let next_pos = self
                .smooth_scroll
                .step(dt, cur_pos, max_pos, VERTICAL_SCROLL_CFG);
            if (next_pos - cur_pos).abs() > 0.01 {
                self.set_diff_scroll_pos(next_pos);
                changed = true;
            }
        }

        if self.smooth_hscroll.is_animating() {
            let max_h = self.max_horizontal_offset_chars() as f32;
            let cur_h = self.horizontal_scroll_pos.clamp(0.0, max_h);
            let next_h = self
                .smooth_hscroll
                .step(dt, cur_h, max_h, HORIZONTAL_SCROLL_CFG);
            self.horizontal_scroll_pos = next_h;
            let next_cols = next_h.round().clamp(0.0, max_h) as usize;
            if next_cols != self.horizontal_offset_chars {
                self.horizontal_offset_chars = next_cols;
                changed = true;
            }
        }

        if changed {
            cx.notify();
        }

        if self.smooth_scroll.is_animating() || self.smooth_hscroll.is_animating() {
            self.schedule_smooth_scroll_frame(window, cx);
        } else {
            self.smooth_scroll.last_frame = None;
        }
    }

    fn pan_horizontal(&mut self, delta_chars: isize, cx: &mut Context<Self>) {
        let max_offset = self.max_horizontal_offset_chars();
        let next = (self.horizontal_offset_chars as isize + delta_chars)
            .clamp(0, max_offset as isize) as usize;
        self.horizontal_scroll_pos = next as f32;
        if next != self.horizontal_offset_chars {
            self.horizontal_offset_chars = next;
            cx.notify();
        }
    }

    fn handle_diff_scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        if self.smooth_scroll.is_animating() || self.smooth_hscroll.is_animating() {
            self.stop_smooth_scroll();
        }
        let (dx, dy) = match event.delta {
            ScrollDelta::Pixels(p) => (f32::from(p.x) / 8.0, f32::from(p.y) / 8.0),
            ScrollDelta::Lines(p) => (p.x * 4.0, p.y * 4.0),
        };

        // Trackpad horizontal scroll or Shift + mouse wheel pans both panes horizontally.
        if event.modifiers.shift && dy.abs() > 0.01 {
            let delta = (-dy).round() as isize;
            if delta != 0 {
                self.pan_horizontal(delta, cx);
                cx.stop_propagation();
            }
        } else if dx.abs() > dy.abs() && dx.abs() > 0.01 {
            let delta = (-dx).round() as isize;
            if delta != 0 {
                self.pan_horizontal(delta, cx);
                cx.stop_propagation();
            }
        }
    }

    /// Updates the in-diff search query and scrolls to the first match (auto-expanding folds).
    pub fn set_search_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.search_query = query;
        self.recompute_search(true, cx);
    }

    fn recompute_search(&mut self, jump_to_active: bool, cx: &mut Context<Self>) {
        let Some(af) = self.active_file.as_mut() else {
            return;
        };
        af.search.query = self.search_query.clone();
        af.search.case_sensitive = self.search_case_sensitive;
        if let FileDiffBody::Text(td) = &af.body {
            af.search.recompute(td);
        }
        if jump_to_active
            && let Some(m) = af.search.active_match().cloned()
            && let Some(disp) = af.fold.ensure_aligned_row_visible(m.aligned_row)
        {
            self.diff_scroll
                .scroll_to_item(disp.0, ScrollStrategy::Center);
        }
        cx.notify();
    }

    fn step_search(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(af) = self.active_file.as_mut() else {
            return;
        };
        let matched = if forward {
            af.search.next_match().cloned()
        } else {
            af.search.prev_match().cloned()
        };
        if let Some(m) = matched
            && let Some(disp) = af.fold.ensure_aligned_row_visible(m.aligned_row)
        {
            self.diff_scroll
                .scroll_to_item(disp.0, ScrollStrategy::Center);
        }
        cx.notify();
    }

    fn open_target_picker(&mut self, cx: &mut Context<Self>) {
        self.stop_smooth_scroll();
        self.view_menu_open = false;
        self.help_open = false;
        self.picker_open = true;
        self.picker_range_anchor = None;
        self.picker_commit_filter.clear();
        self.picker_ref_filter.clear();
        self.picker_ref_active_slot = RefSlot::Base;

        // Pre-populate file/dir paths when viewing a 2-way filesystem target.
        match &self.target {
            Some(ComparisonTarget::FilePair { left, right })
            | Some(ComparisonTarget::DirPair { left, right, .. }) => {
                self.picker_left_path = left.display().to_string();
                self.picker_right_path = right.display().to_string();
            }
            _ => {}
        }

        let repo_root = self.effective_repo_root();
        let has_repo = repo_root.is_some();

        // Pick the most relevant initial tab for the currently active target.
        let initial_tab = if !has_repo {
            PickerTab::Files
        } else {
            match &self.target {
                Some(ComparisonTarget::FilePair { .. } | ComparisonTarget::DirPair { .. }) => {
                    PickerTab::Files
                }
                Some(ComparisonTarget::GitRange { base_spec, .. })
                    if !base_spec.ends_with('^') =>
                {
                    PickerTab::Refs
                }
                _ => PickerTab::Commits,
            }
        };
        self.select_picker_tab(initial_tab, cx);

        if let Some(repo_root) = repo_root {
            self.picker_loading = true;
            let active_range = match &self.target {
                Some(ComparisonTarget::GitRange {
                    base_spec,
                    tip_spec,
                    semantics,
                    ..
                }) if !base_spec.ends_with('^') => {
                    Some((base_spec.clone(), tip_spec.clone(), *semantics))
                }
                _ => None,
            };

            cx.spawn(async move |weak, cx| {
                let (commits, refs) = cx
                    .background_spawn(async move {
                        match GitDiffSource::open(&repo_root) {
                            Ok(src) => {
                                let commits = src.list_recent_commits(150).unwrap_or_default();
                                let refs = src.list_refs().unwrap_or_default();
                                (commits, refs)
                            }
                            Err(_) => (Vec::new(), Vec::new()),
                        }
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    this.picker_recent_commits = commits;
                    this.picker_refs = refs;
                    this.picker_loading = false;

                    // Pre-populate Refs tab slots from the active GitRange if matching, else default Target to HEAD.
                    if let Some((base_spec, tip_spec, semantics)) = active_range {
                        this.picker_ref_base = find_ref_matching_spec(&this.picker_refs, &base_spec);
                        this.picker_ref_target = find_ref_matching_spec(&this.picker_refs, &tip_spec)
                            .or_else(|| {
                                this.picker_refs
                                    .iter()
                                    .find(|r| r.kind == GitRefKind::Head)
                                    .cloned()
                            });
                        this.picker_ref_semantics = semantics;
                    } else {
                        // Refresh any previously selected Base/Target if still present; default Target to HEAD.
                        if let Some(prev_base) = this.picker_ref_base.as_ref() {
                            this.picker_ref_base = this
                                .picker_refs
                                .iter()
                                .find(|r| r.full_name == prev_base.full_name)
                                .cloned();
                        }
                        this.picker_ref_target = this
                            .picker_ref_target
                            .as_ref()
                            .and_then(|prev| {
                                this.picker_refs
                                    .iter()
                                    .find(|r| r.full_name == prev.full_name)
                                    .cloned()
                            })
                            .or_else(|| {
                                this.picker_refs
                                    .iter()
                                    .find(|r| r.kind == GitRefKind::Head)
                                    .cloned()
                            });
                        this.picker_ref_semantics = RangeSemantics::TwoDot;
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn select_picker_tab(&mut self, tab: PickerTab, cx: &mut Context<Self>) {
        if tab != PickerTab::Files && self.effective_repo_root().is_none() {
            return;
        }
        self.picker_tab = tab;
        self.picker_range_anchor = None;
        self.active_input = match tab {
            PickerTab::Commits => ActiveInput::PickerCommitFilter,
            PickerTab::Refs => ActiveInput::PickerRefFilter,
            PickerTab::Files => ActiveInput::PickerLeftPath,
        };
        cx.notify();
    }

    fn select_picker_ref(&mut self, ref_info: GitRefInfo, cx: &mut Context<Self>) {
        match self.picker_ref_active_slot {
            RefSlot::Base => {
                self.picker_ref_base = Some(ref_info);
                // Advance focus to Target so selecting a second ref (e.g. v1.0 -> v2.0) takes one click,
                // while Target already defaults to HEAD so `Compare` is also immediately ready for v1.0..HEAD.
                self.picker_ref_active_slot = RefSlot::Target;
            }
            RefSlot::Target => {
                self.picker_ref_target = Some(ref_info);
            }
        }
        cx.notify();
    }

    fn swap_picker_refs(&mut self, cx: &mut Context<Self>) {
        std::mem::swap(&mut self.picker_ref_base, &mut self.picker_ref_target);
        cx.notify();
    }

    fn can_submit_picker_refs(&self) -> bool {
        match (&self.picker_ref_base, &self.picker_ref_target) {
            (Some(base), Some(target)) => base.full_name != target.full_name,
            _ => false,
        }
    }

    fn submit_picker_refs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo_root) = self.effective_repo_root() else {
            return;
        };
        let (Some(base), Some(target)) = (&self.picker_ref_base, &self.picker_ref_target) else {
            return;
        };
        if base.full_name == target.full_name {
            return;
        }
        let base_spec = disambiguated_ref_spec(base, &self.picker_refs);
        let tip_spec = disambiguated_ref_spec(target, &self.picker_refs);
        self.set_target(
            ComparisonTarget::GitRange {
                repo_root,
                base_spec,
                tip_spec,
                semantics: self.picker_ref_semantics,
                view: RangeViewMode::Combined,
            },
            true,
            window,
            cx,
        );
    }

    fn submit_picker_git_spec(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let spec = self.picker_git_spec.trim().to_string();
        if spec.is_empty() {
            return;
        }
        let repo_root = self.effective_repo_root().or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| GitDiffSource::discover_repo_root(&cwd))
        });
        let Some(repo_root) = repo_root else {
            self.error_banner = Some("No Git repository open for revision lookup".to_string());
            cx.notify();
            return;
        };
        let target = parse_git_spec_target(repo_root, &spec);
        self.set_target(target, true, window, cx);
    }

    fn swap_picker_paths(&mut self, cx: &mut Context<Self>) {
        std::mem::swap(&mut self.picker_left_path, &mut self.picker_right_path);
        cx.notify();
    }

    fn submit_picker_paths(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let l = PathBuf::from(self.picker_left_path.trim());
        let r = PathBuf::from(self.picker_right_path.trim());
        if self.picker_left_path.trim().is_empty() || self.picker_right_path.trim().is_empty() {
            return;
        }
        let target = if l.is_dir() && r.is_dir() {
            ComparisonTarget::DirPair {
                left: l,
                right: r,
                show_identical: false,
            }
        } else {
            ComparisonTarget::FilePair { left: l, right: r }
        };
        self.set_target(target, true, window, cx);
    }

    fn is_viewing_image(&self) -> bool {
        self.active_file
            .as_ref()
            .is_some_and(|af| matches!(af.body, FileDiffBody::Image(_)))
    }

    fn active_image_dims(&self) -> (Option<ImageDimensions>, Option<ImageDimensions>) {
        let Some(af) = &self.active_file else {
            return (None, None);
        };
        if let Some(decoded) = &af.decoded_image {
            return (decoded.left_dimensions(), decoded.right_dimensions());
        }
        if let FileDiffBody::Image(img) = &af.body {
            return (img.left.dimensions(), img.right.dimensions());
        }
        (None, None)
    }

    fn active_image_effective_scale(&self) -> f32 {
        let (left_dims, right_dims) = self.active_image_dims();
        let (pane_w, pane_h) = self.image_pane_size.get();
        self.image_viewport
            .effective_scale(left_dims, right_dims, pane_w, pane_h, IMAGE_PANE_PADDING)
    }

    fn clamp_image_pan(&mut self) {
        let (left_dims, right_dims) = self.active_image_dims();
        let (pane_w, pane_h) = self.image_pane_size.get();
        let (cx, cy) = self.image_viewport.clamped_pan(
            left_dims,
            right_dims,
            pane_w,
            pane_h,
            IMAGE_PANE_PADDING,
        );
        self.image_viewport.pan_x = cx;
        self.image_viewport.pan_y = cy;
    }

    fn image_zoom_in(&mut self, cx: &mut Context<Self>) {
        let cur = self.active_image_effective_scale();
        self.image_viewport.zoom_in(cur);
        self.clamp_image_pan();
        cx.notify();
    }

    fn image_zoom_out(&mut self, cx: &mut Context<Self>) {
        let cur = self.active_image_effective_scale();
        self.image_viewport.zoom_out(cur);
        self.clamp_image_pan();
        cx.notify();
    }

    fn image_zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        let cur = self.active_image_effective_scale();
        self.image_viewport.zoom_by(factor, cur);
        self.clamp_image_pan();
        cx.notify();
    }

    fn image_set_fit(&mut self, cx: &mut Context<Self>) {
        self.image_viewport.set_fit();
        cx.notify();
    }

    fn image_set_actual_size(&mut self, cx: &mut Context<Self>) {
        self.image_viewport.set_actual_size();
        self.clamp_image_pan();
        cx.notify();
    }

    fn image_toggle_fit_or_actual(&mut self, cx: &mut Context<Self>) {
        self.image_viewport.toggle_fit_or_actual();
        self.clamp_image_pan();
        cx.notify();
    }

    fn image_set_backdrop(&mut self, backdrop: ImageBackdrop, cx: &mut Context<Self>) {
        if self.image_viewport.backdrop != backdrop {
            self.image_viewport.backdrop = backdrop;
            cx.notify();
        }
    }

    fn image_cycle_backdrop(&mut self, cx: &mut Context<Self>) {
        self.image_viewport.cycle_backdrop();
        cx.notify();
    }

    fn set_svg_source_mode(&mut self, source_mode: bool, cx: &mut Context<Self>) {
        let can_toggle = self.active_file.as_ref().is_some_and(|af| af.svg_toggleable);
        if !can_toggle || self.svg_source_mode == source_mode {
            return;
        }
        self.svg_source_mode = source_mode;
        if let Some(entry) = self.selected_entry().cloned() {
            self.load_file_diff(entry, false, cx);
        }
        cx.notify();
    }

    fn toggle_svg_view_mode(&mut self, cx: &mut Context<Self>) {
        self.set_svg_source_mode(!self.svg_source_mode, cx);
    }

    fn handle_image_scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let (dx, dy) = match event.delta {
            ScrollDelta::Lines(delta) => (delta.x * 28.0, delta.y * 28.0),
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
        };

        if event.modifiers.control || event.modifiers.platform {
            if dy.abs() > 0.01 {
                let steps = (dy / 48.0).clamp(-3.0, 3.0);
                let factor = 1.25f32.powf(steps);
                self.image_zoom_by(factor, cx);
                cx.stop_propagation();
            }
            return;
        }

        if dx.abs() > 0.01 || dy.abs() > 0.01 {
            let (left_dims, right_dims) = self.active_image_dims();
            let pane_size = self.image_pane_size.get();
            self.image_viewport.pan_by(
                (dx, dy),
                left_dims,
                right_dims,
                pane_size,
                IMAGE_PANE_PADDING,
            );
            cx.notify();
            cx.stop_propagation();
        }
    }

    fn handle_image_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if event.click_count >= 2 {
            self.image_drag_last = None;
            self.image_toggle_fit_or_actual(cx);
            cx.stop_propagation();
            return;
        }
        self.image_drag_last = Some((f32::from(event.position.x), f32::from(event.position.y)));
        cx.stop_propagation();
    }

    fn handle_image_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some((prev_x, prev_y)) = self.image_drag_last else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.image_drag_last = None;
            return;
        }
        let cur_x = f32::from(event.position.x);
        let cur_y = f32::from(event.position.y);
        let dx = cur_x - prev_x;
        let dy = cur_y - prev_y;
        self.image_drag_last = Some((cur_x, cur_y));

        if dx.abs() > 0.01 || dy.abs() > 0.01 {
            let (left_dims, right_dims) = self.active_image_dims();
            let pane_size = self.image_pane_size.get();
            self.image_viewport.pan_by(
                (dx, dy),
                left_dims,
                right_dims,
                pane_size,
                IMAGE_PANE_PADDING,
            );
            cx.notify();
        }
    }

    fn handle_image_mouse_up(&mut self, _event: &MouseUpEvent, _cx: &mut Context<Self>) {
        self.image_drag_last = None;
    }

    fn handle_key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "down" => self.release_smooth_scroll(ScrollDirection::Down, window, cx),
            "up" => self.release_smooth_scroll(ScrollDirection::Up, window, cx),
            "right" => self.release_smooth_hscroll(ScrollDirection::Down, window, cx),
            "left" => self.release_smooth_hscroll(ScrollDirection::Up, window, cx),
            _ => {}
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_input == ActiveInput::None {
            let key = event.keystroke.key.as_str();
            let key_char = event.keystroke.key_char.as_deref();
            let has_alt = event.keystroke.modifiers.alt;
            let has_cmd_or_ctrl =
                event.keystroke.modifiers.control || event.keystroke.modifiers.platform;
            let is_question = !has_alt && !has_cmd_or_ctrl && (key_char == Some("?") || key == "?");

            if self.picker_open {
                return;
            }
            if self.help_open {
                if is_question {
                    self.help_open = false;
                    cx.notify();
                    cx.stop_propagation();
                }
                return;
            }
            if self.view_menu_open {
                if is_question {
                    self.toggle_help(cx);
                    cx.stop_propagation();
                }
                return;
            }

            if is_question {
                self.toggle_help(cx);
                cx.stop_propagation();
                return;
            }

            if !has_alt && !has_cmd_or_ctrl {
                match key_char.or(Some(key)) {
                    Some("/") => {
                        self.open_search(cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some(">") => {
                        self.step_range_commit(1, window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some("<") => {
                        self.step_range_commit(-1, window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some("g") => {
                        self.jump_hunk_edge(true, cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some("G") => {
                        self.jump_hunk_edge(false, cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some("R") => {
                        self.toggle_hide_reviewed(cx);
                        cx.stop_propagation();
                        return;
                    }
                    _ => {}
                }

                if !event.keystroke.modifiers.shift {
                    match key {
                        "down" => {
                            if !event.is_held {
                                self.press_smooth_scroll(ScrollDirection::Down, window, cx);
                            }
                            cx.stop_propagation();
                            return;
                        }
                        "up" => {
                            if !event.is_held {
                                self.press_smooth_scroll(ScrollDirection::Up, window, cx);
                            }
                            cx.stop_propagation();
                            return;
                        }
                        "right" => {
                            if !event.is_held {
                                self.press_smooth_hscroll(ScrollDirection::Down, window, cx);
                            }
                            cx.stop_propagation();
                            return;
                        }
                        "left" => {
                            if !event.is_held {
                                self.press_smooth_hscroll(ScrollDirection::Up, window, cx);
                            }
                            cx.stop_propagation();
                            return;
                        }
                        "pagedown" => {
                            self.trigger_smooth_half_page(ScrollDirection::Down, window, cx);
                            cx.stop_propagation();
                            return;
                        }
                        "pageup" => {
                            self.trigger_smooth_half_page(ScrollDirection::Up, window, cx);
                            cx.stop_propagation();
                            return;
                        }
                        _ => {}
                    }
                }
            }

            if self.is_viewing_image() && !has_alt {
                match key_char.or(Some(key)) {
                    Some("+") | Some("=") => {
                        self.image_zoom_in(cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some("-") => {
                        self.image_zoom_out(cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some("0") => {
                        self.image_set_fit(cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some("1") if !has_cmd_or_ctrl => {
                        self.image_set_actual_size(cx);
                        cx.stop_propagation();
                        return;
                    }
                    Some("b") if !has_cmd_or_ctrl => {
                        self.image_cycle_backdrop(cx);
                        cx.stop_propagation();
                        return;
                    }
                    _ => {}
                }
            }

            if (key_char == Some("v") || key == "v")
                && !has_alt
                && !has_cmd_or_ctrl
                && self.active_file.as_ref().is_some_and(|af| af.svg_toggleable)
            {
                self.toggle_svg_view_mode(cx);
                cx.stop_propagation();
                return;
            }

            match key {
                "right" if event.keystroke.modifiers.shift => {
                    self.pan_horizontal(8, cx);
                    cx.stop_propagation();
                }
                "left" if event.keystroke.modifiers.shift => {
                    self.pan_horizontal(-8, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        let key = event.keystroke.key.as_str();
        let has_cmd_or_ctrl = event.keystroke.modifiers.control || event.keystroke.modifiers.platform;
        if has_cmd_or_ctrl && !event.keystroke.modifiers.alt && key == "v" {
            if let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let cleaned = pasted.lines().next().unwrap_or("").trim();
                if !cleaned.is_empty() {
                    let target_str = match self.active_input {
                        ActiveInput::FileFilter => &mut self.file_filter,
                        ActiveInput::SearchQuery => &mut self.search_query,
                        ActiveInput::PickerCommitFilter => &mut self.picker_commit_filter,
                        ActiveInput::PickerRefFilter => &mut self.picker_ref_filter,
                        ActiveInput::PickerGitSpec => &mut self.picker_git_spec,
                        ActiveInput::PickerLeftPath => &mut self.picker_left_path,
                        ActiveInput::PickerRightPath => &mut self.picker_right_path,
                        ActiveInput::None => return,
                    };
                    target_str.push_str(cleaned);
                    if self.active_input == ActiveInput::SearchQuery {
                        self.recompute_search(true, cx);
                    }
                    cx.notify();
                }
            }
            cx.stop_propagation();
            return;
        }

        if event.keystroke.modifiers.control
            || event.keystroke.modifiers.platform
            || event.keystroke.modifiers.alt
        {
            return;
        }

        match key {
            "escape" => {
                if self.picker_open {
                    self.picker_open = false;
                }
                self.active_input = ActiveInput::None;
                cx.notify();
                cx.stop_propagation();
            }
            "tab" => {
                match self.active_input {
                    ActiveInput::PickerLeftPath => {
                        self.active_input = ActiveInput::PickerRightPath;
                        cx.notify();
                        cx.stop_propagation();
                    }
                    ActiveInput::PickerRightPath => {
                        self.active_input = ActiveInput::PickerLeftPath;
                        cx.notify();
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }
            "enter" => {
                match self.active_input {
                    ActiveInput::SearchQuery => {
                        self.step_search(!event.keystroke.modifiers.shift, cx);
                    }
                    ActiveInput::PickerCommitFilter => {
                        let badges = commit_ref_badges_map(&self.picker_refs);
                        let matched = filter_picker_commits(
                            &self.picker_recent_commits,
                            &badges,
                            &self.picker_commit_filter,
                        );
                        if matched.len() == 1
                            && let Some(repo_root) = self.effective_repo_root()
                            && let Some(c) = self.picker_recent_commits.get(matched[0])
                        {
                            let rev_spec = c.id.clone();
                            self.set_target(
                                ComparisonTarget::GitCommit {
                                    repo_root,
                                    rev_spec,
                                },
                                true,
                                window,
                                cx,
                            );
                        }
                    }
                    ActiveInput::PickerRefFilter => {
                        if self.can_submit_picker_refs() {
                            self.submit_picker_refs(window, cx);
                        }
                    }
                    ActiveInput::PickerGitSpec => {
                        self.submit_picker_git_spec(window, cx);
                    }
                    ActiveInput::PickerLeftPath | ActiveInput::PickerRightPath => {
                        self.submit_picker_paths(window, cx);
                    }
                    ActiveInput::FileFilter | ActiveInput::None => {
                        self.active_input = ActiveInput::None;
                    }
                }
                cx.notify();
                cx.stop_propagation();
            }
            "backspace" => {
                let target_str = match self.active_input {
                    ActiveInput::FileFilter => &mut self.file_filter,
                    ActiveInput::SearchQuery => &mut self.search_query,
                    ActiveInput::PickerCommitFilter => &mut self.picker_commit_filter,
                    ActiveInput::PickerRefFilter => &mut self.picker_ref_filter,
                    ActiveInput::PickerGitSpec => &mut self.picker_git_spec,
                    ActiveInput::PickerLeftPath => &mut self.picker_left_path,
                    ActiveInput::PickerRightPath => &mut self.picker_right_path,
                    ActiveInput::None => return,
                };
                target_str.pop();
                if self.active_input == ActiveInput::SearchQuery {
                    self.recompute_search(true, cx);
                }
                cx.notify();
                cx.stop_propagation();
            }
            _ => {
                if let Some(ch) = &event.keystroke.key_char {
                    let target_str = match self.active_input {
                        ActiveInput::FileFilter => &mut self.file_filter,
                        ActiveInput::SearchQuery => &mut self.search_query,
                        ActiveInput::PickerCommitFilter => &mut self.picker_commit_filter,
                        ActiveInput::PickerRefFilter => &mut self.picker_ref_filter,
                        ActiveInput::PickerGitSpec => &mut self.picker_git_spec,
                        ActiveInput::PickerLeftPath => &mut self.picker_left_path,
                        ActiveInput::PickerRightPath => &mut self.picker_right_path,
                        ActiveInput::None => return,
                    };
                    target_str.push_str(ch);
                    if self.active_input == ActiveInput::SearchQuery {
                        self.recompute_search(true, cx);
                    }
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }
    }

    // ---- Rendering helpers ----

    /// Single unified 38 px header bar combining brand wordmark, Wayland CSD drag area,
    /// review progress, Find, `View ▾` menu, and Wayland CSD window controls.
    fn render_unified_header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;

        let progress = self
            .snapshot
            .as_ref()
            .map(|s| self.review_state.progress(s.entries.iter().map(|e| &e.id)))
            .unwrap_or_default();
        let show_progress = progress.total > 0
            && !self
                .target
                .as_ref()
                .is_some_and(|tgt| tgt.is_single_file());
        let all_done = progress.total > 0 && progress.reviewed == progress.total;

        let has_non_default_view = self.diff_options.whitespace != WhitespaceMode::Exact
            || !self.fold_enabled
            || self.syntax_intensity != SyntaxIntensity::Muted;

        div()
            .w_full()
            .h(px(38.0))
            .pl(px(12.0))
            .flex()
            .flex_row()
            .items_center()
            .bg(t.titlebar_bg)
            .border_b_1()
            .border_color(t.border)
            .child(
                // Left: brand icon + wordmark
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .when_some(titlebar_icon_image(), |el, icon| {
                        el.child(img(icon).size(px(18.0)))
                    })
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.accent)
                            .child("diffed"),
                    ),
            )
            // Flexible draggable middle area for Wayland CSD
            .child(render_header_drag_spacer(window))
            .child(
                // Right: calm review progress, Find, View ▾ popover trigger, and Wayland CSD controls
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h_full()
                    .gap(px(4.0))
                    .when(show_progress, |el| {
                        let label = if progress.changed_since_reviewed > 0 {
                            format!(
                                "{}/{} reviewed • {} stale",
                                progress.reviewed, progress.total, progress.changed_since_reviewed
                            )
                        } else if all_done {
                            format!("✓ All {} reviewed", progress.total)
                        } else {
                            format!("{}/{} reviewed", progress.reviewed, progress.total)
                        };
                        el.child(
                            div()
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(4.0))
                                .text_xs()
                                .font_weight(if all_done {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if progress.changed_since_reviewed > 0 {
                                    t.stale_fg
                                } else if all_done {
                                    t.reviewed_fg
                                } else {
                                    t.text_muted
                                })
                                .child(label),
                        )
                    })
                    .child(
                        ghost_button("btn-search", "Find", self.search_open, &t).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.view_menu_open = false;
                                this.search_open = !this.search_open;
                                this.active_input = if this.search_open {
                                    ActiveInput::SearchQuery
                                } else {
                                    ActiveInput::None
                                };
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        ghost_button(
                            "btn-view-menu",
                            if has_non_default_view {
                                "View • ▾"
                            } else {
                                "View ▾"
                            },
                            self.view_menu_open,
                            &t,
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.help_open = false;
                                this.view_menu_open = !this.view_menu_open;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        ghost_button("btn-help", "?", self.help_open, &t)
                            .mr(px(4.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_help(cx);
                                }),
                            ),
                    )
                    .when_some(render_csd_window_controls(&t, window), |el, ctrls| {
                        el.child(ctrls)
                    }),
            )
    }

    /// Floating `View ▾` popover holding secondary settings (Whitespace, Folding, Identical, Theme, Reload).
    fn render_view_menu_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let is_dir_pair = matches!(&self.target, Some(ComparisonTarget::DirPair { .. }));
        let show_identical = matches!(
            &self.target,
            Some(ComparisonTarget::DirPair {
                show_identical: true,
                ..
            })
        );
        let ws = self.diff_options.whitespace;

        div()
            .id("view-menu-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.view_menu_open = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("view-menu-card")
                    .absolute()
                    .top(px(40.0))
                    .right(px(14.0))
                    .w(px(250.0))
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(t.elevated_bg)
                    .border_1()
                    .border_color(t.border_strong)
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // Whitespace group
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .text_xs()
                                    .text_color(t.text_dim)
                                    .child("Whitespace")
                                    .child("w"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(4.0))
                                    .child(
                                        segment_pill(
                                            "vm-ws-exact",
                                            "Exact",
                                            ws == WhitespaceMode::Exact,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_whitespace_mode(WhitespaceMode::Exact, cx)
                                            }),
                                        ),
                                    )
                                    .child(
                                        segment_pill(
                                            "vm-ws-eol",
                                            "Ignore EOL",
                                            ws == WhitespaceMode::IgnoreTrailingEol,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_whitespace_mode(
                                                    WhitespaceMode::IgnoreTrailingEol,
                                                    cx,
                                                )
                                            }),
                                        ),
                                    )
                                    .child(
                                        segment_pill(
                                            "vm-ws-all",
                                            "Ignore All",
                                            ws == WhitespaceMode::IgnoreAll,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_whitespace_mode(
                                                    WhitespaceMode::IgnoreAll,
                                                    cx,
                                                )
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    // Context folding group
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .text_xs()
                                    .text_color(t.text_dim)
                                    .child("Unchanged Context")
                                    .child("z"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(4.0))
                                    .child(
                                        segment_pill("vm-fold-on", "Folded", self.fold_enabled, &t)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    if !this.fold_enabled {
                                                        this.toggle_fold(cx);
                                                    }
                                                }),
                                            ),
                                    )
                                    .child(
                                        segment_pill(
                                            "vm-fold-off",
                                            "Full File",
                                            !self.fold_enabled,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                if this.fold_enabled {
                                                    this.toggle_fold(cx);
                                                }
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    // Syntax color intensity group
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .text_xs()
                                    .text_color(t.text_dim)
                                    .child("Syntax Colors")
                                    .child("s"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(4.0))
                                    .child(
                                        segment_pill(
                                            "vm-syn-muted",
                                            "Muted",
                                            self.syntax_intensity == SyntaxIntensity::Muted,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.syntax_intensity = SyntaxIntensity::Muted;
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .child(
                                        segment_pill(
                                            "vm-syn-full",
                                            "Full",
                                            self.syntax_intensity == SyntaxIntensity::Full,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.syntax_intensity = SyntaxIntensity::Full;
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .child(
                                        segment_pill(
                                            "vm-syn-off",
                                            "Off",
                                            self.syntax_intensity == SyntaxIntensity::Off,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.syntax_intensity = SyntaxIntensity::Off;
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    // Theme group
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .text_xs()
                                    .text_color(t.text_dim)
                                    .child("Theme")
                                    .child("t"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(4.0))
                                    .child(
                                        segment_pill(
                                            "vm-theme-dark",
                                            "Dark",
                                            t.kind == ThemeKind::Dark,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_theme(ThemeKind::Dark, cx)
                                            }),
                                        ),
                                    )
                                    .child(
                                        segment_pill(
                                            "vm-theme-light",
                                            "Light",
                                            t.kind == ThemeKind::Light,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_theme(ThemeKind::Light, cx)
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    // Optional DirPair identical files toggle
                    .when(is_dir_pair, |el| {
                        el.child(
                            div()
                                .pt(px(6.0))
                                .border_t_1()
                                .border_color(t.border)
                                .child(
                                    menu_action_row(
                                        "vm-identical",
                                        if show_identical {
                                            "✓ Show Identical Files"
                                        } else {
                                            "Show Identical Files"
                                        },
                                        "",
                                        &t,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.view_menu_open = false;
                                            this.toggle_show_identical(window, cx);
                                        }),
                                    ),
                                ),
                        )
                    })
                    // Reload & keyboard shortcuts help
                    .child(
                        div()
                            .pt(px(6.0))
                            .border_t_1()
                            .border_color(t.border)
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                menu_action_row("vm-reload", "Reload Diff", "F5", &t)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.view_menu_open = false;
                                            this.reload_snapshot(true, cx);
                                        }),
                                    ),
                            )
                            .child(
                                menu_action_row("vm-help", "Keyboard Shortcuts", "?", &t)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.toggle_help(cx);
                                        }),
                                    ),
                            ),
                    ),
            )
    }

    /// Top sidebar section listing commits in a range (`All Changes` + every commit)
    /// or active single-commit metadata, giving immediate visibility into branch structure.
    fn render_commits_sidebar_section(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let ctx = self.snapshot.as_ref()?.commit_context.as_ref()?;
        let t = self.theme;

        let range_view = match &self.target {
            Some(ComparisonTarget::GitRange { view, .. }) => Some(*view),
            _ => None,
        };

        let is_range = range_view.is_some();
        let total = ctx.range_commits.len();
        let active_step = match range_view {
            Some(RangeViewMode::CommitStep(i)) => Some(i),
            _ => None,
        };
        let has_prev = active_step.is_some_and(|i| i > 0);
        let has_next = active_step.is_some_and(|i| i + 1 < total);

        let active_commit = ctx.active_commit.as_ref();

        Some(
            div()
                .w_full()
                .border_b_1()
                .border_color(t.border)
                .flex()
                .flex_col()
                .child(
                    // Section header: COMMITS (N) + boundary-aware ‹ › steppers
                    div()
                        .h(px(28.0))
                        .px(px(10.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text_dim)
                                .child(if is_range {
                                    format!("COMMITS ({total})")
                                } else {
                                    "COMMIT".to_string()
                                }),
                        )
                        .when(is_range && total > 0, |el| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(2.0))
                                    .child(
                                        compact_nav_arrow("sb-prev-commit", "‹", has_prev, &t)
                                            .when(has_prev, |btn| {
                                                btn.on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, window, cx| {
                                                        this.step_range_commit(-1, window, cx)
                                                    }),
                                                )
                                            }),
                                    )
                                    .child(
                                        compact_nav_arrow("sb-next-commit", "›", has_next, &t)
                                            .when(has_next, |btn| {
                                                btn.on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, window, cx| {
                                                        this.step_range_commit(1, window, cx)
                                                    }),
                                                )
                                            }),
                                    ),
                            )
                        }),
                )
                // Range list: All Changes (Combined) + each commit
                .when(is_range, |el| {
                    let is_combined = matches!(range_view, Some(RangeViewMode::Combined));
                    el.child(
                        div()
                            .max_h(px(195.0))
                            .overflow_hidden()
                            .pb(px(4.0))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id("sb-commit-combined")
                                    .w_full()
                                    .h(px(26.0))
                                    .px(px(10.0))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .bg(if is_combined {
                                        t.active_bg
                                    } else {
                                        t.sidebar_bg
                                    })
                                    .border_l_2()
                                    .border_color(if is_combined {
                                        t.accent
                                    } else {
                                        t.sidebar_bg
                                    })
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(t.hover_bg))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.set_range_view_mode(
                                                RangeViewMode::Combined,
                                                window,
                                                cx,
                                            )
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if is_combined {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(if is_combined { t.accent } else { t.text })
                                            .child("All Changes (Combined)"),
                                    ),
                            )
                            .children(ctx.range_commits.iter().enumerate().map(|(ix, commit)| {
                                let selected = active_step == Some(ix);
                                let short = commit.short_id.clone();
                                let subj = commit.subject.clone();
                                div()
                                    .id(("sb-commit-item", ix))
                                    .w_full()
                                    .h(px(26.0))
                                    .px(px(10.0))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .bg(if selected { t.active_bg } else { t.sidebar_bg })
                                    .border_l_2()
                                    .border_color(if selected { t.accent } else { t.sidebar_bg })
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(t.hover_bg))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, window, cx| {
                                            this.set_range_view_mode(
                                                RangeViewMode::CommitStep(ix),
                                                window,
                                                cx,
                                            )
                                        }),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(MONO_FONT_FAMILY)
                                            .text_xs()
                                            .text_color(if selected { t.accent } else { t.text_dim })
                                            .child(short),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_xs()
                                            .text_color(if selected { t.text } else { t.text_muted })
                                            .child(subj),
                                    )
                            })),
                    )
                })
                // Compact metadata for active commit (author, date, optional message body toggle)
                .when_some(active_commit, |el, commit| {
                    let has_body = !commit.body.is_empty();
                    el.child(
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .bg(t.panel_bg)
                            .border_t_1()
                            .border_color(t.border)
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.text)
                                    .child(commit.subject.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_xs()
                                            .text_color(t.text_dim)
                                            .child(format!(
                                                "{} • {}",
                                                commit.author, commit.formatted_time
                                            )),
                                    )
                                    .when(has_body, |inner| {
                                        inner.child(
                                            div()
                                                .id("sb-toggle-msg")
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(t.accent)
                                                .cursor_pointer()
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.commit_body_expanded =
                                                            !this.commit_body_expanded;
                                                        cx.notify();
                                                    }),
                                                )
                                                .child(if self.commit_body_expanded {
                                                    "Hide"
                                                } else {
                                                    "Notes"
                                                }),
                                        )
                                    }),
                            )
                            .when(self.commit_body_expanded && has_body, |inner| {
                                inner.child(
                                    div()
                                        .mt(px(4.0))
                                        .p(px(6.0))
                                        .rounded(px(4.0))
                                        .bg(t.sidebar_bg)
                                        .font_family(MONO_FONT_FAMILY)
                                        .text_xs()
                                        .text_color(t.text_muted)
                                        .child(commit.body.clone()),
                                )
                            }),
                    )
                }),
        )
    }

    /// Top-left comparison target selector + optional pending scope switcher pinned at the top of the sidebar.
    fn render_target_sidebar_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let title = self
            .target
            .as_ref()
            .map(|tgt| tgt.short_title())
            .unwrap_or_else(|| "Select target…".to_string());
        let pending_scope = match &self.target {
            Some(ComparisonTarget::GitPending { scope, .. }) => Some(*scope),
            _ => None,
        };
        let target_kind_label = match &self.target {
            Some(ComparisonTarget::GitPending { .. }) => "PENDING",
            Some(ComparisonTarget::GitCommit { .. }) => "COMMIT",
            Some(ComparisonTarget::GitRange { .. }) => "COMPARE",
            Some(ComparisonTarget::DirPair { .. }) => "FOLDERS",
            Some(ComparisonTarget::FilePair { .. }) => "FILES",
            None => "TARGET",
        };
        let shortcut_hint = if cfg!(target_os = "macos") {
            "⌘P"
        } else {
            "Ctrl+P"
        };

        div()
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(t.border)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_dim)
                            .child(target_kind_label),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.text_dim)
                            .child(shortcut_hint),
                    ),
            )
            .child(
                div()
                    .id("btn-target")
                    .w_full()
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(5.0))
                    .bg(t.panel_bg)
                    .border_1()
                    .border_color(t.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(t.hover_bg).border_color(t.border_strong))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_target_picker(cx);
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text)
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(t.text_muted)
                            .child("▾"),
                    ),
            )
            .when_some(pending_scope, |el, active_scope| {
                el.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .p(px(2.0))
                        .rounded(px(5.0))
                        .bg(t.panel_bg)
                        .border_1()
                        .border_color(t.border)
                        .gap(px(2.0))
                        .child(
                            segment_pill(
                                "scope-all",
                                "All",
                                active_scope == PendingScope::AllPending,
                                &t,
                            )
                            .flex_1()
                            .flex()
                            .justify_center()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.set_pending_scope(
                                        PendingScope::AllPending,
                                        window,
                                        cx,
                                    )
                                }),
                            ),
                        )
                        .child(
                            segment_pill(
                                "scope-unstaged",
                                "Unstaged",
                                active_scope == PendingScope::Unstaged,
                                &t,
                            )
                            .flex_1()
                            .flex()
                            .justify_center()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.set_pending_scope(
                                        PendingScope::Unstaged,
                                        window,
                                        cx,
                                    )
                                }),
                            ),
                        )
                        .child(
                            segment_pill(
                                "scope-staged",
                                "Staged",
                                active_scope == PendingScope::Staged,
                                &t,
                            )
                            .flex_1()
                            .flex()
                            .justify_center()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.set_pending_scope(PendingScope::Staged, window, cx)
                                }),
                            ),
                        ),
                )
            })
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let (filtered_refs, tree_rows) = self.build_sidebar_rows();
        let count = filtered_refs.len();
        let filtered: Vec<ChangedFileEntry> = filtered_refs.into_iter().cloned().collect();
        let visible_row_count = tree_rows.len();

        let filter_active = self.active_input == ActiveInput::FileFilter;
        let filter_display = if self.file_filter.is_empty() {
            "Filter files…".to_string()
        } else {
            self.file_filter.clone()
        };

        div()
            .w(px(300.0))
            .flex_shrink_0()
            .h_full()
            .bg(t.sidebar_bg)
            .border_r_1()
            .border_color(t.border)
            .flex()
            .flex_col()
            .child(self.render_target_sidebar_section(cx))
            .when_some(self.render_commits_sidebar_section(cx), |el, sec| {
                el.child(sec)
            })
            // FILES section header + Tree/Flat toggle + Hide reviewed + filter
            .child(
                div()
                    .px(px(10.0))
                    .pt(px(8.0))
                    .pb(px(6.0))
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.text_dim)
                                    .child(format!("FILES ({count})")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .id("btn-tree-flat")
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(3.0))
                                            .text_xs()
                                            .text_color(t.text_muted)
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(t.hover_bg).text_color(t.text))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.file_tree_mode = !this.file_tree_mode;
                                                    this.scroll_selected_file_into_view();
                                                    cx.notify();
                                                }),
                                            )
                                            .child(if self.file_tree_mode {
                                                "Tree"
                                            } else {
                                                "Flat"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("btn-hide-reviewed")
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(3.0))
                                            .text_xs()
                                            .text_color(if self.hide_reviewed {
                                                t.accent
                                            } else {
                                                t.text_dim
                                            })
                                            .bg(if self.hide_reviewed {
                                                t.accent_bg
                                            } else {
                                                t.sidebar_bg
                                            })
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(t.hover_bg))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.hide_reviewed = !this.hide_reviewed;
                                                    this.scroll_selected_file_into_view();
                                                    cx.notify();
                                                }),
                                            )
                                            .child(if self.hide_reviewed {
                                                "Unreviewed"
                                            } else {
                                                "Hide ✓"
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("file-filter-input")
                            .w_full()
                            .h(px(24.0))
                            .px(px(7.0))
                            .rounded(px(4.0))
                            .bg(t.panel_bg)
                            .border_1()
                            .border_color(if filter_active { t.accent } else { t.border })
                            .flex()
                            .items_center()
                            .text_xs()
                            .text_color(if self.file_filter.is_empty() {
                                t.text_dim
                            } else {
                                t.text
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.active_input = ActiveInput::FileFilter;
                                    cx.notify();
                                }),
                            )
                            .child(filter_display),
                    ),
            )
            // Virtualized directory tree / flat file list (uniform 26 px row height)
            .child(
                div().flex_1().min_h_0().w_full().overflow_hidden().child(
                    uniform_list(
                        "changed-files-list",
                        visible_row_count,
                        cx.processor(move |this, range: Range<usize>, _window, cx| {
                            let t = this.theme;
                            range
                                .filter_map(|ix| tree_rows.get(ix).map(|row| (ix, row)))
                                .filter_map(|(ix, row)| match row {
                                    FileTreeRow::Dir {
                                        path,
                                        label,
                                        renamed_hint,
                                        depth,
                                        collapsed,
                                        all_deleted,
                                        all_renamed,
                                        review_status,
                                        reviewed_count,
                                        total_count,
                                    } => {
                                        let dir_path = path.clone();
                                        let indent = 8.0 + (*depth as f32) * 14.0;
                                        let chevron = if *collapsed { "▸" } else { "▾" };
                                        let dir_color = if *all_deleted {
                                            t.gutter_deleted
                                        } else if *review_status == FileReviewStatus::Reviewed {
                                            t.text_dim
                                        } else {
                                            t.text_muted
                                        };
                                        let rollup_text = match review_status {
                                            FileReviewStatus::Reviewed => Some(("✓".to_string(), t.reviewed_fg)),
                                            FileReviewStatus::ChangedSinceReviewed => {
                                                Some(("!".to_string(), t.stale_fg))
                                            }
                                            FileReviewStatus::Unreviewed if *reviewed_count > 0 => {
                                                Some((
                                                    format!("{reviewed_count}/{total_count}"),
                                                    t.text_dim,
                                                ))
                                            }
                                            FileReviewStatus::Unreviewed => None,
                                        };

                                        Some(
                                            div()
                                                .id(("dir-row", ix))
                                                .w_full()
                                                .h(px(26.0))
                                                .pl(px(indent))
                                                .pr(px(8.0))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.0))
                                                .bg(t.sidebar_bg)
                                                .border_l_2()
                                                .border_color(t.sidebar_bg)
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(t.hover_bg))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        if !this.collapsed_dirs.remove(&dir_path) {
                                                            this.collapsed_dirs
                                                                .insert(dir_path.clone());
                                                        }
                                                        cx.notify();
                                                    }),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(12.0))
                                                        .flex_shrink_0()
                                                        .text_xs()
                                                        .text_color(t.text_dim)
                                                        .child(chevron),
                                                )
                                                .when(*all_deleted, |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_xs()
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(t.gutter_deleted)
                                                            .child("D"),
                                                    )
                                                })
                                                .when(!*all_deleted && *all_renamed && renamed_hint.is_some(), |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_xs()
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(t.badge_renamed)
                                                            .child("R"),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(dir_color)
                                                        .child(label.clone()),
                                                )
                                                .when_some(renamed_hint.as_ref(), |el, hint| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_xs()
                                                            .text_color(t.badge_renamed)
                                                            .child(hint.clone()),
                                                    )
                                                })
                                                .when_some(rollup_text, |el, (txt, col)| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_xs()
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(col)
                                                            .child(txt),
                                                    )
                                                })
                                                .into_any_element(),
                                        )
                                    }
                                    FileTreeRow::File {
                                        entry_index,
                                        label,
                                        origin_hint,
                                        depth,
                                    } => {
                                        let entry = filtered.get(*entry_index)?;
                                        let is_selected =
                                            this.selected_file_id.as_ref() == Some(&entry.id);
                                        let rev_status = this.review_state.status(&entry.id);
                                        let entry_id = entry.id.clone();
                                        let entry_id_rev = entry.id.clone();
                                        let digest = entry.digest;
                                        let badge_color = t.status_color(entry.status);
                                        let indent = 8.0 + (*depth as f32) * 14.0;
                                        let is_deleted = entry.status == ChangeStatus::Deleted;

                                        let rev_glyph = match rev_status {
                                            FileReviewStatus::Reviewed => "✓",
                                            FileReviewStatus::ChangedSinceReviewed => "!",
                                            FileReviewStatus::Unreviewed => "○",
                                        };
                                        let rev_color = match rev_status {
                                            FileReviewStatus::Reviewed => t.reviewed_fg,
                                            FileReviewStatus::ChangedSinceReviewed => t.stale_fg,
                                            FileReviewStatus::Unreviewed => t.text_dim,
                                        };
                                        let name_color = if rev_status == FileReviewStatus::Reviewed {
                                            t.text_dim
                                        } else if is_deleted {
                                            t.gutter_deleted
                                        } else {
                                            t.text
                                        };

                                        Some(
                                            div()
                                                .id(("file-row", ix))
                                                .w_full()
                                                .h(px(26.0))
                                                .pl(px(indent))
                                                .pr(px(8.0))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.0))
                                                .bg(if is_selected {
                                                    t.active_bg
                                                } else {
                                                    t.sidebar_bg
                                                })
                                                .border_l_2()
                                                .border_color(if is_selected {
                                                    t.accent
                                                } else {
                                                    t.sidebar_bg
                                                })
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(t.hover_bg))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.select_file(entry_id.clone(), cx);
                                                    }),
                                                )
                                                .child(
                                                    div()
                                                        .id(("rev-toggle", ix))
                                                        .w(px(14.0))
                                                        .h(px(16.0))
                                                        .flex_shrink_0()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .text_xs()
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(rev_color)
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.review_state.toggle_reviewed(
                                                                    entry_id_rev.clone(),
                                                                    digest,
                                                                );
                                                                cx.notify();
                                                            }),
                                                        )
                                                        .child(rev_glyph),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(12.0))
                                                        .flex_shrink_0()
                                                        .text_xs()
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(badge_color)
                                                        .child(entry.status.badge()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .pr(px(4.0))
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_xs()
                                                        .text_color(name_color)
                                                        .child(label.clone()),
                                                )
                                                .when_some(origin_hint.as_ref(), |el, hint| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_xs()
                                                            .text_color(t.text_dim)
                                                            .child(hint.clone()),
                                                    )
                                                })
                                                .when_some(entry.stats, |el, st| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .flex()
                                                            .flex_row()
                                                            .gap(px(3.0))
                                                            .text_xs()
                                                            .child(
                                                                div()
                                                                    .text_color(t.gutter_added)
                                                                    .child(format!("+{}", st.added)),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_color(t.gutter_deleted)
                                                                    .child(format!("-{}", st.deleted)),
                                                            ),
                                                    )
                                                })
                                                .into_any_element(),
                                        )
                                    }
                                })
                                .collect()
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.file_list_scroll),
                ),
            )
    }

    fn render_diff_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let Some(af) = &self.active_file else {
            let is_single_file = self
                .target
                .as_ref()
                .is_some_and(|tgt| tgt.is_single_file());
            let target_title = self
                .target
                .as_ref()
                .map(|tgt| tgt.short_title())
                .unwrap_or_else(|| "Select target…".to_string());
            let empty_msg = if self.loading_snapshot || self.loading_file {
                "Loading diff…"
            } else if self.snapshot.as_ref().is_some_and(|s| s.entries.is_empty()) {
                "No differences found for this target."
            } else {
                "Select a file or press Ctrl+P to choose a comparison target."
            };
            return div()
                .flex_1()
                .h_full()
                .bg(t.panel_bg)
                .flex()
                .flex_col()
                .when(is_single_file, |el| {
                    el.child(
                        div()
                            .w_full()
                            .h(px(34.0))
                            .px(px(12.0))
                            .bg(t.toolbar_bg)
                            .border_b_1()
                            .border_color(t.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .child(
                                ghost_button("btn-target", &format!("{target_title} ▾"), false, &t)
                                    .font_weight(FontWeight::MEDIUM)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.open_target_picker(cx);
                                        }),
                                    ),
                            ),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .text_sm()
                                .text_color(t.text_muted)
                                .child(empty_msg),
                        )
                        .when(self.target.is_none(), |el| {
                            el.child(
                                primary_review_button(
                                    "empty-open-picker",
                                    "Choose Comparison Target…",
                                    true,
                                    &t,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.open_target_picker(cx);
                                    }),
                                ),
                            )
                        }),
                )
                .into_any_element();
        };

        let entry = &af.entry;
        let rev_status = self.review_state.status(&entry.id);
        let is_single_file = self
            .target
            .as_ref()
            .is_some_and(|tgt| tgt.is_single_file());
        let single_file_title = self
            .target
            .as_ref()
            .map(|tgt| tgt.short_title())
            .unwrap_or_else(|| "Select target…".to_string());
        let has_more_unreviewed = self.next_unreviewed_file_after(&entry.id).is_some();

        // Check if all files in this stepped commit are reviewed and a next commit exists.
        let can_advance_commit = match (&self.target, self.snapshot.as_ref()) {
            (
                Some(ComparisonTarget::GitRange {
                    view: RangeViewMode::CommitStep(idx),
                    ..
                }),
                Some(snap),
            ) => {
                let total_commits = snap
                    .commit_context
                    .as_ref()
                    .map_or(0, |c| c.range_commits.len());
                let prog = self
                    .review_state
                    .progress(snap.entries.iter().map(|e| &e.id));
                prog.total > 0 && prog.reviewed == prog.total && (*idx + 1 < total_commits)
            }
            _ => false,
        };

        let header_title = match (&entry.old_path, entry.similarity_pct) {
            (Some(old), Some(pct)) => format!("{} → {} ({pct}%)", old, entry.path),
            (Some(old), None) => format!("{} → {}", old, entry.path),
            _ => entry.path.as_str().to_string(),
        };

        let mode_note = match (entry.left_mode, entry.right_mode) {
            (Some(l), Some(r)) if l != r => Some(format!("mode {l:o} → {r:o}")),
            _ => None,
        };

        let mut warnings = Vec::new();
        if let FileDiffBody::Text(td) = &af.body {
            if td.warnings.left_non_utf8 || td.warnings.right_non_utf8 {
                warnings.push("Non-UTF-8 bytes decoded lossily");
            }
            if td.warnings.intraline_skipped_long_line || af.lazy_intraline_skipped_long_line.get() {
                warnings.push("Intraline diff skipped on minified line (> 4 KiB changed)");
            }
            if af.highlighted.skipped_large_file {
                warnings.push("Syntax highlighting skipped (> 2 MiB)");
            } else if af.highlighted.skipped_long_lines {
                warnings.push("Syntax highlighting skipped on long lines (> 4 KiB)");
            }
        }

        let hunk_count = match &af.body {
            FileDiffBody::Text(td) => td.hunks.len(),
            _ => 0,
        };
        let is_image_view = matches!(af.body, FileDiffBody::Image(_));
        let svg_toggleable = af.svg_toggleable;
        let hunk_label = match af.active_hunk_index {
            Some(i) if hunk_count > 0 => format!("Hunk {}/{}", i + 1, hunk_count),
            _ => format!("{hunk_count} hunk{}", if hunk_count == 1 { "" } else { "s" }),
        };

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(t.panel_bg)
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                // Focused file action header (single focal CTA: Mark Reviewed →)
                div()
                    .w_full()
                    .h(px(34.0))
                    .px(px(12.0))
                    .bg(t.toolbar_bg)
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .when(is_single_file, |el| {
                                el.child(
                                    ghost_button(
                                        "btn-target",
                                        &format!("{single_file_title} ▾"),
                                        false,
                                        &t,
                                    )
                                    .flex_shrink_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.open_target_picker(cx);
                                        }),
                                    ),
                                )
                                .child(div().w(px(1.0)).h(px(14.0)).flex_shrink_0().bg(t.border))
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(t.status_color(entry.status))
                                    .child(entry.status.badge()),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .font_family(MONO_FONT_FAMILY)
                                    .text_xs()
                                    .text_color(t.text)
                                    .child(header_title),
                            )
                            .when_some(mode_note, |el, note| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(t.badge_renamed)
                                        .child(note),
                                )
                            })
                            .when_some(entry.stats, |el, st| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .gap(px(4.0))
                                        .text_xs()
                                        .child(
                                            div()
                                                .text_color(t.gutter_added)
                                                .child(format!("+{}", st.added)),
                                        )
                                        .child(
                                            div()
                                                .text_color(t.gutter_deleted)
                                                .child(format!("-{}", st.deleted)),
                                        ),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            // 1-click Image / Source segmented toggle for SVG files
                            .when(svg_toggleable, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(2.0))
                                        .child(
                                            segment_pill(
                                                "btn-svg-image-mode",
                                                "Image",
                                                !self.svg_source_mode,
                                                &t,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.set_svg_source_mode(false, cx)
                                                }),
                                            ),
                                        )
                                        .child(
                                            segment_pill(
                                                "btn-svg-source-mode",
                                                "Source",
                                                self.svg_source_mode,
                                                &t,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.set_svg_source_mode(true, cx)
                                                }),
                                            ),
                                        ),
                                )
                            })
                            // Subtle borderless hunk stepper (boundary-aware, matching commit nav)
                            .when(hunk_count > 0, |el| {
                                let has_prev_hunk = af.active_hunk_index.is_some_and(|i| i > 0);
                                let has_next_hunk = af
                                    .active_hunk_index
                                    .map_or(hunk_count > 0, |i| i + 1 < hunk_count);

                                el.child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(2.0))
                                        .child(
                                            compact_nav_arrow(
                                                "btn-prev-hunk",
                                                "↑",
                                                has_prev_hunk,
                                                &t,
                                            )
                                            .when(has_prev_hunk, |btn| {
                                                btn.on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.jump_hunk(-1, cx)
                                                    }),
                                                )
                                            }),
                                        )
                                        .child(
                                            div()
                                                .px(px(4.0))
                                                .text_xs()
                                                .text_color(t.text_muted)
                                                .child(hunk_label),
                                        )
                                        .child(
                                            compact_nav_arrow(
                                                "btn-next-hunk",
                                                "↓",
                                                has_next_hunk,
                                                &t,
                                            )
                                            .when(has_next_hunk, |btn| {
                                                btn.on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.jump_hunk(1, cx)
                                                    }),
                                                )
                                            }),
                                        ),
                                )
                            })
                            // Primary review action CTA
                            .when(!is_single_file, |el| {
                                let (label, is_primary) = match rev_status {
                                    FileReviewStatus::Reviewed => ("✓ Reviewed", false),
                                    FileReviewStatus::ChangedSinceReviewed => (
                                        if has_more_unreviewed {
                                            "Re-verify & Next →"
                                        } else {
                                            "Mark Re-verified"
                                        },
                                        true,
                                    ),
                                    FileReviewStatus::Unreviewed => (
                                        if has_more_unreviewed {
                                            "Mark Reviewed →"
                                        } else {
                                            "Mark Reviewed"
                                        },
                                        true,
                                    ),
                                };
                                el.child(
                                    primary_review_button("btn-mark-reviewed", label, is_primary, &t)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.toggle_active_file_reviewed(cx)
                                            }),
                                        ),
                                )
                            })
                            .when(can_advance_commit, |el| {
                                el.child(
                                    primary_review_button(
                                        "btn-next-commit-cta",
                                        "Next Commit →",
                                        true,
                                        &t,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.step_range_commit(1, window, cx)
                                        }),
                                    ),
                                )
                            }),
                    ),
            )
            .when(!warnings.is_empty(), |el| {
                el.child(
                    div()
                        .w_full()
                        .px(px(12.0))
                        .py(px(4.0))
                        .bg(t.warning_bg)
                        .border_b_1()
                        .border_color(t.border)
                        .text_xs()
                        .text_color(t.warning_fg)
                        .child(warnings.join("  •  ")),
                )
            })
            .when(self.search_open && !is_image_view, |el| {
                el.child(self.render_search_bar(cx))
            })
            .child(self.render_diff_body(cx))
            .into_any_element()
    }

    fn render_search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let is_focused = self.active_input == ActiveInput::SearchQuery;
        let match_info = self
            .active_file
            .as_ref()
            .map(|af| {
                let total = af.search.matches.len();
                match af.search.active_index {
                    Some(i) if total > 0 => format!("{} / {}", i + 1, total),
                    _ if self.search_query.is_empty() => String::new(),
                    _ => "0 matches".to_string(),
                }
            })
            .unwrap_or_default();

        div()
            .w_full()
            .h(px(32.0))
            .px(px(12.0))
            .bg(t.elevated_bg)
            .border_b_1()
            .border_color(t.border)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(div().text_xs().text_color(t.text_muted).child("Find"))
            .child(
                div()
                    .id("search-query-input")
                    .w(px(260.0))
                    .h(px(22.0))
                    .px(px(8.0))
                    .rounded(px(4.0))
                    .bg(t.panel_bg)
                    .border_1()
                    .border_color(if is_focused { t.accent } else { t.border })
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_family(MONO_FONT_FAMILY)
                    .text_color(if self.search_query.is_empty() {
                        t.text_dim
                    } else {
                        t.text
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.active_input = ActiveInput::SearchQuery;
                            cx.notify();
                        }),
                    )
                    .child(if self.search_query.is_empty() {
                        "Type to search diff…".to_string()
                    } else {
                        self.search_query.clone()
                    }),
            )
            .child(
                ghost_button("btn-search-case", "Aa", self.search_case_sensitive, &t)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.search_case_sensitive = !this.search_case_sensitive;
                            this.recompute_search(true, cx);
                        }),
                    ),
            )
            .child(
                compact_nav_arrow("btn-search-prev", "‹", true, &t).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.step_search(false, cx)),
                ),
            )
            .child(
                compact_nav_arrow("btn-search-next", "›", true, &t).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.step_search(true, cx)),
                ),
            )
            .child(div().text_xs().text_color(t.text_muted).child(match_info))
            .child(div().flex_1())
            .child(
                compact_nav_arrow("btn-search-close", "×", true, &t).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.search_open = false;
                        this.active_input = ActiveInput::None;
                        cx.notify();
                    }),
                ),
            )
    }

    fn render_image_diff_view(
        &self,
        af: &ActiveFileState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme;
        let Some(decoded) = &af.decoded_image else {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(t.text_muted)
                .child("Decoding image…")
                .into_any_element();
        };

        let (summary_text, dims_changed) = format_image_diff_summary(decoded);
        let eff_scale = self.active_image_effective_scale();
        let zoom_label = format_zoom_label(self.image_viewport.zoom, eff_scale);
        let is_fit = matches!(self.image_viewport.zoom, ImageZoomMode::Fit);
        let is_actual = matches!(
            self.image_viewport.zoom,
            ImageZoomMode::Custom(z) if (z - 1.0).abs() < 0.005
        );
        let backdrop = self.image_viewport.backdrop;
        let left_dims = decoded.left_dimensions();
        let right_dims = decoded.right_dimensions();

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            // Compact image diff toolbar (metadata summary + synced zoom & backdrop controls)
            .child(
                div()
                    .w_full()
                    .h(px(32.0))
                    .px(px(12.0))
                    .bg(t.toolbar_bg)
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family(MONO_FONT_FAMILY)
                            .text_xs()
                            .text_color(if dims_changed { t.warning_fg } else { t.text_muted })
                            .child(summary_text),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            // Synced zoom controls
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(3.0))
                                    .child(
                                        compact_nav_arrow("btn-img-zoom-out", "−", true, &t)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.image_zoom_out(cx)
                                                }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.0))
                                            .font_family(MONO_FONT_FAMILY)
                                            .text_xs()
                                            .text_color(t.text)
                                            .child(zoom_label),
                                    )
                                    .child(
                                        compact_nav_arrow("btn-img-zoom-in", "+", true, &t)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.image_zoom_in(cx)
                                                }),
                                            ),
                                    )
                                    .child(
                                        segment_pill("btn-img-zoom-100", "1:1", is_actual, &t)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.image_set_actual_size(cx)
                                                }),
                                            ),
                                    )
                                    .child(
                                        segment_pill("btn-img-zoom-fit", "Fit", is_fit, &t)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.image_set_fit(cx)
                                                }),
                                            ),
                                    ),
                            )
                            .child(div().w(px(1.0)).h(px(14.0)).bg(t.border))
                            // Transparency backdrop toggle
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(2.0))
                                    .child(
                                        segment_pill(
                                            "btn-img-bg-check",
                                            ImageBackdrop::Checkerboard.label(),
                                            backdrop == ImageBackdrop::Checkerboard,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.image_set_backdrop(
                                                    ImageBackdrop::Checkerboard,
                                                    cx,
                                                )
                                            }),
                                        ),
                                    )
                                    .child(
                                        segment_pill(
                                            "btn-img-bg-dark",
                                            ImageBackdrop::Dark.label(),
                                            backdrop == ImageBackdrop::Dark,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.image_set_backdrop(ImageBackdrop::Dark, cx)
                                            }),
                                        ),
                                    )
                                    .child(
                                        segment_pill(
                                            "btn-img-bg-light",
                                            ImageBackdrop::Light.label(),
                                            backdrop == ImageBackdrop::Light,
                                            &t,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.image_set_backdrop(ImageBackdrop::Light, cx)
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
            // Side-by-side Before / After columns (always 2 columns so spatial semantics stay fixed)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(self.render_image_side_pane(
                        "image-pane-left",
                        Side::Left,
                        &decoded.left,
                        decoded.identical,
                        left_dims,
                        right_dims,
                        cx,
                    ))
                    .child(div().w(px(1.0)).h_full().bg(t.border))
                    .child(self.render_image_side_pane(
                        "image-pane-right",
                        Side::Right,
                        &decoded.right,
                        decoded.identical,
                        left_dims,
                        right_dims,
                        cx,
                    )),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_image_side_pane(
        &self,
        id: &'static str,
        side: Side,
        decoded_side: &DecodedImageSide,
        identical: bool,
        left_dims: Option<ImageDimensions>,
        right_dims: Option<ImageDimensions>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme;
        let (badge_sign, side_label, accent_color, header_tint) = match side {
            Side::Left => (
                if identical || matches!(decoded_side, DecodedImageSide::Missing) {
                    " "
                } else {
                    "-"
                },
                "Before",
                if identical || matches!(decoded_side, DecodedImageSide::Missing) {
                    t.text_muted
                } else {
                    t.gutter_deleted
                },
                if identical || matches!(decoded_side, DecodedImageSide::Missing) {
                    t.sidebar_bg
                } else {
                    t.row_modified_left_bg
                },
            ),
            Side::Right => (
                if identical || matches!(decoded_side, DecodedImageSide::Missing) {
                    " "
                } else {
                    "+"
                },
                "After",
                if identical || matches!(decoded_side, DecodedImageSide::Missing) {
                    t.text_muted
                } else {
                    t.gutter_added
                },
                if identical || matches!(decoded_side, DecodedImageSide::Missing) {
                    t.sidebar_bg
                } else {
                    t.row_modified_right_bg
                },
            ),
        };

        let meta = format_side_meta(decoded_side);
        let viewport_bg = t.window_bg;

        let body = match decoded_side {
            DecodedImageSide::Missing => {
                let placeholder = match side {
                    Side::Left => "Not present in base",
                    Side::Right => "Deleted in target",
                };
                div()
                    .flex_1()
                    .w_full()
                    .bg(t.row_filler_bg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(20.0))
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(8.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(t.border)
                            .bg(t.panel_bg)
                            .text_xs()
                            .text_color(t.text_dim)
                            .child(placeholder),
                    )
                    .into_any_element()
            }
            DecodedImageSide::Invalid { byte_len, reason } => div()
                .flex_1()
                .w_full()
                .bg(viewport_bg)
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .p(px(20.0))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.warning_fg)
                        .child("Unable to render image"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(t.text_muted)
                        .child(reason.clone()),
                )
                .child(
                    div()
                        .font_family(MONO_FONT_FAMILY)
                        .text_xs()
                        .text_color(t.text_dim)
                        .child(fmt_bytes(*byte_len)),
                )
                .into_any_element(),
            DecodedImageSide::Ready {
                dimensions,
                render_image,
                ..
            } => {
                let is_dragging = self.image_drag_last.is_some();
                div()
                    .id(id)
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .bg(viewport_bg)
                    .overflow_hidden()
                    .when(is_dragging, |el| el.cursor_grabbing())
                    .when(!is_dragging, |el| el.cursor_grab())
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                        this.handle_image_scroll_wheel(event, cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            this.handle_image_mouse_down(event, cx)
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                        this.handle_image_mouse_move(event, cx)
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseUpEvent, _, cx| {
                            this.handle_image_mouse_up(event, cx)
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseUpEvent, _, cx| {
                            this.handle_image_mouse_up(event, cx)
                        }),
                    )
                    .child(render_image_canvas(
                        render_image.clone(),
                        *dimensions,
                        left_dims,
                        right_dims,
                        self.image_viewport,
                        self.image_pane_size.clone(),
                        t,
                    ))
                    .into_any_element()
            }
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                // Compact Before / After pane header with colorblind-safe sign & per-side metadata
                div()
                    .w_full()
                    .h(px(26.0))
                    .px(px(10.0))
                    .bg(header_tint)
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .font_family(MONO_FONT_FAMILY)
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(accent_color)
                                    .child(badge_sign),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(accent_color)
                                    .child(side_label),
                            ),
                    )
                    .child(
                        div()
                            .font_family(MONO_FONT_FAMILY)
                            .text_xs()
                            .text_color(t.text_muted)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(meta),
                    ),
            )
            .child(body)
    }

    fn render_diff_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let Some(af) = &self.active_file else {
            return div().flex_1().into_any_element();
        };

        match &af.body {
            FileDiffBody::Image(_) => self.render_image_diff_view(af, cx).into_any_element(),
            FileDiffBody::Binary(summary) => div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.text)
                        .child("Binary File"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(t.text_muted)
                        .child(format!(
                            "Left: {}  •  Right: {}{}",
                            fmt_opt_bytes(summary.left_bytes),
                            fmt_opt_bytes(summary.right_bytes),
                            if summary.identical { "  (identical)" } else { "" }
                        )),
                )
                .into_any_element(),
            FileDiffBody::Symlink {
                left_target,
                right_target,
            } => div()
                .flex_1()
                .p(px(24.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.text)
                        .child("Symbolic Link"),
                )
                .child(
                    div()
                        .p(px(10.0))
                        .rounded(px(4.0))
                        .bg(t.row_deleted_bg)
                        .font_family(MONO_FONT_FAMILY)
                        .text_xs()
                        .text_color(t.text)
                        .child(format!(
                            "- {}",
                            left_target.as_deref().unwrap_or("<none>")
                        )),
                )
                .child(
                    div()
                        .p(px(10.0))
                        .rounded(px(4.0))
                        .bg(t.row_added_bg)
                        .font_family(MONO_FONT_FAMILY)
                        .text_xs()
                        .text_color(t.text)
                        .child(format!(
                            "+ {}",
                            right_target.as_deref().unwrap_or("<none>")
                        )),
                )
                .into_any_element(),
            FileDiffBody::TooLarge {
                left_bytes,
                right_bytes,
                limit_bytes,
                reason,
            } => div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.warning_fg)
                        .child("Large File Diff Deferred"),
                )
                .when_some(reason.clone(), |el, msg| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(t.text)
                            .child(msg),
                    )
                })
                .child(
                    div()
                        .text_xs()
                        .text_color(t.text_muted)
                        .child(format!(
                            "Left: {} • Right: {} (limit: {})",
                            fmt_bytes(*left_bytes),
                            fmt_bytes(*right_bytes),
                            fmt_bytes(*limit_bytes)
                        )),
                )
                .child(
                    primary_review_button("btn-force-large", "Load Diff Anyway", true, &t)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.diff_options.force_large = true;
                                if let Some(entry) = this.selected_entry().cloned() {
                                    this.load_file_diff(entry, false, cx);
                                }
                            }),
                        ),
                )
                .into_any_element(),
            FileDiffBody::Error(err) => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .p(px(20.0))
                .text_sm()
                .text_color(t.error_fg)
                .child(err.clone())
                .into_any_element(),
            FileDiffBody::Text(td) => {
                let display_count = af.fold.display_len();
                let overview_bands = td.overview_bands.clone();
                let total_aligned = td.rows.len();
                let max_line_chars = af.max_line_chars;
                let show_hscroll = max_line_chars > 64 || self.horizontal_offset_chars > 0;

                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex_1()
                            .w_full()
                            .flex()
                            .flex_row()
                            .overflow_hidden()
                            .on_scroll(cx.listener(|this, event, _, cx| {
                                this.handle_diff_scroll_wheel(event, cx)
                            }))
                            .child(
                                div().flex_1().h_full().overflow_hidden().child(
                                    uniform_list(
                                        "side-by-side-diff",
                                        display_count,
                                        cx.processor(|this, range: Range<usize>, _window, cx| {
                                            range
                                                .filter_map(|ix| {
                                                    this.render_display_row(
                                                        DisplayRowIndex(ix),
                                                        cx,
                                                    )
                                                })
                                                .collect()
                                        }),
                                    )
                                    .size_full()
                                    .track_scroll(&self.diff_scroll),
                                ),
                            )
                            .child(self.render_overview_bar(
                                overview_bands,
                                total_aligned,
                                af.active_hunk_index,
                                cx,
                            )),
                    )
                    .when(show_hscroll, |el| {
                        el.child(self.render_horizontal_scrollbar(max_line_chars, cx))
                    })
                    .into_any_element()
            }
        }
    }

    /// Subtle synced horizontal scrollbar strip along the bottom of the diff pane (`Shift+wheel`
    /// or trackpad horizontal scroll or click-to-pan).
    fn render_horizontal_scrollbar(
        &self,
        max_line_chars: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme;
        let offset = self.horizontal_offset_chars;
        let max_offset = max_line_chars.saturating_sub(24).max(1);
        let ratio = (offset as f32 / max_offset as f32).clamp(0.0, 1.0);
        let visible_fraction = (64.0 / (max_line_chars.max(64) as f32)).clamp(0.12, 0.85);
        let thumb_color = t.border_strong;
        let track_color = t.sidebar_bg;

        div()
            .w_full()
            .h(px(16.0))
            .px(px(8.0))
            .bg(t.toolbar_bg)
            .border_t_1()
            .border_color(t.border)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("hscroll-left")
                    .text_xs()
                    .text_color(if offset > 0 { t.text_muted } else { t.text_dim })
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.pan_horizontal(-12, cx)),
                    )
                    .child("‹"),
            )
            .child(
                div()
                    .id("hscroll-track")
                    .flex_1()
                    .h(px(8.0))
                    .rounded(px(4.0))
                    .bg(track_color)
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            // Map click x relative to viewport width minus sidebar (~290px).
                            let vp_w = f32::from(window.viewport_size().width);
                            let track_x0 = if this
                                .target
                                .as_ref()
                                .is_some_and(|tgt| tgt.is_single_file())
                            {
                                24.0
                            } else {
                                324.0
                            };
                            let track_w = (vp_w - track_x0 - 80.0).max(100.0);
                            let rel =
                                ((f32::from(event.position.x) - track_x0) / track_w).clamp(0.0, 1.0);
                            this.stop_smooth_scroll();
                            this.horizontal_offset_chars = (rel * max_offset as f32).round() as usize;
                            this.horizontal_scroll_pos = this.horizontal_offset_chars as f32;
                            cx.notify();
                        }),
                    )
                    .child(
                        canvas(
                            |_bounds, _window, _cx| (),
                            move |bounds: Bounds<Pixels>, _, window, _cx| {
                                let w = f32::from(bounds.size.width);
                                let thumb_w = (w * visible_fraction).max(28.0).min(w);
                                let travel = (w - thumb_w).max(0.0);
                                let x0 = f32::from(bounds.origin.x) + ratio * travel;
                                let quad = Bounds::new(
                                    point(px(x0), bounds.origin.y),
                                    size(px(thumb_w), bounds.size.height),
                                );
                                window.paint_quad(fill(quad, thumb_color));
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(
                div()
                    .id("hscroll-right")
                    .text_xs()
                    .text_color(if offset < max_offset {
                        t.text_muted
                    } else {
                        t.text_dim
                    })
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.pan_horizontal(12, cx)),
                    )
                    .child("›"),
            )
            .when(offset > 0, |el| {
                el.child(
                    div()
                        .id("hscroll-col")
                        .px(px(6.0))
                        .rounded(px(3.0))
                        .bg(t.panel_bg)
                        .border_1()
                        .border_color(t.border)
                        .text_xs()
                        .text_color(t.text_muted)
                        .cursor_pointer()
                        .hover(move |s| s.bg(t.hover_bg).text_color(t.text))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.stop_smooth_scroll();
                                this.horizontal_offset_chars = 0;
                                this.horizontal_scroll_pos = 0.0;
                                cx.notify();
                            }),
                        )
                        .child(format!("Col {} ×", offset + 1)),
                )
            })
    }

    fn render_display_row(
        &self,
        display_idx: DisplayRowIndex,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let af = self.active_file.as_ref()?;
        let FileDiffBody::Text(td) = &af.body else {
            return None;
        };
        let t = self.theme;
        let row = af.fold.display_to_row(display_idx)?;

        match row {
            // Torn-paper sawtooth separator clearly marking a discontinuity of hidden lines
            DisplayRow::FoldBanner {
                segment_idx,
                start_aligned,
                hidden_lines,
            } => {
                let fold_bg = t.fold_bg;
                let fold_edge = t.fold_edge;
                let context_header = fold_context_header(
                    td,
                    Some(&af.entry.path),
                    start_aligned.0,
                    hidden_lines,
                );

                Some(
                    div()
                        .id(("fold-row", display_idx.0))
                        .w_full()
                        .h(px(DIFF_ROW_HEIGHT))
                        .relative()
                        .overflow_hidden()
                        .bg(t.panel_bg)
                        .child(
                            // Background torn-paper sawtooth band painted strictly inside DIFF_ROW_HEIGHT
                            canvas(
                                |_bounds, _window, _cx| (),
                                move |bounds: Bounds<Pixels>, _, window, _cx| {
                                    paint_torn_paper_band(bounds, fold_bg, fold_edge, window);
                                },
                            )
                            .absolute()
                            .inset_0(),
                        )
                        .child(
                            div()
                                .relative()
                                .size_full()
                                .px(px(12.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .text_xs()
                                .text_color(t.text_muted)
                                // Left: enclosing function / scope context (truncated cleanly before center controls)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .font_family(MONO_FONT_FAMILY)
                                        .text_xs()
                                        .text_color(t.text)
                                        .when_some(context_header, |el, ctx| el.child(ctx)),
                                )
                                // Center: unchanged line count & incremental expand controls
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(t.text_muted)
                                                .child(format!("⋯  {hidden_lines} unchanged lines")),
                                        )
                                        .child(div().text_color(t.text_dim).child("·"))
                                        .child(
                                            fold_link(
                                                SharedString::from(format!("fold-up-{segment_idx}")),
                                                "↑ +20",
                                                &t,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    if let Some(af) = this.active_file.as_mut() {
                                                        af.fold.expand_down(segment_idx, 20);
                                                    }
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                        .child(
                                            fold_link(
                                                SharedString::from(format!(
                                                    "fold-all-{segment_idx}"
                                                )),
                                                "Expand all",
                                                &t,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    if let Some(af) = this.active_file.as_mut() {
                                                        af.fold.expand_segment(segment_idx);
                                                    }
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                        .child(
                                            fold_link(
                                                SharedString::from(format!("fold-dn-{segment_idx}")),
                                                "↓ +20",
                                                &t,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    if let Some(af) = this.active_file.as_mut() {
                                                        af.fold.expand_up(segment_idx, 20);
                                                    }
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                        .child(div().text_color(t.text_muted).child("⋯")),
                                )
                                // Right: symmetric spacer keeping expand controls centered over the divider
                                .child(div().flex_1().min_w_0()),
                        )
                        .into_any_element(),
                )
            }
            DisplayRow::Aligned(aligned_idx) => {
                let aligned = td.rows.get(aligned_idx.0)?;
                let active_hunk = af
                    .active_hunk_index
                    .and_then(|idx| td.hunks.get(idx));
                let active_hunk_pos = active_hunk.and_then(|h| {
                    let start = h.start_row.0;
                    let end = h.end_row();
                    if aligned_idx.0 >= start && aligned_idx.0 < end {
                        Some((aligned_idx.0 == start, aligned_idx.0 + 1 == end))
                    } else {
                        None
                    }
                });
                Some(
                    self.render_aligned_row(aligned, af, active_hunk_pos, cx)
                        .into_any_element(),
                )
            }
        }
    }

    fn render_aligned_row(
        &self,
        row: &AlignedRow,
        af: &ActiveFileState,
        active_hunk_pos: Option<(bool, bool)>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme;
        let (left_sign, right_sign) = row.kind.gutter_markers();
        let is_active_hunk = active_hunk_pos.is_some();
        let is_first_active = active_hunk_pos.is_some_and(|(first, _)| first);
        let is_last_active = active_hunk_pos.is_some_and(|(_, last)| last);
        let aligned_idx = row.index;

        let left_bg = match (&row.left, row.kind) {
            (None, _) => t.row_filler_bg,
            (Some(_), AlignedRowKind::Deleted) => t.row_deleted_bg,
            (Some(_), AlignedRowKind::Modified) => t.row_modified_left_bg,
            _ => t.panel_bg,
        };
        let right_bg = match (&row.right, row.kind) {
            (None, _) => t.row_filler_bg,
            (Some(_), AlignedRowKind::Added) => t.row_added_bg,
            (Some(_), AlignedRowKind::Modified) => t.row_modified_right_bg,
            _ => t.panel_bg,
        };

        // Resolve lazy intraline spans on demand for deferred modified rows (cached per row).
        let cached_pair = if row.intraline_pending
            && let (Some(l), Some(r)) = (row.left.as_ref(), row.right.as_ref())
        {
            let mut cache = af.intraline_cache.borrow_mut();
            let entry = cache.entry(row.index).or_insert_with(|| {
                match compute_intraline_spans_bounded(
                    &l.text,
                    &r.text,
                    self.diff_options.max_intraline_line_bytes,
                ) {
                    Some(spans) => spans,
                    None => {
                        af.lazy_intraline_skipped_long_line.set(true);
                        (Vec::new(), Vec::new())
                    }
                }
            });
            Some(entry.clone())
        } else {
            None
        };
        let left_intra = cached_pair
            .as_ref()
            .map(|(l, _)| l.as_slice())
            .or_else(|| row.left.as_ref().map(|l| l.intraline.as_slice()))
            .unwrap_or(&[]);
        let right_intra = cached_pair
            .as_ref()
            .map(|(_, r)| r.as_slice())
            .or_else(|| row.right.as_ref().map(|r| r.intraline.as_slice()))
            .unwrap_or(&[]);

        let left_cell = render_side_cell(
            row.left.as_ref(),
            left_intra,
            Side::Left,
            row.index,
            row.kind,
            left_sign,
            left_bg,
            is_active_hunk,
            self.syntax_intensity,
            af,
            &t,
            self.horizontal_offset_chars,
        );
        let right_cell = render_side_cell(
            row.right.as_ref(),
            right_intra,
            Side::Right,
            row.index,
            row.kind,
            right_sign,
            right_bg,
            is_active_hunk,
            self.syntax_intensity,
            af,
            &t,
            self.horizontal_offset_chars,
        );

        let rail_bg = if is_active_hunk { t.accent } else { left_bg };
        let divider_bg = if is_active_hunk { t.accent } else { t.border };

        div()
            .id(("diff-row", aligned_idx.0))
            .w_full()
            .h(px(DIFF_ROW_HEIGHT))
            .relative()
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .when(row.kind != AlignedRowKind::Unchanged, |el| {
                el.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.focus_hunk_at_row(aligned_idx, cx);
                    }),
                )
            })
            // 3 px active hunk left rail (reserved on all rows to keep text alignment rock-solid)
            .child(div().w(px(3.0)).h_full().flex_shrink_0().bg(rail_bg))
            .child(left_cell)
            .child(div().w(px(1.0)).h_full().bg(divider_bg))
            .child(right_cell)
            // Subtle 1 px top/bottom frame around the active hunk (absolute overlay -> zero height shift)
            .when(is_first_active, |el| {
                el.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(1.0))
                        .bg(t.accent)
                        .opacity(0.6),
                )
            })
            .when(is_last_active, |el| {
                el.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .h(px(1.0))
                        .bg(t.accent)
                        .opacity(0.6),
                )
            })
    }

    /// Custom-painted interactive vertical overview change bar (`FR-10`).
    fn render_overview_bar(
        &self,
        bands: Vec<diffed_core::OverviewBand>,
        total_aligned: usize,
        active_hunk_index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme;
        let bar_bg = t.sidebar_bg;
        let border = t.border;
        let c_add = t.gutter_added;
        let c_del = t.gutter_deleted;
        let c_mod = t.gutter_modified;
        let c_accent = t.accent;

        div()
            .id("overview-change-bar")
            .w(px(14.0))
            .flex_shrink_0()
            .h_full()
            .bg(bar_bg)
            .border_l_1()
            .border_color(border)
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if total_aligned == 0 {
                        return;
                    }
                    let viewport_h = f32::from(window.viewport_size().height).max(1.0);
                    let ratio = (f32::from(event.position.y) / viewport_h).clamp(0.0, 1.0);
                    let target_row = AlignedRowIndex(
                        ((ratio * total_aligned as f32) as usize).min(total_aligned - 1),
                    );
                    if let Some(af) = this.active_file.as_mut() {
                        if let FileDiffBody::Text(td) = &af.body
                            && let Some(h_idx) = hunk_index_for_row(&td.hunks, target_row)
                        {
                            af.active_hunk_index = Some(h_idx);
                        }
                        if let Some(disp) = af.fold.aligned_to_display(target_row) {
                            this.stop_smooth_scroll();
                            this.diff_scroll
                                .scroll_to_item(disp.0, ScrollStrategy::Center);
                        }
                    }
                    cx.notify();
                }),
            )
            .child(
                canvas(
                    |_bounds, _window, _cx| (),
                    move |bounds: Bounds<Pixels>, _, window, _cx| {
                        let h = f32::from(bounds.size.height);
                        let w = f32::from(bounds.size.width);
                        for (ix, band) in bands.iter().enumerate() {
                            let y0 = f32::from(bounds.origin.y) + band.start_ratio * h;
                            let band_h = ((band.end_ratio - band.start_ratio) * h).max(3.0);
                            let color = match band.kind {
                                AlignedRowKind::Added => c_add,
                                AlignedRowKind::Deleted => c_del,
                                AlignedRowKind::Modified => c_mod,
                                AlignedRowKind::Unchanged => continue,
                            };
                            let is_active = active_hunk_index == Some(ix);
                            if is_active {
                                // Full-width accent highlight behind the active hunk band.
                                let active_quad = Bounds::new(
                                    point(bounds.origin.x, px((y0 - 1.0).max(f32::from(bounds.origin.y)))),
                                    size(px(w), px(band_h.max(5.0) + 2.0)),
                                );
                                window.paint_quad(fill(active_quad, c_accent));
                            }
                            let quad_bounds = Bounds::new(
                                point(px(f32::from(bounds.origin.x) + 3.0), px(y0)),
                                size(px((w - 6.0).max(2.0)), px(band_h)),
                            );
                            window.paint_quad(fill(quad_bounds, color));
                        }
                    },
                )
                .size_full(),
            )
    }

    fn render_target_picker_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let has_repo = self.effective_repo_root().is_some();
        let active_tab = if has_repo {
            self.picker_tab
        } else {
            PickerTab::Files
        };
        let active_pending_scope = match &self.target {
            Some(ComparisonTarget::GitPending { scope, .. }) => Some(*scope),
            _ => None,
        };
        let tag_count = self
            .picker_refs
            .iter()
            .filter(|r| r.kind == GitRefKind::Tag)
            .count();
        let branch_count = self
            .picker_refs
            .iter()
            .filter(|r| r.kind == GitRefKind::LocalBranch)
            .count();
        let refs_tab_label = if !self.picker_loading && (tag_count > 0 || branch_count > 0) {
            format!("Tags & Branches ({})", tag_count + branch_count)
        } else {
            "Tags & Branches".to_string()
        };
        let commits_tab_label = if !self.picker_loading && !self.picker_recent_commits.is_empty() {
            format!("Commits ({})", self.picker_recent_commits.len())
        } else {
            "Commits".to_string()
        };

        div()
            .id("target-picker-backdrop")
            .absolute()
            .inset_0()
            .bg(gpui::rgba(0x00000088))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.picker_open = false;
                    this.active_input = ActiveInput::None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("target-picker-card")
                    .w(px(680.0))
                    .max_h(px(620.0))
                    .p(px(16.0))
                    .rounded(px(8.0))
                    .bg(t.elevated_bg)
                    .border_1()
                    .border_color(t.border_strong)
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // Modal title row
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(t.text)
                                    .child("Switch Comparison Target"),
                            )
                            .child(
                                ghost_button("picker-close", "Esc", false, &t).on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_open = false;
                                        this.active_input = ActiveInput::None;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    // Pinned compact Git Pending Changes strip (when a Git repo is available)
                    .when(has_repo, |el| {
                        el.child(
                            div()
                                .w_full()
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(t.panel_bg)
                                .border_1()
                                .border_color(t.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.text_muted)
                                        .child("Pending Changes"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(
                                            segment_pill(
                                                "pick-all",
                                                "All Pending",
                                                active_pending_scope
                                                    == Some(PendingScope::AllPending),
                                                &t,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    this.set_pending_scope(
                                                        PendingScope::AllPending,
                                                        window,
                                                        cx,
                                                    )
                                                }),
                                            ),
                                        )
                                        .child(
                                            segment_pill(
                                                "pick-unstaged",
                                                "Unstaged",
                                                active_pending_scope
                                                    == Some(PendingScope::Unstaged),
                                                &t,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    this.set_pending_scope(
                                                        PendingScope::Unstaged,
                                                        window,
                                                        cx,
                                                    )
                                                }),
                                            ),
                                        )
                                        .child(
                                            segment_pill(
                                                "pick-staged",
                                                "Staged",
                                                active_pending_scope == Some(PendingScope::Staged),
                                                &t,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    this.set_pending_scope(
                                                        PendingScope::Staged,
                                                        window,
                                                        cx,
                                                    )
                                                }),
                                            ),
                                        ),
                                ),
                        )
                    })
                    // Tab bar
                    .child(
                        div()
                            .w_full()
                            .border_b_1()
                            .border_color(t.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .when(has_repo, |el| {
                                el.child(
                                    picker_tab_button(
                                        "picker-tab-commits",
                                        &commits_tab_label,
                                        active_tab == PickerTab::Commits,
                                        &t,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.select_picker_tab(PickerTab::Commits, cx);
                                        }),
                                    ),
                                )
                                .child(
                                    picker_tab_button(
                                        "picker-tab-refs",
                                        &refs_tab_label,
                                        active_tab == PickerTab::Refs,
                                        &t,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.select_picker_tab(PickerTab::Refs, cx);
                                        }),
                                    ),
                                )
                            })
                            .child(
                                picker_tab_button(
                                    "picker-tab-files",
                                    "Files & Folders",
                                    active_tab == PickerTab::Files,
                                    &t,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.select_picker_tab(PickerTab::Files, cx);
                                    }),
                                ),
                            ),
                    )
                    // Active tab body
                    .child(match active_tab {
                        PickerTab::Commits => self.render_picker_commits_tab(cx).into_any_element(),
                        PickerTab::Refs => self.render_picker_refs_tab(cx).into_any_element(),
                        PickerTab::Files => self.render_picker_files_tab(cx).into_any_element(),
                    })
                    // Shared manual Git revision/range footer on Git tabs
                    .when(has_repo && active_tab != PickerTab::Files, |el| {
                        let has_spec = !self.picker_git_spec.trim().is_empty();
                        el.child(
                            div()
                                .w_full()
                                .pt(px(8.0))
                                .border_t_1()
                                .border_color(t.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(t.text_dim)
                                        .child("Rev / Range"),
                                )
                                .child(
                                    picker_input_box(
                                        "picker-git-input",
                                        &self.picker_git_spec,
                                        "Manual spec: HEAD, v1.0..v2.0, main...HEAD, or commit SHA…",
                                        self.active_input == ActiveInput::PickerGitSpec,
                                        &t,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.active_input = ActiveInput::PickerGitSpec;
                                            cx.notify();
                                        }),
                                    ),
                                )
                                .child(
                                    primary_review_button("picker-git-go", "Open", has_spec, &t)
                                        .when(has_spec, |btn| {
                                            btn.on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    this.submit_picker_git_spec(window, cx)
                                                }),
                                            )
                                        }),
                                ),
                        )
                    }),
            )
    }

    fn render_picker_commits_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let badges_map = commit_ref_badges_map(&self.picker_refs);
        let filtered_indices = filter_picker_commits(
            &self.picker_recent_commits,
            &badges_map,
            &self.picker_commit_filter,
        );
        let filtered_count = filtered_indices.len();
        let anchor_ix = self.picker_range_anchor;
        let anchor_msg = match anchor_ix.and_then(|ix| self.picker_recent_commits.get(ix)) {
            Some(c) => format!(
                "Inclusive range start: {} — click another commit to review all commits between them",
                c.short_id
            ),
            None => {
                "Click a commit to inspect it • Shift-click two commits for an inclusive range"
                    .to_string()
            }
        };
        let commits_snapshot = self.picker_recent_commits.clone();
        let has_filter = !self.picker_commit_filter.is_empty();

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            // Commit filter input
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        picker_input_box(
                            "picker-commit-filter",
                            &self.picker_commit_filter,
                            "Filter commits by message, hash, author, or tag/branch…",
                            self.active_input == ActiveInput::PickerCommitFilter,
                            &t,
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.active_input = ActiveInput::PickerCommitFilter;
                                cx.notify();
                            }),
                        ),
                    )
                    .when(has_filter, |el| {
                        el.child(
                            ghost_button("picker-commit-filter-clear", "Clear", false, &t)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_commit_filter.clear();
                                        this.active_input = ActiveInput::PickerCommitFilter;
                                        cx.notify();
                                    }),
                                ),
                        )
                    }),
            )
            // Hint / anchor bar
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(if anchor_ix.is_some() {
                                t.accent
                            } else {
                                t.text_dim
                            })
                            .child(anchor_msg),
                    )
                    .when(anchor_ix.is_some(), |inner| {
                        inner.child(
                            ghost_button("picker-cancel-range", "Cancel", false, &t)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_range_anchor = None;
                                        cx.notify();
                                    }),
                                ),
                        )
                    })
                    .when(anchor_ix.is_none() && !self.picker_loading, |inner| {
                        inner.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(t.text_dim)
                                .child(format!(
                                    "{filtered_count} commit{}",
                                    if filtered_count == 1 { "" } else { "s" }
                                )),
                        )
                    }),
            )
            // Scrollable virtualized commits list
            .child(
                div()
                    .h(px(268.0))
                    .w_full()
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(t.border)
                    .bg(t.panel_bg)
                    .overflow_hidden()
                    .child(if self.picker_loading && self.picker_recent_commits.is_empty() {
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(t.text_dim)
                            .child("Loading commits…")
                            .into_any_element()
                    } else if filtered_count == 0 {
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(t.text_dim)
                            .child(if self.picker_recent_commits.is_empty() {
                                "No commits found on HEAD."
                            } else {
                                "No commits match your filter."
                            })
                            .into_any_element()
                    } else {
                        uniform_list(
                            "picker-commits-list",
                            filtered_count,
                            cx.processor(move |_this, range: Range<usize>, _window, cx| {
                                range
                                    .filter_map(|row_ix| {
                                        let orig_ix = *filtered_indices.get(row_ix)?;
                                        let commit = commits_snapshot.get(orig_ix)?;
                                        let is_anchor = anchor_ix == Some(orig_ix);
                                        let badges = badges_map
                                            .get(&commit.id)
                                            .map(Vec::as_slice)
                                            .unwrap_or(&[]);
                                        let visible_badges: Vec<(String, GitRefKind)> =
                                            badges.iter().take(2).cloned().collect();
                                        let extra_badges = badges.len().saturating_sub(2);
                                        let hover_bg = t.hover_bg;

                                        Some(
                                            div()
                                                .id(("pick-commit", orig_ix))
                                                .w_full()
                                                .h(px(28.0))
                                                .px(px(8.0))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.0))
                                                .bg(if is_anchor {
                                                    t.accent_bg
                                                } else {
                                                    t.panel_bg
                                                })
                                                .border_l_2()
                                                .border_color(if is_anchor {
                                                    t.accent
                                                } else {
                                                    t.panel_bg
                                                })
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(hover_bg))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(
                                                        move |this, ev: &MouseDownEvent, window, cx| {
                                                            let Some(repo_root) =
                                                                this.effective_repo_root()
                                                            else {
                                                                return;
                                                            };
                                                            if let Some(start_ix) =
                                                                this.picker_range_anchor.take()
                                                            {
                                                                if let Some(target) =
                                                                    build_inclusive_picker_target(
                                                                        repo_root,
                                                                        &this.picker_recent_commits,
                                                                        start_ix,
                                                                        orig_ix,
                                                                    )
                                                                {
                                                                    this.set_target(
                                                                        target, true, window, cx,
                                                                    );
                                                                }
                                                            } else if ev.modifiers.shift {
                                                                this.picker_range_anchor =
                                                                    Some(orig_ix);
                                                                cx.notify();
                                                            } else if let Some(c) =
                                                                this.picker_recent_commits
                                                                    .get(orig_ix)
                                                            {
                                                                let rev_spec = c.id.clone();
                                                                this.set_target(
                                                                    ComparisonTarget::GitCommit {
                                                                        repo_root,
                                                                        rev_spec,
                                                                    },
                                                                    true,
                                                                    window,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    ),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .font_family(MONO_FONT_FAMILY)
                                                        .text_xs()
                                                        .text_color(t.accent)
                                                        .child(commit.short_id.clone()),
                                                )
                                                .children(visible_badges.into_iter().map(
                                                    |(name, kind)| {
                                                        let color = ref_kind_color(kind, &t);
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(5.0))
                                                            .py(px(1.0))
                                                            .rounded(px(3.0))
                                                            .bg(t.toolbar_bg)
                                                            .border_1()
                                                            .border_color(t.border)
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(color)
                                                            .child(name)
                                                    },
                                                ))
                                                .when(extra_badges > 0, |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_xs()
                                                            .text_color(t.text_dim)
                                                            .child(format!("+{extra_badges}")),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_xs()
                                                        .text_color(t.text)
                                                        .child(commit.subject.clone()),
                                                )
                                                .when(is_anchor, |inner| {
                                                    inner.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(5.0))
                                                            .rounded(px(3.0))
                                                            .bg(t.accent_bg)
                                                            .text_xs()
                                                            .text_color(t.accent)
                                                            .child("Start"),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_xs()
                                                        .text_color(t.text_dim)
                                                        .child(commit.author.clone()),
                                                ),
                                        )
                                    })
                                    .collect()
                            }),
                        )
                        .track_scroll(&self.picker_commits_scroll)
                        .size_full()
                        .into_any_element()
                    }),
            )
    }

    fn render_picker_refs_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let filtered_refs: Vec<GitRefInfo> = filter_picker_refs(
            &self.picker_refs,
            self.picker_ref_scope,
            &self.picker_ref_filter,
        )
        .into_iter()
        .cloned()
        .collect();
        let filtered_count = filtered_refs.len();
        let tags_count = self
            .picker_refs
            .iter()
            .filter(|r| r.kind == GitRefKind::Tag)
            .count();
        let local_count = self
            .picker_refs
            .iter()
            .filter(|r| r.kind == GitRefKind::LocalBranch)
            .count();
        let remote_count = self
            .picker_refs
            .iter()
            .filter(|r| r.kind == GitRefKind::RemoteBranch)
            .count();

        let base_ref = self.picker_ref_base.clone();
        let target_ref = self.picker_ref_target.clone();
        let base_full = base_ref.as_ref().map(|r| r.full_name.clone());
        let target_full = target_ref.as_ref().map(|r| r.full_name.clone());
        let same_ref = base_full.is_some() && base_full == target_full;
        let can_compare = self.can_submit_picker_refs();
        let active_slot = self.picker_ref_active_slot;
        let semantics = self.picker_ref_semantics;
        let has_filter = !self.picker_ref_filter.is_empty();

        let slot_hint = if same_ref {
            "Choose two different refs to compare."
        } else if active_slot == RefSlot::Base {
            "Picking Base (left) — click a tag or branch below"
        } else if can_compare {
            "Picking Target (right) — click a ref below, or click Compare / press Enter"
        } else {
            "Picking Target (right) — click a tag or branch below"
        };

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            // Base -> Target slot builder bar
            .child(
                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(t.panel_bg)
                    .border_1()
                    .border_color(t.border)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            // Base slot
                            .child(
                                ref_slot_button(
                                    "picker-slot-base",
                                    "BASE",
                                    base_ref.as_ref(),
                                    "Pick base tag / branch…",
                                    active_slot == RefSlot::Base,
                                    &t,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_ref_active_slot = RefSlot::Base;
                                        cx.notify();
                                    }),
                                ),
                            )
                            // Two-dot (..) vs Three-dot (...) toggle
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .p(px(2.0))
                                    .rounded(px(5.0))
                                    .bg(t.sidebar_bg)
                                    .border_1()
                                    .border_color(t.border)
                                    .gap(px(2.0))
                                    .child(
                                        segment_pill(
                                            "picker-sem-twodot",
                                            "..",
                                            semantics == RangeSemantics::TwoDot,
                                            &t,
                                        )
                                        .font_family(MONO_FONT_FAMILY)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.picker_ref_semantics = RangeSemantics::TwoDot;
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .child(
                                        segment_pill(
                                            "picker-sem-threedot",
                                            "...",
                                            semantics == RangeSemantics::ThreeDot,
                                            &t,
                                        )
                                        .font_family(MONO_FONT_FAMILY)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.picker_ref_semantics =
                                                    RangeSemantics::ThreeDot;
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            // Target slot
                            .child(
                                ref_slot_button(
                                    "picker-slot-target",
                                    "TARGET",
                                    target_ref.as_ref(),
                                    "Pick target ref…",
                                    active_slot == RefSlot::Target,
                                    &t,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_ref_active_slot = RefSlot::Target;
                                        cx.notify();
                                    }),
                                ),
                            )
                            // Swap Base <-> Target
                            .child(
                                ghost_button("picker-ref-swap", "⇄", false, &t).on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.swap_picker_refs(cx);
                                    }),
                                ),
                            )
                            // Compare CTA
                            .child(
                                primary_review_button(
                                    "picker-ref-compare",
                                    "Compare",
                                    can_compare,
                                    &t,
                                )
                                .when(can_compare, |btn| {
                                    btn.on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.submit_picker_refs(window, cx);
                                        }),
                                    )
                                }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if same_ref {
                                        t.warning_fg
                                    } else {
                                        t.text_dim
                                    })
                                    .child(slot_hint),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(t.text_dim)
                                    .child(if semantics == RangeSemantics::TwoDot {
                                        ".. direct tree diff"
                                    } else {
                                        "... merge-base diff"
                                    }),
                            ),
                    ),
            )
            // Filter input + scope pills
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        picker_input_box(
                            "picker-ref-filter",
                            &self.picker_ref_filter,
                            "Filter tags & branches by name, hash, or message…",
                            self.active_input == ActiveInput::PickerRefFilter,
                            &t,
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.active_input = ActiveInput::PickerRefFilter;
                                cx.notify();
                            }),
                        ),
                    )
                    .when(has_filter, |el| {
                        el.child(
                            ghost_button("picker-ref-filter-clear", "Clear", false, &t)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_ref_filter.clear();
                                        this.active_input = ActiveInput::PickerRefFilter;
                                        cx.notify();
                                    }),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .p(px(2.0))
                            .rounded(px(5.0))
                            .bg(t.panel_bg)
                            .border_1()
                            .border_color(t.border)
                            .gap(px(2.0))
                            .child(
                                segment_pill(
                                    "ref-scope-all",
                                    "All",
                                    self.picker_ref_scope == RefFilterScope::All,
                                    &t,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_ref_scope = RefFilterScope::All;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                segment_pill(
                                    "ref-scope-tags",
                                    &format!("Tags ({tags_count})"),
                                    self.picker_ref_scope == RefFilterScope::Tags,
                                    &t,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_ref_scope = RefFilterScope::Tags;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                segment_pill(
                                    "ref-scope-local",
                                    &format!("Local ({local_count})"),
                                    self.picker_ref_scope == RefFilterScope::Local,
                                    &t,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_ref_scope = RefFilterScope::Local;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                segment_pill(
                                    "ref-scope-remote",
                                    &format!("Remote ({remote_count})"),
                                    self.picker_ref_scope == RefFilterScope::Remote,
                                    &t,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.picker_ref_scope = RefFilterScope::Remote;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    ),
            )
            // Scrollable virtualized refs list
            .child(
                div()
                    .h(px(210.0))
                    .w_full()
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(t.border)
                    .bg(t.panel_bg)
                    .overflow_hidden()
                    .child(if self.picker_loading && self.picker_refs.is_empty() {
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(t.text_dim)
                            .child("Loading tags & branches…")
                            .into_any_element()
                    } else if filtered_count == 0 {
                        let empty_text = match self.picker_ref_scope {
                            RefFilterScope::Tags if tags_count == 0 => {
                                "No Git tags found in this repository."
                            }
                            RefFilterScope::Remote if remote_count == 0 => {
                                "No remote branches found in this repository."
                            }
                            _ => "No tags or branches match your filter.",
                        };
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(t.text_dim)
                            .child(empty_text)
                            .into_any_element()
                    } else {
                        uniform_list(
                            "picker-refs-list",
                            filtered_count,
                            cx.processor(move |_this, range: Range<usize>, _window, cx| {
                                range
                                    .filter_map(|ix| {
                                        let r = filtered_refs.get(ix)?.clone();
                                        let is_base = base_full.as_deref() == Some(&r.full_name);
                                        let is_target =
                                            target_full.as_deref() == Some(&r.full_name);
                                        let is_selected = is_base || is_target;
                                        let kind_color = ref_kind_color(r.kind, &t);
                                        let date_short: String =
                                            r.formatted_time.chars().take(10).collect();
                                        let hover_bg = t.hover_bg;
                                        let click_ref = r.clone();

                                        Some(
                                            div()
                                                .id(("pick-ref", ix))
                                                .w_full()
                                                .h(px(30.0))
                                                .px(px(8.0))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(7.0))
                                                .bg(if is_selected {
                                                    t.accent_bg
                                                } else {
                                                    t.panel_bg
                                                })
                                                .border_l_2()
                                                .border_color(if is_selected {
                                                    t.accent
                                                } else {
                                                    t.panel_bg
                                                })
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(hover_bg))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.select_picker_ref(
                                                            click_ref.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(50.0))
                                                        .flex_shrink_0()
                                                        .px(px(4.0))
                                                        .py(px(1.0))
                                                        .rounded(px(3.0))
                                                        .bg(t.toolbar_bg)
                                                        .border_1()
                                                        .border_color(t.border)
                                                        .flex()
                                                        .justify_center()
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(kind_color)
                                                        .child(r.kind.badge()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .max_w(px(180.0))
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .font_family(MONO_FONT_FAMILY)
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(t.text)
                                                        .child(r.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .font_family(MONO_FONT_FAMILY)
                                                        .text_xs()
                                                        .text_color(t.text_dim)
                                                        .child(r.short_id.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_xs()
                                                        .text_color(t.text_muted)
                                                        .child(r.subject.clone()),
                                                )
                                                .when(is_base, |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(5.0))
                                                            .rounded(px(3.0))
                                                            .bg(t.accent_bg)
                                                            .text_xs()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(t.accent)
                                                            .child("Base"),
                                                    )
                                                })
                                                .when(is_target, |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(5.0))
                                                            .rounded(px(3.0))
                                                            .bg(t.accent_bg)
                                                            .text_xs()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(t.accent)
                                                            .child("Target"),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .font_family(MONO_FONT_FAMILY)
                                                        .text_xs()
                                                        .text_color(t.text_dim)
                                                        .child(date_short),
                                                ),
                                        )
                                    })
                                    .collect()
                            }),
                        )
                        .track_scroll(&self.picker_refs_scroll)
                        .size_full()
                        .into_any_element()
                    }),
            )
    }

    fn render_picker_files_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let can_compare =
            !self.picker_left_path.trim().is_empty() && !self.picker_right_path.trim().is_empty();

        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .py(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_muted)
                            .child("Left (Base) file or directory"),
                    )
                    .child(
                        picker_input_box(
                            "picker-left-input",
                            &self.picker_left_path,
                            "Left file or directory path…",
                            self.active_input == ActiveInput::PickerLeftPath,
                            &t,
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.active_input = ActiveInput::PickerLeftPath;
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_muted)
                            .child("Right (Target) file or directory"),
                    )
                    .child(
                        picker_input_box(
                            "picker-right-input",
                            &self.picker_right_path,
                            "Right file or directory path…",
                            self.active_input == ActiveInput::PickerRightPath,
                            &t,
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.active_input = ActiveInput::PickerRightPath;
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                ghost_button("picker-paths-swap", "⇄ Swap Sides", false, &t)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.swap_picker_paths(cx);
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.text_dim)
                                    .child("Tab switches fields • Enter compares"),
                            ),
                    )
                    .child(
                        primary_review_button("picker-paths-go", "Compare", can_compare, &t)
                            .when(can_compare, |btn| {
                                btn.on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.submit_picker_paths(window, cx)
                                    }),
                                )
                            }),
                    ),
            )
    }

    fn current_help_context(&self) -> HelpContext {
        let is_image = self.is_viewing_image();
        let is_svg = self.active_file.as_ref().is_some_and(|af| af.svg_toggleable);
        let is_range = matches!(self.target, Some(ComparisonTarget::GitRange { .. }));
        let is_single_file = self
            .target
            .as_ref()
            .is_some_and(|tgt| tgt.is_single_file());
        HelpContext {
            is_image,
            is_svg,
            is_range,
            is_single_file,
        }
    }

    fn render_help_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let help_ctx = self.current_help_context();
        let context_label = help_ctx.mode_label();
        let (left_sections, right_sections) = build_shortcut_sections(help_ctx);

        let render_section = |section: ShortcutSection, t: &UiTheme| {
            let accent = t.accent;
            let accent_bg = t.accent_bg;
            let border = t.border;
            let text_dim = t.text_dim;
            let text_muted = t.text_muted;
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .pb(px(4.0))
                        .border_b_1()
                        .border_color(border)
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if section.highlighted { accent } else { text_dim })
                                .child(section.title),
                        )
                        .when(section.highlighted, |el| {
                            el.child(
                                div()
                                    .px(px(5.0))
                                    .rounded(px(3.0))
                                    .bg(accent_bg)
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(accent)
                                    .child("Active"),
                            )
                        }),
                )
                .children(section.items.into_iter().map(move |item| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .py(px(1.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(text_muted)
                                .child(item.description),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .children(item.keys.into_iter().map(|k| kbd_badge(k, t))),
                        )
                }))
        };

        div()
            .id("help-modal-backdrop")
            .absolute()
            .inset_0()
            .bg(gpui::rgba(0x00000088))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.help_open = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("help-modal-card")
                    .w(px(700.0))
                    .max_h(px(620.0))
                    .p(px(16.0))
                    .rounded(px(8.0))
                    .bg(t.elevated_bg)
                    .border_1()
                    .border_color(t.border_strong)
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // Header row
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(t.text)
                                            .child("Keyboard Shortcuts"),
                                    )
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(t.accent_bg)
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(t.accent)
                                            .child(context_label),
                                    ),
                            )
                            .child(
                                ghost_button("help-close", "Esc / ?", false, &t).on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.help_open = false;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    // Two-column contextual shortcut grid
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(20.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(14.0))
                                    .children(
                                        left_sections
                                            .into_iter()
                                            .map(|sec| render_section(sec, &t)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(14.0))
                                    .children(
                                        right_sections
                                            .into_iter()
                                            .map(|sec| render_section(sec, &t)),
                                    ),
                            ),
                    )
                    // Footer hint
                    .child(
                        div()
                            .pt(px(8.0))
                            .border_t_1()
                            .border_color(t.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .text_color(t.text_dim)
                            .child("Single-letter keys pause automatically while typing or inside modals.")
                            .child("Press ? or Esc to close"),
                    ),
            )
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let show_sidebar = !self
            .target
            .as_ref()
            .is_some_and(|tgt| tgt.is_single_file());
        let nav_mode = self.active_input == ActiveInput::None
            && !self.picker_open
            && !self.help_open
            && !self.view_menu_open;

        let inner = div()
            .key_context(if nav_mode { "Workspace Nav" } else { "Workspace" })
            .track_focus(&self.focus_handle)
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(t.window_bg)
            .text_color(t.text)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_key_up(cx.listener(Self::handle_key_up))
            .on_action(cx.listener(|this, _: &NextHunk, _, cx| this.jump_hunk(1, cx)))
            .on_action(cx.listener(|this, _: &PrevHunk, _, cx| this.jump_hunk(-1, cx)))
            .on_action(cx.listener(|this, _: &FirstHunk, _, cx| this.jump_hunk_edge(true, cx)))
            .on_action(cx.listener(|this, _: &LastHunk, _, cx| this.jump_hunk_edge(false, cx)))
            .on_action(cx.listener(|this, _: &NextFile, _, cx| this.step_file(1, cx)))
            .on_action(cx.listener(|this, _: &PrevFile, _, cx| this.step_file(-1, cx)))
            .on_action(cx.listener(|this, _: &NextCommit, window, cx| {
                this.step_range_commit(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PrevCommit, window, cx| {
                this.step_range_commit(-1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleReviewed, _, cx| {
                this.toggle_active_file_reviewed(cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleHideReviewed, _, cx| {
                this.toggle_hide_reviewed(cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleFileTree, _, cx| this.toggle_file_tree(cx)))
            .on_action(cx.listener(|this, _: &OpenSearch, _, cx| this.open_search(cx)))
            .on_action(cx.listener(|this, _: &NextSearchMatch, _, cx| this.step_search(true, cx)))
            .on_action(cx.listener(|this, _: &PrevSearchMatch, _, cx| this.step_search(false, cx)))
            .on_action(cx.listener(|this, _: &OpenTargetPicker, _, cx| {
                this.open_target_picker(cx)
            }))
            .on_action(cx.listener(|this, _: &FocusFileFilter, _, cx| {
                this.view_menu_open = false;
                this.help_open = false;
                this.picker_open = false;
                this.active_input = ActiveInput::FileFilter;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Reload, _, cx| this.reload_snapshot(true, cx)))
            .on_action(cx.listener(|this, _: &ToggleFold, _, cx| this.toggle_fold(cx)))
            .on_action(cx.listener(|this, _: &CycleWhitespace, _, cx| this.cycle_whitespace(cx)))
            .on_action(cx.listener(|this, _: &CycleSyntaxIntensity, _, cx| {
                this.cycle_syntax_intensity(cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleTheme, _, cx| this.toggle_theme(cx)))
            .on_action(cx.listener(|this, _: &ToggleHelp, _, cx| this.toggle_help(cx)))
            .on_action(cx.listener(|this, _: &CloseOverlay, _, cx| {
                if this.help_open {
                    this.help_open = false;
                } else if this.view_menu_open {
                    this.view_menu_open = false;
                } else if this.picker_open {
                    this.picker_open = false;
                } else if this.search_open {
                    this.search_open = false;
                }
                this.active_input = ActiveInput::None;
                cx.notify();
            }))
            .on_action(cx.listener(|_, _: &QuitApp, window, _| {
                window.remove_window();
            }))
            // Single unified header bar (integrates Wayland CSD drag + min/max/close)
            .child(self.render_unified_header(window, cx))
            .when_some(self.error_banner.as_ref(), |el, err| {
                el.child(
                    div()
                        .w_full()
                        .px(px(12.0))
                        .py(px(6.0))
                        .bg(t.error_bg)
                        .border_b_1()
                        .border_color(t.border)
                        .text_xs()
                        .text_color(t.error_fg)
                        .child(err.clone()),
                )
            })
            .when_some(self.watch_warning.as_ref(), |el, warn| {
                el.child(
                    div()
                        .w_full()
                        .px(px(12.0))
                        .py(px(4.0))
                        .bg(t.warning_bg)
                        .border_b_1()
                        .border_color(t.border)
                        .text_xs()
                        .text_color(t.warning_fg)
                        .child(format!("{warn} — press F5 to reload manually.")),
                )
            })
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .when(show_sidebar, |el| el.child(self.render_sidebar(cx)))
                    .child(self.render_diff_pane(cx)),
            )
            .when(self.view_menu_open, |el| {
                el.child(self.render_view_menu_popover(cx))
            })
            .when(self.picker_open, |el| {
                el.child(self.render_target_picker_modal(cx))
            })
            .when(self.help_open, |el| el.child(self.render_help_modal(cx)));

        apply_csd_outer_frame(inner, t, window)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_side_cell(
    side_line: Option<&SideLine>,
    intraline_spans: &[ByteSpan],
    side: Side,
    aligned_row: AlignedRowIndex,
    row_kind: AlignedRowKind,
    gutter_sign: &'static str,
    bg: gpui::Rgba,
    is_active_hunk: bool,
    syntax_intensity: SyntaxIntensity,
    af: &ActiveFileState,
    t: &UiTheme,
    horiz_offset: usize,
) -> impl IntoElement {
    let sign_color = match gutter_sign {
        "+" => t.gutter_added,
        "-" => t.gutter_deleted,
        "~" => t.gutter_modified,
        _ => t.text_dim,
    };

    let (line_no_text, content_elem) = match side_line {
        None => (String::new(), div().flex_1().into_any_element()),
        Some(line) => {
            let line_idx = line.number.to_zero_based();
            let syntax_spans = match side {
                Side::Left => af
                    .highlighted
                    .left_lines
                    .get(line_idx)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                Side::Right => af
                    .highlighted
                    .right_lines
                    .get(line_idx)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            };
            let search_spans = af.search.spans_for(aligned_row, side);

            let slice_start = char_offset_to_byte(&line.text, horiz_offset);
            let display_str = &line.text[slice_start..];

            let styled = if display_str.is_empty() {
                div().flex_1().into_any_element()
            } else {
                let runs =
                    merge_styled_runs(&line.text, syntax_spans, intraline_spans, &search_spans);
                let highlights: Vec<(Range<usize>, HighlightStyle)> = runs
                    .into_iter()
                    .filter_map(|run| {
                        if run.range.end <= slice_start {
                            return None;
                        }
                        let s = run.range.start.saturating_sub(slice_start);
                        let e = run.range.end.saturating_sub(slice_start);
                        if s >= e {
                            return None;
                        }
                        let mut style = HighlightStyle::default();
                        if let Some(fg) = run.fg {
                            let strength = match syntax_intensity {
                                SyntaxIntensity::Off => 0.0,
                                SyntaxIntensity::Full => 1.0,
                                SyntaxIntensity::Muted => {
                                    if row_kind == AlignedRowKind::Unchanged {
                                        0.36
                                    } else {
                                        0.20
                                    }
                                }
                            };
                            if strength > 0.0 {
                                style.color = Some(blend_syntax_color(fg, t.text, strength));
                            }
                        }
                        if syntax_intensity != SyntaxIntensity::Off && run.bold {
                            style.font_weight = Some(FontWeight::BOLD);
                        }
                        if syntax_intensity != SyntaxIntensity::Off && run.italic {
                            style.font_style = Some(FontStyle::Italic);
                        }
                        if run.active_search_match {
                            style.background_color = Some(t.search_active_bg.into());
                        } else if run.search_match {
                            style.background_color = Some(t.search_match_bg.into());
                        } else if run.intraline {
                            style.background_color = Some(match side {
                                Side::Left => t.intra_deleted_bg.into(),
                                Side::Right => t.intra_added_bg.into(),
                            });
                        }
                        Some((s..e, style))
                    })
                    .collect();

                div()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .font_family(MONO_FONT_FAMILY)
                    .text_xs()
                    .text_color(t.text)
                    .child(StyledText::new(display_str.to_string()).with_highlights(highlights))
                    .into_any_element()
            };

            (line.number.to_string(), styled)
        }
    };

    div()
        .flex_1()
        .min_w_0()
        .h_full()
        .bg(bg)
        .flex()
        .flex_row()
        .items_center()
        .child(
            div()
                .w(px(46.0))
                .flex_shrink_0()
                .pr(px(6.0))
                .text_right()
                .font_family(MONO_FONT_FAMILY)
                .text_xs()
                .font_weight(if is_active_hunk {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if is_active_hunk { t.text } else { t.text_dim })
                .child(line_no_text),
        )
        .child(
            div()
                .w(px(16.0))
                .flex_shrink_0()
                .text_center()
                .font_family(MONO_FONT_FAMILY)
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(sign_color)
                .child(gutter_sign),
        )
        .child(content_elem)
}

/// Paints a torn-paper / sawtooth band strictly inside `bounds` (`DIFF_ROW_HEIGHT`) so
/// collapsed unchanged-line gaps look unmistakably like physical file discontinuities
/// without altering `uniform_list` row height.
fn paint_torn_paper_band(
    bounds: Bounds<Pixels>,
    fill_color: gpui::Rgba,
    edge_color: gpui::Rgba,
    window: &mut Window,
) {
    let x0 = f32::from(bounds.origin.x);
    let y0 = f32::from(bounds.origin.y);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 2.0 || h <= 6.0 {
        return;
    }

    let step = 8.0_f32;
    let amp = 2.5_f32;
    let top_hi = y0 + 0.5;
    let top_lo = y0 + 0.5 + amp;
    let bot_hi = y0 + h - 0.5 - amp;
    let bot_lo = y0 + h - 0.5;

    let steps = (w / step).ceil() as usize;

    // 1. Filled torn-paper polygon
    let mut fill_pb = PathBuilder::fill();
    fill_pb.move_to(point(px(x0), px(top_lo)));
    for i in 1..=steps {
        let x = (x0 + (i as f32) * step).min(x0 + w);
        let y = if i % 2 == 1 { top_hi } else { top_lo };
        fill_pb.line_to(point(px(x), px(y)));
    }
    fill_pb.line_to(point(px(x0 + w), px(bot_hi)));
    for i in (0..steps).rev() {
        let x = (x0 + (i as f32) * step).min(x0 + w);
        let y = if i % 2 == 1 { bot_lo } else { bot_hi };
        fill_pb.line_to(point(px(x), px(y)));
    }
    fill_pb.close();
    if let Ok(path) = fill_pb.build() {
        window.paint_path(path, fill_color);
    }

    // 2. Crisp 1 px stroke along top torn edge
    let mut top_stroke = PathBuilder::stroke(px(1.0));
    top_stroke.move_to(point(px(x0), px(top_lo)));
    for i in 1..=steps {
        let x = (x0 + (i as f32) * step).min(x0 + w);
        let y = if i % 2 == 1 { top_hi } else { top_lo };
        top_stroke.line_to(point(px(x), px(y)));
    }
    if let Ok(path) = top_stroke.build() {
        window.paint_path(path, edge_color);
    }

    // 3. Crisp 1 px stroke along bottom torn edge
    let mut bot_stroke = PathBuilder::stroke(px(1.0));
    bot_stroke.move_to(point(px(x0), px(bot_hi)));
    for i in 1..=steps {
        let x = (x0 + (i as f32) * step).min(x0 + w);
        let y = if i % 2 == 1 { bot_lo } else { bot_hi };
        bot_stroke.line_to(point(px(x), px(y)));
    }
    if let Ok(path) = bot_stroke.build() {
        window.paint_path(path, edge_color);
    }
}

fn char_offset_to_byte(s: &str, char_offset: usize) -> usize {
    if char_offset == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_offset)
        .map_or(s.len(), |(idx, _)| idx)
}

/// Low-chrome borderless header action button.
fn ghost_button(
    id: impl Into<gpui::ElementId>,
    label: &str,
    active: bool,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover = t.hover_bg;
    div()
        .id(id)
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .bg(if active { t.accent_bg } else { t.titlebar_bg })
        .text_xs()
        .text_color(if active { t.accent } else { t.text })
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(label.to_string())
}

/// Compact pill used inside segmented switches and the `View ▾` popover.
fn segment_pill(
    id: impl Into<gpui::ElementId>,
    label: &str,
    active: bool,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover = t.hover_bg;
    div()
        .id(id)
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(if active { t.accent_bg } else { t.panel_bg })
        .border_1()
        .border_color(if active { t.accent } else { t.border })
        .text_xs()
        .text_color(if active { t.accent } else { t.text_muted })
        .cursor_pointer()
        .hover(move |s| s.bg(hover).text_color(t.text))
        .child(label.to_string())
}

/// Primary call-to-action button (used sparingly for the focal review action).
fn primary_review_button(
    id: impl Into<gpui::ElementId>,
    label: &str,
    emphasized: bool,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover = t.hover_bg;
    div()
        .id(id)
        .px(px(10.0))
        .py(px(3.0))
        .rounded(px(4.0))
        .bg(if emphasized { t.accent_bg } else { t.panel_bg })
        .border_1()
        .border_color(if emphasized { t.accent } else { t.border })
        .text_xs()
        .font_weight(if emphasized {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if emphasized { t.accent } else { t.reviewed_fg })
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(label.to_string())
}

/// Compact borderless arrow control (disabled cleanly when `enabled == false`).
fn compact_nav_arrow(
    id: impl Into<gpui::ElementId>,
    glyph: &str,
    enabled: bool,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover = t.hover_bg;
    let base = div()
        .id(id)
        .w(px(22.0))
        .h(px(20.0))
        .rounded(px(4.0))
        .flex()
        .items_center()
        .justify_center()
        .text_xs();

    if !enabled {
        return base
            .text_color(t.text_dim)
            .opacity(0.35)
            .cursor_default()
            .child(glyph.to_string());
    }

    base.text_color(t.text_muted)
        .cursor_pointer()
        .hover(move |s| s.bg(hover).text_color(t.text))
        .child(glyph.to_string())
}

/// Whisper-quiet clickable text action inside inline fold separators.
fn fold_link(
    id: impl Into<gpui::ElementId>,
    label: &str,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover = t.hover_bg;
    let accent = t.accent;
    div()
        .id(id)
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(3.0))
        .text_xs()
        .text_color(t.text_muted)
        .cursor_pointer()
        .hover(move |s| s.bg(hover).text_color(accent))
        .child(label.to_string())
}

fn menu_action_row(
    id: impl Into<gpui::ElementId>,
    label: &str,
    shortcut: &str,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover = t.hover_bg;
    div()
        .id(id)
        .w_full()
        .px(px(6.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .text_xs()
        .text_color(t.text)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(label.to_string())
        .child(div().text_color(t.text_dim).child(shortcut.to_string()))
}

fn picker_input_box(
    id: impl Into<gpui::ElementId>,
    value: &str,
    placeholder: &str,
    active: bool,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_1()
        .min_w_0()
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(4.0))
        .bg(t.panel_bg)
        .border_1()
        .border_color(if active { t.accent } else { t.border })
        .flex()
        .items_center()
        .overflow_hidden()
        .whitespace_nowrap()
        .font_family(MONO_FONT_FAMILY)
        .text_xs()
        .text_color(if value.is_empty() { t.text_dim } else { t.text })
        .child(if value.is_empty() {
            placeholder.to_string()
        } else {
            value.to_string()
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HelpContext {
    is_image: bool,
    is_svg: bool,
    is_range: bool,
    is_single_file: bool,
}

impl HelpContext {
    fn mode_label(self) -> &'static str {
        if self.is_image && self.is_svg {
            "SVG Image View"
        } else if self.is_image {
            "Image Diff View"
        } else if self.is_range {
            "Commit Range Review"
        } else if self.is_single_file {
            "Single-File Diff"
        } else {
            "Multi-File Review"
        }
    }
}

struct ShortcutItem {
    keys: Vec<&'static str>,
    description: &'static str,
}

struct ShortcutSection {
    title: &'static str,
    highlighted: bool,
    items: Vec<ShortcutItem>,
}

fn kbd_badge(key: &str, t: &UiTheme) -> impl IntoElement {
    div()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(3.0))
        .bg(t.panel_bg)
        .border_1()
        .border_color(t.border_strong)
        .font_family(MONO_FONT_FAMILY)
        .text_xs()
        .text_color(t.text)
        .child(key.to_string())
}

/// Builds the contextual two-column shortcut catalog displayed by the `?` help modal.
fn build_shortcut_sections(ctx: HelpContext) -> (Vec<ShortcutSection>, Vec<ShortcutSection>) {
    let mod_find = if cfg!(target_os = "macos") { "⌘F" } else { "Ctrl+F" };
    let mod_picker = if cfg!(target_os = "macos") { "⌘P" } else { "Ctrl+P" };
    let mod_filter = if cfg!(target_os = "macos") { "⌘L" } else { "Ctrl+L" };
    let mod_prev_commit = if cfg!(target_os = "macos") { "⌘←" } else { "Ctrl+←" };
    let mod_next_commit = if cfg!(target_os = "macos") { "⌘→" } else { "Ctrl+→" };
    let mod_reload = if cfg!(target_os = "macos") { "⌘R" } else { "Ctrl+R" };
    let mod_quit = if cfg!(target_os = "macos") { "⌘Q" } else { "Ctrl+Q" };
    let mod_scroll = if cfg!(target_os = "macos") {
        "⌘+Scroll"
    } else {
        "Ctrl+Scroll"
    };

    let diff_nav = ShortcutSection {
        title: "DIFF NAVIGATION",
        highlighted: false,
        items: vec![
            ShortcutItem {
                keys: vec!["Alt+↓"],
                description: "Next diff hunk",
            },
            ShortcutItem {
                keys: vec!["Alt+↑"],
                description: "Previous diff hunk",
            },
            ShortcutItem {
                keys: vec!["Home", "g"],
                description: "First hunk",
            },
            ShortcutItem {
                keys: vec!["End", "G"],
                description: "Last hunk",
            },
            ShortcutItem {
                keys: vec!["↓", "↑"],
                description: "Scroll diff down / up",
            },
            ShortcutItem {
                keys: vec!["←", "→"],
                description: "Scroll diff left / right",
            },
            ShortcutItem {
                keys: vec!["PgDn", "PgUp"],
                description: "Scroll half-page down / up",
            },
            ShortcutItem {
                keys: vec!["/", mod_find],
                description: "Search within active diff",
            },
            ShortcutItem {
                keys: vec!["F3", "Shift+F3"],
                description: "Next / previous search match",
            },
        ],
    };

    let image_section = ShortcutSection {
        title: if ctx.is_svg {
            "IMAGE & SVG VIEW"
        } else {
            "IMAGE VIEW"
        },
        highlighted: ctx.is_image || ctx.is_svg,
        items: {
            let mut items = vec![
                ShortcutItem {
                    keys: vec!["+", "-", mod_scroll],
                    description: "Zoom both panes in / out",
                },
                ShortcutItem {
                    keys: vec!["0", "1"],
                    description: "Proportional Fit / 1:1 (100%)",
                },
                ShortcutItem {
                    keys: vec!["Arrows"],
                    description: "Pan zoomed image",
                },
                ShortcutItem {
                    keys: vec!["b"],
                    description: "Cycle backdrop (Check / Dark / Light)",
                },
            ];
            if ctx.is_svg {
                items.push(ShortcutItem {
                    keys: vec!["v"],
                    description: "Toggle SVG Image / XML Source view",
                });
            }
            items
        },
    };

    let commit_range_section = ShortcutSection {
        title: "COMMIT RANGE",
        highlighted: ctx.is_range,
        items: vec![
            ShortcutItem {
                keys: vec![">", mod_next_commit],
                description: "Next commit in range",
            },
            ShortcutItem {
                keys: vec!["<", mod_prev_commit],
                description: "Previous commit in range",
            },
        ],
    };

    let files_review = ShortcutSection {
        title: "FILES & REVIEW",
        highlighted: false,
        items: vec![
            ShortcutItem {
                keys: vec!["Alt+→"],
                description: "Next changed file",
            },
            ShortcutItem {
                keys: vec!["Alt+←"],
                description: "Previous changed file",
            },
            ShortcutItem {
                keys: vec!["r"],
                description: "Mark reviewed & advance",
            },
            ShortcutItem {
                keys: vec!["R"],
                description: "Hide / show reviewed files",
            },
            ShortcutItem {
                keys: vec!["x"],
                description: "Toggle Tree / Flat file list",
            },
            ShortcutItem {
                keys: vec!["f", mod_filter],
                description: "Focus file path filter",
            },
        ],
    };

    let view_general = ShortcutSection {
        title: "VIEW & GENERAL",
        highlighted: false,
        items: vec![
            ShortcutItem {
                keys: vec!["o", mod_picker],
                description: "Switch comparison target",
            },
            ShortcutItem {
                keys: vec!["z"],
                description: "Toggle unchanged context folding",
            },
            ShortcutItem {
                keys: vec!["w"],
                description: "Cycle whitespace mode",
            },
            ShortcutItem {
                keys: vec!["s"],
                description: "Cycle syntax color intensity",
            },
            ShortcutItem {
                keys: vec!["t"],
                description: "Toggle Dark / Light theme",
            },
            ShortcutItem {
                keys: vec!["F5", mod_reload],
                description: "Reload comparison target",
            },
            ShortcutItem {
                keys: vec!["?"],
                description: "Show / hide keyboard shortcuts",
            },
            ShortcutItem {
                keys: vec!["Esc", mod_quit],
                description: "Close overlay / quit diffed",
            },
        ],
    };

    let mut left = Vec::new();
    let mut right = Vec::new();

    if ctx.is_image || ctx.is_svg {
        left.push(image_section);
        left.push(diff_nav);
    } else {
        left.push(diff_nav);
    }

    if ctx.is_range {
        left.push(commit_range_section);
    }

    if !ctx.is_single_file {
        right.push(files_review);
    }
    right.push(view_general);

    (left, right)
}

fn picker_tab_button(
    id: impl Into<gpui::ElementId>,
    label: &str,
    active: bool,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover = t.hover_bg;
    let text = t.text;
    div()
        .id(id)
        .px(px(10.0))
        .py(px(6.0))
        .border_b_2()
        .border_color(if active { t.accent } else { t.elevated_bg })
        .text_xs()
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active { t.text } else { t.text_muted })
        .cursor_pointer()
        .hover(move |s| s.bg(hover).text_color(text))
        .child(label.to_string())
}

fn ref_slot_button(
    id: impl Into<gpui::ElementId>,
    slot_label: &str,
    selected: Option<&GitRefInfo>,
    placeholder: &str,
    active: bool,
    t: &UiTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover = t.hover_bg;
    let border_strong = t.border_strong;
    div()
        .id(id)
        .flex_1()
        .min_w_0()
        .h(px(36.0))
        .px(px(8.0))
        .rounded(px(5.0))
        .bg(if active { t.accent_bg } else { t.sidebar_bg })
        .border_1()
        .border_color(if active { t.accent } else { t.border })
        .flex()
        .flex_col()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| {
            if active {
                s
            } else {
                s.bg(hover).border_color(border_strong)
            }
        })
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if active { t.accent } else { t.text_dim })
                .child(slot_label.to_string()),
        )
        .child(match selected {
            Some(r) => {
                let kind_color = ref_kind_color(r.kind, t);
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(kind_color)
                            .child(r.kind.badge()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family(MONO_FONT_FAMILY)
                            .text_xs()
                            .text_color(t.text)
                            .child(r.name.clone()),
                    )
                    .into_any_element()
            }
            None => div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_xs()
                .text_color(t.text_dim)
                .child(placeholder.to_string())
                .into_any_element(),
        })
}

fn ref_kind_color(kind: GitRefKind, t: &UiTheme) -> gpui::Rgba {
    match kind {
        GitRefKind::Head => t.accent,
        GitRefKind::Tag => t.gutter_modified,
        GitRefKind::LocalBranch => t.gutter_added,
        GitRefKind::RemoteBranch => t.badge_renamed,
    }
}

/// Returns the cleanest unambiguous Git revision spec for `selected`.
/// Uses the short display name unless another ref shares that short name (e.g. a branch and a tag
/// both named `v1.0`), in which case it falls back to the canonical `full_name` (`refs/tags/...`).
fn disambiguated_ref_spec(selected: &GitRefInfo, all_refs: &[GitRefInfo]) -> String {
    if selected.kind == GitRefKind::Head {
        return "HEAD".to_string();
    }
    let collisions = all_refs
        .iter()
        .filter(|r| r.name == selected.name && r.full_name != selected.full_name)
        .count();
    if collisions > 0 {
        selected.full_name.clone()
    } else {
        selected.name.clone()
    }
}

/// Finds a loaded [`GitRefInfo`] matching either a canonical or short revision spec string.
fn find_ref_matching_spec(refs: &[GitRefInfo], spec: &str) -> Option<GitRefInfo> {
    refs.iter()
        .find(|r| r.full_name == spec)
        .or_else(|| refs.iter().find(|r| r.name == spec))
        .cloned()
}

/// Filters loaded Git refs by scope pill and case-insensitive substring query.
///
/// `RefFilterScope::All` intentionally excludes remote branches (`origin/*`) so stale remote
/// refs do not drown out `HEAD`, tags, and local branches; remote branches remain 1 click away
/// under `RefFilterScope::Remote`.
fn filter_picker_refs<'a>(
    refs: &'a [GitRefInfo],
    scope: RefFilterScope,
    query: &str,
) -> Vec<&'a GitRefInfo> {
    let q = query.trim().to_lowercase();
    refs.iter()
        .filter(|r| match scope {
            RefFilterScope::All => matches!(
                r.kind,
                GitRefKind::Head | GitRefKind::Tag | GitRefKind::LocalBranch
            ),
            RefFilterScope::Tags => r.kind == GitRefKind::Tag,
            RefFilterScope::Local => matches!(r.kind, GitRefKind::Head | GitRefKind::LocalBranch),
            RefFilterScope::Remote => r.kind == GitRefKind::RemoteBranch,
        })
        .filter(|r| {
            q.is_empty()
                || r.name.to_lowercase().contains(&q)
                || r.short_id.to_lowercase().contains(&q)
                || r.subject.to_lowercase().contains(&q)
        })
        .collect()
}

/// Maps peeled commit OIDs to inline tag and local-branch badges for the `Commits` picker tab.
fn commit_ref_badges_map(refs: &[GitRefInfo]) -> HashMap<String, Vec<(String, GitRefKind)>> {
    let mut map: HashMap<String, Vec<(String, GitRefKind)>> = HashMap::new();
    for r in refs {
        if matches!(r.kind, GitRefKind::Tag | GitRefKind::LocalBranch) {
            map.entry(r.target_commit_id.clone())
                .or_default()
                .push((r.name.clone(), r.kind));
        }
    }
    for list in map.values_mut() {
        list.sort_by(|a, b| {
            let rank = |k: GitRefKind| match k {
                GitRefKind::Tag => 0,
                GitRefKind::LocalBranch => 1,
                GitRefKind::Head => 2,
                GitRefKind::RemoteBranch => 3,
            };
            rank(a.1).cmp(&rank(b.1)).then_with(|| a.0.cmp(&b.0))
        });
    }
    map
}

/// Filters recent commits by case-insensitive query against subject, hash, author, or ref badges,
/// returning original indices into `commits` so Shift-click range selection remains exact.
fn filter_picker_commits(
    commits: &[CommitInfo],
    ref_badges: &HashMap<String, Vec<(String, GitRefKind)>>,
    query: &str,
) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    commits
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            if q.is_empty() {
                return true;
            }
            if c.subject.to_lowercase().contains(&q)
                || c.short_id.to_lowercase().contains(&q)
                || c.id.to_lowercase().contains(&q)
                || c.author.to_lowercase().contains(&q)
            {
                return true;
            }
            ref_badges
                .get(&c.id)
                .is_some_and(|badges| badges.iter().any(|(name, _)| name.to_lowercase().contains(&q)))
        })
        .map(|(ix, _)| ix)
        .collect()
}

/// Finds the index of the [`diffed_core::DiffHunk`] containing `aligned_row`, if any, in $O(\log H)$.
fn hunk_index_for_row(hunks: &[diffed_core::DiffHunk], aligned_row: AlignedRowIndex) -> Option<usize> {
    let idx = hunks.partition_point(|h| h.end_row() <= aligned_row.0);
    let hunk = hunks.get(idx)?;
    if aligned_row.0 >= hunk.start_row.0 && aligned_row.0 < hunk.end_row() {
        Some(idx)
    } else {
        None
    }
}

/// Builds an inclusive comparison target from two indices in `recent_commits`
/// (which are ordered newest-first). Clicking either order (`older` then `newer` or
/// `newer` then `older`) selects `[older ..= newer]` inclusively via `older^..newer`.
fn build_inclusive_picker_target(
    repo_root: PathBuf,
    recent_commits: &[CommitInfo],
    first_ix: usize,
    second_ix: usize,
) -> Option<ComparisonTarget> {
    if first_ix == second_ix {
        let c = recent_commits.get(first_ix)?;
        return Some(ComparisonTarget::GitCommit {
            repo_root,
            rev_spec: c.short_id.clone(),
        });
    }
    let newer_ix = first_ix.min(second_ix);
    let older_ix = first_ix.max(second_ix);
    let newer = recent_commits.get(newer_ix)?;
    let older = recent_commits.get(older_ix)?;
    Some(ComparisonTarget::GitRange {
        repo_root,
        base_spec: format!("{}^", older.short_id),
        tip_spec: newer.short_id.clone(),
        semantics: RangeSemantics::TwoDot,
        view: RangeViewMode::Combined,
    })
}

fn build_file_diff_body(
    path: &RelPath,
    content: &diffed_core::FileContentPair,
    opts: &DiffOptions,
) -> FileDiffBody {
    if let Some(err) = &content.error {
        return FileDiffBody::Error(err.clone());
    }
    if let Some((l, r)) = &content.symlink {
        return FileDiffBody::Symlink {
            left_target: l.clone(),
            right_target: r.clone(),
        };
    }
    compute_file_diff_with_path(
        Some(path),
        content.left.as_deref(),
        content.right.as_deref(),
        opts,
    )
}

fn fmt_opt_bytes(b: Option<usize>) -> String {
    match b {
        Some(n) => fmt_bytes(n),
        None => "missing".to_string(),
    }
}

fn fmt_bytes(n: usize) -> String {
    if n >= 1024 * 1024 {
        format!("{:.2} MiB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[gpui::test]
    fn headless_gpui_search_expands_fold_and_review_auto_advances(cx: &mut gpui::TestAppContext) {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();

        let mut left = Vec::new();
        let mut right = Vec::new();
        for i in 0..50 {
            left.push(format!("unchanged line {i}"));
            if i == 5 {
                right.push("EDITED LINE 5".to_string());
            } else {
                right.push(format!("unchanged line {i}"));
            }
        }
        left[40] = "secret_needle_inside_folded_region".to_string();
        right[40] = "secret_needle_inside_folded_region".to_string();

        fs::write(dir_a.path().join("a_demo.rs"), left.join("\n")).unwrap();
        fs::write(dir_b.path().join("a_demo.rs"), right.join("\n")).unwrap();
        fs::write(dir_a.path().join("b_second.rs"), "fn old() {}\n").unwrap();
        fs::write(dir_b.path().join("b_second.rs"), "fn new() {}\n").unwrap();

        let target = ComparisonTarget::DirPair {
            left: dir_a.path().to_path_buf(),
            right: dir_b.path().to_path_buf(),
            show_identical: false,
        };

        let config = LaunchConfig {
            initial_target: None,
            startup_error: None,
            diff_options: DiffOptions::default(),
            fold_enabled: true,
            theme: ThemeKind::Dark,
        };

        cx.update(|cx| {
            crate::assets::register_bundled_fonts(cx);
            register_keybindings(cx);
        });

        let (view, cx) = cx.add_window_view(|window, cx| WorkspaceView::new(config, window, cx));
        view.update(cx, |view, cx| {
            view.load_target_blocking_for_test(target, cx);
            let first_id = view.selected_file_id.clone().unwrap();
            assert_eq!(first_id.path.as_str(), "a_demo.rs");

            // Initially folded: row 40 is hidden inside a collapsed segment, and Hunk 1 is auto-focused.
            let af = view.active_file.as_ref().unwrap();
            assert!(af.fold.display_len() < 50);
            assert_eq!(af.active_hunk_index, Some(0));

            // Boundary-clamped hunk navigation stays on Hunk 1 when stepping past start or end.
            view.jump_hunk(-1, cx);
            assert_eq!(view.active_file.as_ref().unwrap().active_hunk_index, Some(0));
            view.jump_hunk(1, cx);
            assert_eq!(view.active_file.as_ref().unwrap().active_hunk_index, Some(0));

            // Search for needle inside the folded region -> auto-expands it (FR-15, Core Invariant 4).
            view.set_search_query("secret_needle".to_string(), cx);
            let af = view.active_file.as_ref().unwrap();
            assert_eq!(af.search.matches.len(), 2);
            let disp = af.fold.aligned_to_display(AlignedRowIndex(40)).unwrap();
            assert_eq!(
                af.fold.display_to_row(disp),
                Some(DisplayRow::Aligned(AlignedRowIndex(40)))
            );

            // Marking first file reviewed automatically advances to next unreviewed file (`b_second.rs`).
            view.toggle_active_file_reviewed(cx);
            assert_eq!(view.review_state.status(&first_id), FileReviewStatus::Reviewed);
            assert_eq!(
                view.selected_file_id.as_ref().unwrap().path.as_str(),
                "b_second.rs"
            );
        });
    }

    #[test]
    fn inclusive_picker_range_is_order_independent_and_inclusive() {
        let commits = vec![
            CommitInfo {
                id: "aaaa11110000".into(),
                short_id: "aaaa1111".into(),
                subject: "newest".into(),
                body: String::new(),
                author: "A".into(),
                formatted_time: String::new(),
            },
            CommitInfo {
                id: "bbbb22220000".into(),
                short_id: "bbbb2222".into(),
                subject: "middle".into(),
                body: String::new(),
                author: "A".into(),
                formatted_time: String::new(),
            },
            CommitInfo {
                id: "cccc33330000".into(),
                short_id: "cccc3333".into(),
                subject: "oldest".into(),
                body: String::new(),
                author: "A".into(),
                formatted_time: String::new(),
            },
        ];

        // Selecting newest (0) then oldest (2) produces inclusive `cccc3333^..aaaa1111`.
        let t1 = build_inclusive_picker_target(PathBuf::from("."), &commits, 0, 2).unwrap();
        // Selecting oldest (2) then newest (0) produces the exact same inclusive range.
        let t2 = build_inclusive_picker_target(PathBuf::from("."), &commits, 2, 0).unwrap();
        assert_eq!(t1, t2);
        assert_eq!(
            t1,
            ComparisonTarget::GitRange {
                repo_root: PathBuf::from("."),
                base_spec: "cccc3333^".into(),
                tip_spec: "aaaa1111".into(),
                semantics: RangeSemantics::TwoDot,
                view: RangeViewMode::Combined,
            }
        );

        // Selecting the same commit twice opens it as a single commit.
        let single = build_inclusive_picker_target(PathBuf::from("."), &commits, 1, 1).unwrap();
        assert_eq!(
            single,
            ComparisonTarget::GitCommit {
                repo_root: PathBuf::from("."),
                rev_spec: "bbbb2222".into(),
            }
        );
    }

    /// Creates a valid uncompressed 24-bit BMP of the requested dimensions and RGB fill color.
    fn make_solid_bmp(width: u32, height: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
        let row_stride = (width * 3).div_ceil(4) * 4;
        let pixel_bytes = row_stride * height;
        let file_size = 54 + pixel_bytes;
        let mut out = Vec::with_capacity(file_size as usize);
        // BITMAPFILEHEADER (14 bytes)
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&file_size.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        // BITMAPINFOHEADER (40 bytes)
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(width as i32).to_le_bytes());
        out.extend_from_slice(&(height as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&24u16.to_le_bytes()); // bpp
        out.extend_from_slice(&0u32.to_le_bytes()); // compression (BI_RGB)
        out.extend_from_slice(&pixel_bytes.to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        // Pixel rows (BGR + row padding)
        for _ in 0..height {
            for _ in 0..width {
                out.extend_from_slice(&[b, g, r]);
            }
            let pad = (row_stride - width * 3) as usize;
            out.resize(out.len() + pad, 0);
        }
        out
    }

    #[gpui::test]
    fn headless_gpui_image_diff_and_svg_source_toggle(cx: &mut gpui::TestAppContext) {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();

        let left_bmp = make_solid_bmp(100, 80, 220, 40, 40);
        let right_bmp = make_solid_bmp(200, 160, 40, 200, 80);
        fs::write(dir_a.path().join("a_pic.bmp"), &left_bmp).unwrap();
        fs::write(dir_b.path().join("a_pic.bmp"), &right_bmp).unwrap();

        let svg_left = br#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="red"/></svg>"#;
        let svg_right = br#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><circle cx="32" cy="32" r="24" fill="green"/></svg>"#;
        fs::write(dir_a.path().join("b_icon.svg"), svg_left).unwrap();
        fs::write(dir_b.path().join("b_icon.svg"), svg_right).unwrap();

        let target = ComparisonTarget::DirPair {
            left: dir_a.path().to_path_buf(),
            right: dir_b.path().to_path_buf(),
            show_identical: false,
        };

        let config = LaunchConfig {
            initial_target: None,
            startup_error: None,
            diff_options: DiffOptions::default(),
            fold_enabled: true,
            theme: ThemeKind::Dark,
        };

        cx.update(|cx| {
            crate::assets::register_bundled_fonts(cx);
            register_keybindings(cx);
        });

        let (view, cx) = cx.add_window_view(|window, cx| WorkspaceView::new(config, window, cx));
        view.update(cx, |view, cx| {
            view.load_target_blocking_for_test(target, cx);

            // First file (`a_pic.bmp`) decodes both sides into GPU RenderImages with true dimensions.
            let af = view.active_file.as_ref().unwrap();
            assert_eq!(af.entry.path.as_str(), "a_pic.bmp");
            assert!(matches!(af.body, FileDiffBody::Image(_)));
            assert!(!af.svg_toggleable);
            let decoded = af.decoded_image.as_ref().unwrap();
            assert_eq!(decoded.left_dimensions(), ImageDimensions::new(100, 80));
            assert_eq!(decoded.right_dimensions(), ImageDimensions::new(200, 160));
            assert!(decoded.left.render_image().is_some());
            assert!(decoded.right.render_image().is_some());

            // Zoom, backdrop, and Fit transitions update shared viewport state cleanly.
            view.image_zoom_in(cx);
            assert!(matches!(view.image_viewport.zoom, ImageZoomMode::Custom(z) if z > 1.0));
            view.image_set_backdrop(ImageBackdrop::Dark, cx);
            assert_eq!(view.image_viewport.backdrop, ImageBackdrop::Dark);

            // Switching to `b_icon.svg` resets zoom to Fit while preserving backdrop,
            // and opens SVG in Image view by default with Source toggle enabled.
            let svg_id = FileIdentity::new(RelPath::new("b_icon.svg"));
            view.selected_file_id = Some(svg_id);
            view.svg_source_mode = false;
            view.image_viewport.reset_for_new_file();
            let entry = view.selected_entry().cloned().unwrap();
            let content = view.source.as_ref().unwrap().load_content(&entry);
            let mut opts = view.diff_options;
            opts.prefer_image_view = true;
            let body = build_file_diff_body(&entry.path, &content, &opts);
            let decoded_svg = match &body {
                FileDiffBody::Image(img) => Some(decode_image_diff(img, &cx.svg_renderer())),
                _ => None,
            };
            view.apply_file_diff(entry.clone(), body, decoded_svg, true, HighlightedDiff::default(), cx);

            assert_eq!(view.image_viewport.zoom, ImageZoomMode::Fit);
            assert_eq!(view.image_viewport.backdrop, ImageBackdrop::Dark);
            let af = view.active_file.as_ref().unwrap();
            assert!(matches!(af.body, FileDiffBody::Image(_)));
            assert!(af.svg_toggleable);
            let dec_svg = af.decoded_image.as_ref().unwrap();
            assert!(dec_svg.left.render_image().is_some());
            assert!(dec_svg.right.render_image().is_some());

            // Toggling SVG to Source mode produces a TextDiff while keeping `svg_toggleable = true`.
            opts.prefer_image_view = false;
            let source_body = build_file_diff_body(&entry.path, &content, &opts);
            assert!(matches!(source_body, FileDiffBody::Text(_)));
            view.svg_source_mode = true;
            view.apply_file_diff(entry, source_body, None, true, HighlightedDiff::default(), cx);
            let af = view.active_file.as_ref().unwrap();
            assert!(matches!(af.body, FileDiffBody::Text(_)));
            assert!(af.svg_toggleable);
        });
    }

    #[test]
    fn picker_ref_disambiguation_and_filtering_work_accurately() {
        let refs = vec![
            GitRefInfo {
                name: "HEAD".into(),
                full_name: "HEAD".into(),
                kind: GitRefKind::Head,
                target_commit_id: "aaaa11110000".into(),
                short_id: "aaaa1111".into(),
                subject: "latest work".into(),
                timestamp: 300,
                formatted_time: "2026-03-01 00:00 UTC".into(),
                is_annotated: false,
            },
            GitRefInfo {
                name: "v1.0.0".into(),
                full_name: "refs/tags/v1.0.0".into(),
                kind: GitRefKind::Tag,
                target_commit_id: "aaaa11110000".into(),
                short_id: "aaaa1111".into(),
                subject: "Release 1.0".into(),
                timestamp: 250,
                formatted_time: "2026-02-20 00:00 UTC".into(),
                is_annotated: true,
            },
            GitRefInfo {
                name: "release".into(),
                full_name: "refs/tags/release".into(),
                kind: GitRefKind::Tag,
                target_commit_id: "bbbb22220000".into(),
                short_id: "bbbb2222".into(),
                subject: "tag release".into(),
                timestamp: 200,
                formatted_time: "2026-02-10 00:00 UTC".into(),
                is_annotated: false,
            },
            GitRefInfo {
                name: "release".into(),
                full_name: "refs/heads/release".into(),
                kind: GitRefKind::LocalBranch,
                target_commit_id: "bbbb22220000".into(),
                short_id: "bbbb2222".into(),
                subject: "branch release".into(),
                timestamp: 190,
                formatted_time: "2026-02-09 00:00 UTC".into(),
                is_annotated: false,
            },
            GitRefInfo {
                name: "origin/main".into(),
                full_name: "refs/remotes/origin/main".into(),
                kind: GitRefKind::RemoteBranch,
                target_commit_id: "aaaa11110000".into(),
                short_id: "aaaa1111".into(),
                subject: "latest work".into(),
                timestamp: 180,
                formatted_time: "2026-02-08 00:00 UTC".into(),
                is_annotated: false,
            },
        ];

        // Unique tag uses clean short name; colliding tag/branch fall back to canonical full_name.
        assert_eq!(disambiguated_ref_spec(&refs[0], &refs), "HEAD");
        assert_eq!(disambiguated_ref_spec(&refs[1], &refs), "v1.0.0");
        assert_eq!(disambiguated_ref_spec(&refs[2], &refs), "refs/tags/release");
        assert_eq!(disambiguated_ref_spec(&refs[3], &refs), "refs/heads/release");

        // `All` scope excludes remote branches so stale remotes don't drown out tags/local branches.
        let all = filter_picker_refs(&refs, RefFilterScope::All, "");
        assert_eq!(all.len(), 4);
        assert!(!all.iter().any(|r| r.kind == GitRefKind::RemoteBranch));

        let tags = filter_picker_refs(&refs, RefFilterScope::Tags, "");
        assert_eq!(tags.len(), 2);

        let remote = filter_picker_refs(&refs, RefFilterScope::Remote, "origin");
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].name, "origin/main");

        // Commit filtering matches attached tag badges while preserving original indices.
        let commits = vec![
            CommitInfo {
                id: "aaaa11110000".into(),
                short_id: "aaaa1111".into(),
                subject: "unrelated message".into(),
                body: String::new(),
                author: "Alice".into(),
                formatted_time: String::new(),
            },
            CommitInfo {
                id: "cccc33330000".into(),
                short_id: "cccc3333".into(),
                subject: "older commit".into(),
                body: String::new(),
                author: "Bob".into(),
                formatted_time: String::new(),
            },
        ];
        let badges = commit_ref_badges_map(&refs);
        let by_tag = filter_picker_commits(&commits, &badges, "v1.0");
        assert_eq!(by_tag, vec![0]);
        let by_author = filter_picker_commits(&commits, &badges, "bob");
        assert_eq!(by_author, vec![1]);
    }

    #[gpui::test]
    fn headless_gpui_tabbed_picker_selects_tags_and_preserves_repo_root(
        cx: &mut gpui::TestAppContext,
    ) {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .output()
                .expect("git command should run");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_git(&["init", "-b", "main"]);
        fs::write(root.join("lib.rs"), "pub fn version() -> u32 { 1 }\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "v1"]);
        run_git(&["tag", "v0.1.0"]);

        fs::write(root.join("lib.rs"), "pub fn version() -> u32 { 2 }\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "v2"]);
        run_git(&["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"]);

        let config = LaunchConfig {
            initial_target: None,
            startup_error: None,
            diff_options: DiffOptions::default(),
            fold_enabled: true,
            theme: ThemeKind::Dark,
        };

        cx.update(|cx| {
            crate::assets::register_bundled_fonts(cx);
            register_keybindings(cx);
        });

        let (view, cx) = cx.add_window_view(|window, cx| WorkspaceView::new(config, window, cx));
        let source = GitDiffSource::open(root).unwrap();
        let refs = source.list_refs().unwrap();
        let v01 = refs.iter().find(|r| r.name == "v0.1.0").unwrap().clone();
        let v10 = refs.iter().find(|r| r.name == "v1.0.0").unwrap().clone();

        view.update_in(cx, |view, window, cx| {
            view.load_target_blocking_for_test(
                ComparisonTarget::GitPending {
                    repo_root: root.to_path_buf(),
                    scope: PendingScope::AllPending,
                    include_untracked: true,
                },
                cx,
            );
            assert_eq!(view.effective_repo_root(), Some(root.to_path_buf()));

            // Open Refs tab, pick v0.1.0 (Base) then v1.0.0 (Target) via automatic slot advance.
            view.picker_refs = refs.clone();
            view.select_picker_tab(PickerTab::Refs, cx);
            assert_eq!(view.picker_ref_active_slot, RefSlot::Base);
            view.select_picker_ref(v01.clone(), cx);
            assert_eq!(view.picker_ref_active_slot, RefSlot::Target);
            view.select_picker_ref(v10.clone(), cx);
            assert!(view.can_submit_picker_refs());

            view.submit_picker_refs(window, cx);
            assert_eq!(
                view.target,
                Some(ComparisonTarget::GitRange {
                    repo_root: root.to_path_buf(),
                    base_spec: "v0.1.0".into(),
                    tip_spec: "v1.0.0".into(),
                    semantics: RangeSemantics::TwoDot,
                    view: RangeViewMode::Combined,
                })
            );

            // Switching to a FilePair must still remember `last_repo_root` so Git tabs stay available.
            let f1 = root.join("lib.rs");
            view.load_target_blocking_for_test(
                ComparisonTarget::FilePair {
                    left: f1.clone(),
                    right: f1,
                },
                cx,
            );
            assert_eq!(view.effective_repo_root(), Some(root.to_path_buf()));

            // Stop the live filesystem watcher spawned by `set_target` so `TestAppContext` parks immediately.
            view._watcher_task = None;
            view._watcher = None;
        });
    }

    #[gpui::test]
    fn headless_gpui_sidebar_row_index_accounts_for_dir_headers_and_collapsed_reveal(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();

        for (rel, left, right) in [
            ("alpha/one.rs", "a1\n", "a1_new\n"),
            ("beta/two.rs", "b1\n", "b1_new\n"),
            ("gamma/three.rs", "c1\n", "c1_new\n"),
            ("root.rs", "r1\n", "r1_new\n"),
        ] {
            let pa = dir_a.path().join(rel);
            let pb = dir_b.path().join(rel);
            if let Some(parent) = pa.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            if let Some(parent) = pb.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(pa, left).unwrap();
            fs::write(pb, right).unwrap();
        }

        let target = ComparisonTarget::DirPair {
            left: dir_a.path().to_path_buf(),
            right: dir_b.path().to_path_buf(),
            show_identical: false,
        };
        let config = LaunchConfig {
            initial_target: None,
            startup_error: None,
            diff_options: DiffOptions::default(),
            fold_enabled: true,
            theme: ThemeKind::Dark,
        };

        cx.update(|cx| {
            crate::assets::register_bundled_fonts(cx);
            register_keybindings(cx);
        });

        let (view, cx) = cx.add_window_view(|window, cx| WorkspaceView::new(config, window, cx));
        view.update(cx, |view, cx| {
            view.load_target_blocking_for_test(target, cx);

            // Tree mode rows:
            // 0: Dir("alpha"), 1: File("alpha/one.rs"),
            // 2: Dir("beta"),  3: File("beta/two.rs"),
            // 4: Dir("gamma"), 5: File("gamma/three.rs"),
            // 6: File("root.rs")
            let root_id = FileIdentity::new(RelPath::new("root.rs"));
            let gamma_id = FileIdentity::new(RelPath::new("gamma/three.rs"));
            assert_eq!(view.sidebar_row_index_for_file(&gamma_id), Some(5));
            assert_eq!(view.sidebar_row_index_for_file(&root_id), Some(6));

            // Collapse `gamma`, step from `beta/two.rs` forward -> auto-reveals `gamma`
            // and resolves the exact expanded tree row index (5), not the file-only index (2).
            view.select_file(FileIdentity::new(RelPath::new("beta/two.rs")), cx);
            view.collapsed_dirs.insert("gamma".to_string());
            view.step_file(1, cx);
            assert_eq!(view.selected_file_id.as_ref(), Some(&gamma_id));
            assert!(!view.collapsed_dirs.contains("gamma"));
            assert_eq!(view.sidebar_row_index_for_file(&gamma_id), Some(5));

            // In Flat mode, no directory headers exist so `root.rs` sits at row 3.
            view.file_tree_mode = false;
            assert_eq!(view.sidebar_row_index_for_file(&root_id), Some(3));
        });
    }

    #[test]
    fn contextual_help_sections_adapt_to_image_range_and_single_file_modes() {
        // Multi-file commit range: shows Commit Range highlighted + Files & Review.
        let (left, right) = build_shortcut_sections(HelpContext {
            is_image: false,
            is_svg: false,
            is_range: true,
            is_single_file: false,
        });
        assert!(left.iter().any(|s| s.title == "COMMIT RANGE" && s.highlighted));
        assert!(right.iter().any(|s| s.title == "FILES & REVIEW"));
        assert!(!left.iter().any(|s| s.title.contains("IMAGE")));

        // SVG image view in single-file mode: promotes SVG section to top-left and hides Files & Review.
        let (left, right) = build_shortcut_sections(HelpContext {
            is_image: true,
            is_svg: true,
            is_range: false,
            is_single_file: true,
        });
        assert_eq!(left[0].title, "IMAGE & SVG VIEW");
        assert!(left[0].highlighted);
        assert!(left[0].items.iter().any(|i| i.keys.contains(&"v")));
        assert!(!right.iter().any(|s| s.title == "FILES & REVIEW"));
    }

    #[test]
    fn smooth_scroll_tap_hold_cruise_and_line_boundary_stop() {
        let max_pos = 2_200.0; // 100 lines
        let mut s = SmoothScrollState::default();

        // 1. Single quick tap (released after 48 ms): glides cleanly 3 lines (66 px) onto a line boundary.
        let mut pos = 0.0;
        s.press_hold_key(ScrollDirection::Down, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        for _ in 0..3 {
            pos = s.step(0.016, pos, max_pos, VERTICAL_SCROLL_CFG);
        }
        assert!(pos > 0.0 && pos < 66.0);
        s.release_hold_key(ScrollDirection::Down, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        for _ in 0..20 {
            pos = s.step(0.016, pos, max_pos, VERTICAL_SCROLL_CFG);
        }
        assert!((pos - 66.0).abs() < 0.01, "expected 66.0, got {pos}");
        assert!(!s.is_animating());

        // 2. Rapid double-tap accumulates cleanly to +6 lines (132 px).
        s.press_hold_key(ScrollDirection::Down, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        pos = s.step(0.016, pos, max_pos, VERTICAL_SCROLL_CFG);
        s.release_hold_key(ScrollDirection::Down, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        s.press_hold_key(ScrollDirection::Down, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        s.release_hold_key(ScrollDirection::Down, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        for _ in 0..25 {
            pos = s.step(0.016, pos, max_pos, VERTICAL_SCROLL_CFG);
        }
        assert!((pos - 198.0).abs() < 0.01, "expected 198.0, got {pos}");

        // 3. Continuous hold transitions into steady Cruise and brakes cleanly onto an exact 22 px line boundary.
        s.press_hold_key(ScrollDirection::Down, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        for _ in 0..45 {
            pos = s.step(0.016, pos, max_pos, VERTICAL_SCROLL_CFG);
        }
        assert!(matches!(s.phase, SmoothScrollPhase::Cruise { dir: ScrollDirection::Down, .. }));
        let before_release = pos;
        s.release_hold_key(ScrollDirection::Down, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        for _ in 0..25 {
            pos = s.step(0.016, pos, max_pos, VERTICAL_SCROLL_CFG);
        }
        assert!(!s.is_animating());
        assert!(pos > before_release);
        assert!(
            (pos % DIFF_ROW_HEIGHT).abs() < 0.01,
            "release stop must land on an exact line boundary, got {pos}"
        );

        // 4. Scrolling up from top clamps cleanly at 0.0.
        pos = 10.0;
        s.press_hold_key(ScrollDirection::Up, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        s.release_hold_key(ScrollDirection::Up, pos, max_pos, VERTICAL_SCROLL_CFG, true);
        for _ in 0..20 {
            pos = s.step(0.016, pos, max_pos, VERTICAL_SCROLL_CFG);
        }
        assert!((pos - 0.0).abs() < 0.01);
        assert!(!s.is_animating());

        // 5. Horizontal h/l smooth scroll glides 8 columns on tap and snaps onto integer columns on release.
        let mut hs = SmoothScrollState::default();
        let mut hpos = 0.0;
        let max_h = 200.0;
        hs.press_hold_key(ScrollDirection::Down, hpos, max_h, HORIZONTAL_SCROLL_CFG, true);
        hs.release_hold_key(ScrollDirection::Down, hpos, max_h, HORIZONTAL_SCROLL_CFG, true);
        for _ in 0..20 {
            hpos = hs.step(0.016, hpos, max_h, HORIZONTAL_SCROLL_CFG);
        }
        assert!((hpos - 8.0).abs() < 0.01, "expected 8.0 cols, got {hpos}");
        hs.press_hold_key(ScrollDirection::Down, hpos, max_h, HORIZONTAL_SCROLL_CFG, true);
        for _ in 0..30 {
            hpos = hs.step(0.016, hpos, max_h, HORIZONTAL_SCROLL_CFG);
        }
        hs.release_hold_key(ScrollDirection::Down, hpos, max_h, HORIZONTAL_SCROLL_CFG, true);
        for _ in 0..20 {
            hpos = hs.step(0.016, hpos, max_h, HORIZONTAL_SCROLL_CFG);
        }
        assert!(!hs.is_animating());
        assert!(
            (hpos - hpos.round()).abs() < 0.01,
            "horizontal stop must land on integer char column, got {hpos}"
        );
    }

    #[gpui::test]
    fn headless_gpui_press_smooth_scroll_schedules_next_frame_without_panicking(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let left: Vec<String> = (0..120).map(|i| format!("line {i}")).collect();
        let mut right = left.clone();
        right[50] = "EDITED LINE 50".to_string();
        fs::write(dir_a.path().join("big.rs"), left.join("\n")).unwrap();
        fs::write(dir_b.path().join("big.rs"), right.join("\n")).unwrap();

        let config = LaunchConfig {
            initial_target: None,
            startup_error: None,
            diff_options: DiffOptions::default(),
            fold_enabled: false,
            theme: ThemeKind::Dark,
        };
        cx.update(|cx| {
            crate::assets::register_bundled_fonts(cx);
            register_keybindings(cx);
        });

        let (view, cx) = cx.add_window_view(|window, cx| WorkspaceView::new(config, window, cx));
        view.update_in(cx, |view, window, cx| {
            view.load_target_blocking_for_test(
                ComparisonTarget::DirPair {
                    left: dir_a.path().to_path_buf(),
                    right: dir_b.path().to_path_buf(),
                    show_identical: false,
                },
                cx,
            );
            // Calling from an event-style context (outside render/prepaint/paint) must not panic.
            view.press_smooth_scroll(ScrollDirection::Down, window, cx);
            assert!(view.smooth_scroll.frame_scheduled);
            view.release_smooth_scroll(ScrollDirection::Down, window, cx);
            view.stop_smooth_scroll();
        });
    }
}
