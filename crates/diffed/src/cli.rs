use std::path::{Path, PathBuf};

use clap::{Parser, ValueEnum};
use diffed_core::{
    ComparisonTarget, DiffOptions, GitDiffSource, PendingScope, ThemeKind, WhitespaceMode,
    parse_git_spec_target,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliPendingScope {
    All,
    Unstaged,
    Staged,
}

impl From<CliPendingScope> for PendingScope {
    fn from(value: CliPendingScope) -> Self {
        match value {
            CliPendingScope::All => PendingScope::AllPending,
            CliPendingScope::Unstaged => PendingScope::Unstaged,
            CliPendingScope::Staged => PendingScope::Staged,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliWhitespace {
    Exact,
    Eol,
    All,
}

impl From<CliWhitespace> for WhitespaceMode {
    fn from(value: CliWhitespace) -> Self {
        match value {
            CliWhitespace::Exact => WhitespaceMode::Exact,
            CliWhitespace::Eol => WhitespaceMode::IgnoreTrailingEol,
            CliWhitespace::All => WhitespaceMode::IgnoreAll,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliTheme {
    Dark,
    Light,
}

impl From<CliTheme> for ThemeKind {
    fn from(value: CliTheme) -> Self {
        match value {
            CliTheme::Dark => ThemeKind::Dark,
            CliTheme::Light => ThemeKind::Light,
        }
    }
}

/// Strictly read-only graphical diff and local Git code review tool.
#[derive(Debug, Parser)]
#[command(name = "diffed", version, about)]
pub struct CliArgs {
    /// Comparison targets:
    /// - empty: pending changes in the current Git repository
    /// - 1 arg: Git revision/range (`HEAD`, `main..HEAD`, `main...HEAD`) or repository path
    /// - 2 args: two arbitrary files or two directories (drop-in `git difftool` compatible)
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Pending scope when inspecting working tree / index changes.
    #[arg(long, value_enum, default_value_t = CliPendingScope::All)]
    pub scope: CliPendingScope,

    /// Whitespace comparison mode.
    #[arg(long, value_enum, default_value_t = CliWhitespace::Exact)]
    pub whitespace: CliWhitespace,

    /// Number of unchanged context lines kept visible around hunks when folded.
    #[arg(long, default_value_t = 3)]
    pub context: usize,

    /// Start with unchanged context fully expanded instead of folded.
    #[arg(long)]
    pub no_fold: bool,

    /// Include identical files in 2-way directory comparison mode.
    #[arg(long)]
    pub show_identical: bool,

    /// Exclude untracked files when viewing Git pending changes.
    #[arg(long)]
    pub no_untracked: bool,

    /// Initial color theme.
    #[arg(long, value_enum, default_value_t = CliTheme::Dark)]
    pub theme: CliTheme,
}

/// Runtime startup configuration resolved from CLI arguments + built-in defaults.
#[derive(Debug, Clone)]
pub struct LaunchConfig {
    pub initial_target: Option<ComparisonTarget>,
    pub startup_error: Option<String>,
    pub diff_options: DiffOptions,
    pub fold_enabled: bool,
    pub theme: ThemeKind,
}

impl LaunchConfig {
    pub fn from_cli(args: CliArgs, cwd: &Path) -> Self {
        let diff_options = DiffOptions {
            whitespace: args.whitespace.into(),
            context_lines: args.context,
            ..Default::default()
        };
        let scope: PendingScope = args.scope.into();
        let include_untracked = !args.no_untracked;
        let show_identical = args.show_identical;

        let (initial_target, startup_error) = match args.targets.as_slice() {
            [] => match GitDiffSource::discover_repo_root(cwd) {
                Some(repo_root) => (
                    Some(ComparisonTarget::GitPending {
                        repo_root,
                        scope,
                        include_untracked,
                    }),
                    None,
                ),
                None => (None, None),
            },
            [single] => {
                let candidate = resolve_path(cwd, single);
                if candidate.is_dir() {
                    match GitDiffSource::discover_repo_root(&candidate) {
                        Some(repo_root) => (
                            Some(ComparisonTarget::GitPending {
                                repo_root,
                                scope,
                                include_untracked,
                            }),
                            None,
                        ),
                        None => (
                            None,
                            Some(format!("Not a Git repository: {}", candidate.display())),
                        ),
                    }
                } else {
                    match GitDiffSource::discover_repo_root(cwd) {
                        Some(repo_root) => (Some(parse_git_spec_target(repo_root, single)), None),
                        None => (
                            None,
                            Some(format!(
                                "Cannot resolve revision '{single}': current directory is not a Git repository"
                            )),
                        ),
                    }
                }
            }
            [left_arg, right_arg, ..] => {
                let left = resolve_path(cwd, left_arg);
                let right = resolve_path(cwd, right_arg);
                if left.is_dir() && right.is_dir() {
                    (
                        Some(ComparisonTarget::DirPair {
                            left,
                            right,
                            show_identical,
                        }),
                        None,
                    )
                } else if left.is_dir() != right.is_dir() && left.exists() && right.exists() {
                    (
                        None,
                        Some(format!(
                            "Cannot compare a file with a directory: {} vs {}",
                            left.display(),
                            right.display()
                        )),
                    )
                } else {
                    // FilePair also handles `git difftool` passing `/dev/null` on one side.
                    (Some(ComparisonTarget::FilePair { left, right }), None)
                }
            }
        };

        Self {
            initial_target,
            startup_error,
            diff_options,
            fold_enabled: !args.no_fold,
            theme: args.theme.into(),
        }
    }
}

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() { p } else { cwd.join(p) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn resolves_two_files_and_two_directories_from_cli() {
        let tmp = tempdir().unwrap();
        let f1 = tmp.path().join("a.txt");
        let f2 = tmp.path().join("b.txt");
        fs::write(&f1, "a").unwrap();
        fs::write(&f2, "b").unwrap();

        let args = CliArgs::parse_from([
            "diffed",
            f1.to_str().unwrap(),
            f2.to_str().unwrap(),
            "--no-fold",
            "--theme",
            "light",
        ]);
        let cfg = LaunchConfig::from_cli(args, tmp.path());
        assert!(matches!(
            cfg.initial_target,
            Some(ComparisonTarget::FilePair { .. })
        ));
        assert!(!cfg.fold_enabled);
        assert_eq!(cfg.theme, ThemeKind::Light);

        let d1 = tmp.path().join("d1");
        let d2 = tmp.path().join("d2");
        fs::create_dir(&d1).unwrap();
        fs::create_dir(&d2).unwrap();
        let args = CliArgs::parse_from([
            "diffed",
            d1.to_str().unwrap(),
            d2.to_str().unwrap(),
            "--show-identical",
        ]);
        let cfg = LaunchConfig::from_cli(args, tmp.path());
        assert!(matches!(
            cfg.initial_target,
            Some(ComparisonTarget::DirPair {
                show_identical: true,
                ..
            })
        ));
    }
}
