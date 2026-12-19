use std::fmt;
use std::ops::Range;
use std::path::Path;

/// 1-based display line number inside a single side of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineNumber(pub u32);

impl LineNumber {
    /// Creates a 1-based display line number from a 0-based internal line index.
    #[inline]
    pub fn from_zero_based(index: usize) -> Self {
        Self((index + 1) as u32)
    }

    /// Converts back to a 0-based internal line index.
    #[inline]
    pub fn to_zero_based(self) -> usize {
        self.0.saturating_sub(1) as usize
    }
}

impl fmt::Display for LineNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 0-based index into the full (unfolded) row-aligned side-by-side table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AlignedRowIndex(pub usize);

/// 0-based index into the visible (post-folding) display row list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayRowIndex(pub usize);

/// Left (base/old) vs. Right (target/new) side of a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Left,
    Right,
}

/// Preserved original end-of-line marker for a source line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EolKind {
    Lf,
    CrLf,
    Cr,
    None,
}

impl EolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
            Self::None => "",
        }
    }
}

/// UTF-8 forward-slash normalized display path relative to a repository or directory root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPath(String);

impl RelPath {
    pub fn new(raw: impl Into<String>) -> Self {
        let s = raw.into();
        let normalized = s.replace('\\', "/");
        let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');
        Self(trimmed.to_string())
    }

    pub fn from_path(path: &Path) -> Self {
        let mut parts = Vec::new();
        for comp in path.components() {
            if let std::path::Component::Normal(os) = comp {
                parts.push(os.to_string_lossy().into_owned());
            }
        }
        Self(parts.join("/"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    pub fn extension(&self) -> Option<&str> {
        let name = self.file_name();
        let dot = name.rfind('.')?;
        if dot == 0 || dot + 1 >= name.len() {
            None
        } else {
            Some(&name[dot + 1..])
        }
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Stable file identity within a comparison snapshot, designed to remain
/// comment-ready for post-v1 inline annotations.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub path: RelPath,
}

impl FileIdentity {
    pub fn new(path: RelPath) -> Self {
        Self { path }
    }
}

/// Comment-ready stable anchor pointing to a specific line in a diff.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StableLineAnchor {
    pub file: FileIdentity,
    pub side: Side,
    pub line: LineNumber,
    pub aligned_row: AlignedRowIndex,
}

/// Deterministic BLAKE3 digest of a file's diff content (both sides + metadata).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentDigest(pub [u8; 32]);

impl ContentDigest {
    pub fn from_sides(
        left: Option<&[u8]>,
        right: Option<&[u8]>,
        status: ChangeStatus,
        left_mode: Option<u32>,
        right_mode: Option<u32>,
    ) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&[status as u8]);
        hasher.update(&left_mode.unwrap_or(0).to_le_bytes());
        hasher.update(&right_mode.unwrap_or(0).to_le_bytes());
        match left {
            Some(bytes) => {
                hasher.update(&[1]);
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
            None => {
                hasher.update(&[0]);
            }
        }
        match right {
            Some(bytes) => {
                hasher.update(&[1]);
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
            None => {
                hasher.update(&[0]);
            }
        }
        Self(*hasher.finalize().as_bytes())
    }

    pub fn short_hex(&self) -> String {
        let mut s = String::with_capacity(12);
        for b in &self.0[..6] {
            use fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }
}

/// Change classification for a file entry in a multi-file comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ChangeStatus {
    Added = 1,
    Modified = 2,
    Deleted = 3,
    Renamed = 4,
    Copied = 5,
    Untracked = 6,
    TypeChanged = 7,
    Identical = 8,
}

impl ChangeStatus {
    /// Colorblind-safe single-character status badge (`FR-13`, UI/UX standards).
    pub fn badge(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Copied => "C",
            Self::Untracked => "?",
            Self::TypeChanged => "T",
            Self::Identical => "=",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Added => "Added",
            Self::Modified => "Modified",
            Self::Deleted => "Deleted",
            Self::Renamed => "Renamed",
            Self::Copied => "Copied",
            Self::Untracked => "Untracked",
            Self::TypeChanged => "Type changed",
            Self::Identical => "Identical",
        }
    }
}

/// Line-level whitespace normalization mode (`FR-16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WhitespaceMode {
    #[default]
    Exact,
    IgnoreTrailingEol,
    IgnoreAll,
}

impl WhitespaceMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Exact => "Exact",
            Self::IgnoreTrailingEol => "Ignore EOL/WS",
            Self::IgnoreAll => "Ignore All WS",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Exact => Self::IgnoreTrailingEol,
            Self::IgnoreTrailingEol => Self::IgnoreAll,
            Self::IgnoreAll => Self::Exact,
        }
    }
}

/// Summary line delta stats for a file diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LineStats {
    pub added: usize,
    pub deleted: usize,
}

/// Monotonic generation token preventing out-of-order async commits (`FR-19`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct GenerationId(pub u64);

impl GenerationId {
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Configuration options controlling diff, image, and syntax guardrails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffOptions {
    pub whitespace: WhitespaceMode,
    pub context_lines: usize,
    pub max_full_diff_bytes: usize,
    pub max_syntax_bytes: usize,
    pub max_syntax_line_bytes: usize,
    pub max_intraline_hunk_lines: usize,
    pub max_intraline_line_bytes: usize,
    pub max_image_bytes: usize,
    pub max_image_pixels: u64,
    pub max_image_dimension: u32,
    pub prefer_image_view: bool,
    pub force_large: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            whitespace: WhitespaceMode::Exact,
            context_lines: 3,
            max_full_diff_bytes: 10 * 1024 * 1024,
            max_syntax_bytes: 2 * 1024 * 1024,
            max_syntax_line_bytes: 4096,
            max_intraline_hunk_lines: 200,
            max_intraline_line_bytes: 4096,
            max_image_bytes: 25 * 1024 * 1024,
            max_image_pixels: 64_000_000,
            max_image_dimension: 16_384,
            prefer_image_view: true,
            force_large: false,
        }
    }
}

/// A UTF-8 byte range inside a single line guaranteed to sit on valid char boundaries.
pub type ByteSpan = Range<usize>;
