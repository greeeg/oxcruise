use serde::{Deserialize, Serialize};

/// Byte range in a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }
}

/// 1-based line and column, as printed in `file:line:col`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord, Serialize, Deserialize,
)]
pub struct Loc {
    pub line: u32,
    pub col: u32,
}

/// 1-based Unicode scalar value (code point) column for a line prefix slice.
///
/// Fast-paths ASCII slices; for non-ASCII UTF-8, counts leading bytes (non-continuation bytes
/// `(b & 0xC0) != 0x80`, equivalently `(b as i8) >= -64`), which matches `str::chars().count()` at
/// any char boundary without panicking on arbitrary byte offsets.
#[inline]
pub fn utf8_col(line_prefix: &[u8]) -> u32 {
    if line_prefix.is_ascii() {
        line_prefix.len() as u32 + 1
    } else {
        line_prefix.iter().filter(|&&b| (b as i8) >= -64).count() as u32 + 1
    }
}

/// Maps byte offsets to [`Loc`] lazily via binary search over line starts.
#[derive(Debug, Clone)]
pub struct LineIndex<'a> {
    bytes: &'a [u8],
    line_starts: Vec<u32>,
}

impl<'a> LineIndex<'a> {
    pub fn new(source: &'a str) -> Self {
        let bytes = source.as_bytes();
        let mut line_starts = vec![0u32];
        for i in memchr::memchr_iter(b'\n', bytes) {
            line_starts.push(i as u32 + 1);
        }
        Self { bytes, line_starts }
    }

    /// 1-based line and Unicode code-point column (matching SARIF `unicodeCodePoints`).
    pub fn loc(&self, offset: u32) -> Loc {
        let offset = (offset as usize).min(self.bytes.len());
        let line = self
            .line_starts
            .partition_point(|&s| (s as usize) <= offset)
            - 1;
        let line_start = self.line_starts[line] as usize;
        Loc {
            line: line as u32 + 1,
            col: utf8_col(&self.bytes[line_start..offset]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_offsets() {
        let idx = LineIndex::new("ab\ncd\n\nef");
        assert_eq!(idx.loc(0), Loc { line: 1, col: 1 });
        assert_eq!(idx.loc(1), Loc { line: 1, col: 2 });
        assert_eq!(idx.loc(3), Loc { line: 2, col: 1 });
        assert_eq!(idx.loc(7), Loc { line: 4, col: 1 });
        assert_eq!(idx.loc(100), Loc { line: 4, col: 3 });
    }

    #[test]
    fn counts_columns_in_unicode_code_points() {
        // `é` is 2 UTF-8 bytes, `🚀` is 4 UTF-8 bytes; both are 1 code point.
        let src = "/* é */ import './é';\n/* 🚀 */ import './a';\n";
        let idx = LineIndex::new(src);
        let first_quote = src.find("'./é'").unwrap() as u32;
        assert_eq!(idx.loc(first_quote), Loc { line: 1, col: 16 });
        let second_quote = src.find("'./a'").unwrap() as u32;
        assert_eq!(idx.loc(second_quote), Loc { line: 2, col: 16 });
    }
}
