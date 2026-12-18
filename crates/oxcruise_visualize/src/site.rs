use std::borrow::Cow;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use oxcruise_report::{CruiseResult, GraphReport};

use crate::{VizContext, VizData};

const APP_JS: &str = include_str!("../assets/app.js");
const APP_CSS: &str = include_str!("../assets/app.css");
const FAVICON_B64: &str = include_str!("../assets/favicon.b64");

const HTML_HEAD_START: &str = "<!doctype html>\n<html lang=\"en\">\n  <head>\n    <meta charset=\"utf-8\" />\n    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n    <title>oxcruise</title>\n    <link rel=\"icon\" type=\"image/png\" href=\"data:image/png;base64,";
const HTML_HEAD_END: &str = "\" />\n    <style>\n";
const HTML_AFTER_CSS: &str = "\n    </style>\n  </head>\n  <body>\n    <div id=\"app\">Loading…</div>\n    <script>globalThis.OXCRUISE_DATA = JSON.parse('";
const HTML_AFTER_DATA: &str = "');</script>\n    <script>\n";
const HTML_TAIL: &str = "\n    </script>\n  </body>\n</html>\n";

/// Write a self-contained single-file HTML report to `path`.
pub fn write_html(path: &Path, data: &VizData) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(path)?;
    let mut w = BufWriter::with_capacity(64 * 1024, file);
    write_html_to(data, &mut w)?;
    w.flush()
}

/// Build [`VizData`] directly from a [`GraphReport`] (skipping intermediate `CruiseResult`
/// allocation) and stream a self-contained single-file HTML report to `path`.
pub fn write_html_from_graph(
    path: &Path,
    report: &GraphReport<'_>,
    ctx: &VizContext<'_>,
) -> io::Result<()> {
    let data = VizData::from_graph(report, ctx);
    write_html(path, &data)
}

/// Build [`VizData`] from an owned [`CruiseResult`] and write a self-contained single-file HTML
/// report to `path`.
pub fn write_html_from_result(
    path: &Path,
    result: &CruiseResult,
    ctx: &VizContext<'_>,
) -> io::Result<()> {
    let data = VizData::from_result_with(result, ctx);
    write_html(path, &data)
}

/// Render a self-contained single-file HTML report to a `String` (useful for tests).
pub fn render_html(data: &VizData) -> String {
    let mut buf = Vec::with_capacity(APP_CSS.len() + APP_JS.len() + 8192);
    write_html_to(data, &mut buf).expect("writing to Vec cannot fail");
    String::from_utf8(buf).expect("HTML output is valid UTF-8")
}

fn write_html_to(data: &VizData, w: &mut impl Write) -> io::Result<()> {
    w.write_all(HTML_HEAD_START.as_bytes())?;
    w.write_all(FAVICON_B64.as_bytes())?;
    w.write_all(HTML_HEAD_END.as_bytes())?;
    w.write_all(escape_inline_tag(APP_CSS, "style").as_bytes())?;
    w.write_all(HTML_AFTER_CSS.as_bytes())?;
    let mut esc = JsStringEscapingWriter::new(&mut *w);
    serde_json::to_writer(&mut esc, data).map_err(io::Error::other)?;
    esc.finish()?;
    w.write_all(HTML_AFTER_DATA.as_bytes())?;
    w.write_all(escape_inline_tag(APP_JS, "script").as_bytes())?;
    w.write_all(HTML_TAIL.as_bytes())
}

/// `data.js`: the data as a standalone JS snippet (`globalThis.OXCRUISE_DATA = JSON.parse('…');`).
pub fn data_script(data: &VizData) -> String {
    let mut buf = Vec::with_capacity(4096);
    buf.extend_from_slice(b"globalThis.OXCRUISE_DATA = JSON.parse('");
    let mut esc = JsStringEscapingWriter::new(&mut buf);
    serde_json::to_writer(&mut esc, data).expect("viz data serialises");
    esc.finish().expect("writing to Vec cannot fail");
    buf.extend_from_slice(b"');\n");
    String::from_utf8(buf).expect("JSON script is valid UTF-8")
}

/// Escape any case-insensitive `</{tag}` inside an inline `<style>` or `<script>` asset.
/// Zero-copy (`Cow::Borrowed`) in the common case where no closing tag sequence appears.
fn escape_inline_tag<'a>(src: &'a str, tag: &str) -> Cow<'a, str> {
    let bytes = src.as_bytes();
    let tag_bytes = tag.as_bytes();
    let needle_len = 2 + tag_bytes.len();
    let mut first_hit = None;
    let mut pos = 0;
    while let Some(rel) = memchr::memchr(b'<', &bytes[pos..]) {
        let i = pos + rel;
        if i + needle_len <= bytes.len()
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + needle_len].eq_ignore_ascii_case(tag_bytes)
        {
            first_hit = Some(i);
            break;
        }
        pos = i + 1;
    }
    let Some(hit) = first_hit else {
        return Cow::Borrowed(src);
    };
    let mut out = String::with_capacity(src.len() + 16);
    out.push_str(&src[..hit]);
    let mut clean = hit;
    let mut i = hit;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && i + needle_len <= bytes.len()
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + needle_len].eq_ignore_ascii_case(tag_bytes)
        {
            out.push_str(&src[clean..i]);
            out.push_str("<\\/");
            out.push_str(&src[i + 2..i + needle_len]);
            i += needle_len;
            clean = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&src[clean..]);
    Cow::Owned(out)
}

/// Streaming [`Write`] adapter that escapes JSON bytes for embedding inside a single-quoted
/// JavaScript string literal within a `<script>` tag:
/// - `\` → `\\`
/// - `'` → `\'`
/// - `<` → `\u003c` (single-byte; defeats `</script`, `</SCRIPT`, `<!--`, `</style` across chunks)
/// - U+2028 (`E2 80 A8`) → `\u2028`
/// - U+2029 (`E2 80 A9`) → `\u2029`
struct JsStringEscapingWriter<W> {
    inner: W,
    pending: [u8; 2],
    pending_len: usize,
}

impl<W: Write> JsStringEscapingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            pending: [0; 2],
            pending_len: 0,
        }
    }

    fn finish(mut self) -> io::Result<()> {
        if self.pending_len > 0 {
            self.inner.write_all(&self.pending[..self.pending_len])?;
            self.pending_len = 0;
        }
        Ok(())
    }

    fn write_clean_slice(&mut self, slice: &[u8]) -> io::Result<()> {
        let mut pos = 0;
        while pos < slice.len() {
            let Some(rel) = memchr::memchr(0xe2, &slice[pos..]) else {
                self.inner.write_all(&slice[pos..])?;
                return Ok(());
            };
            let idx = pos + rel;
            if idx > pos {
                self.inner.write_all(&slice[pos..idx])?;
            }
            let rem = slice.len() - idx;
            if rem >= 3 {
                if slice[idx + 1] == 0x80 && slice[idx + 2] == 0xa8 {
                    self.inner.write_all(b"\\u2028")?;
                    pos = idx + 3;
                } else if slice[idx + 1] == 0x80 && slice[idx + 2] == 0xa9 {
                    self.inner.write_all(b"\\u2029")?;
                    pos = idx + 3;
                } else {
                    self.inner.write_all(&slice[idx..idx + 1])?;
                    pos = idx + 1;
                }
            } else {
                // Save 1 or 2 trailing bytes starting with 0xE2 for the next chunk.
                self.pending[..rem].copy_from_slice(&slice[idx..]);
                self.pending_len = rem;
                return Ok(());
            }
        }
        Ok(())
    }
}

impl<W: Write> Write for JsStringEscapingWriter<W> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let total = buf.len();
        if total == 0 {
            return Ok(0);
        }

        // Complete any 0xE2 prefix left over from the previous chunk.
        if self.pending_len > 0 {
            let need = 3 - self.pending_len;
            if buf.len() < need {
                self.pending[self.pending_len..self.pending_len + buf.len()].copy_from_slice(buf);
                self.pending_len += buf.len();
                return Ok(total);
            }
            let mut triple = [0u8; 3];
            triple[..self.pending_len].copy_from_slice(&self.pending[..self.pending_len]);
            triple[self.pending_len..].copy_from_slice(&buf[..need]);
            let prev_len = self.pending_len;
            self.pending_len = 0;
            if triple == [0xe2, 0x80, 0xa8] {
                self.inner.write_all(b"\\u2028")?;
                buf = &buf[need..];
            } else if triple == [0xe2, 0x80, 0xa9] {
                self.inner.write_all(b"\\u2029")?;
                buf = &buf[need..];
            } else {
                // Pending bytes were not U+2028/U+2029; emit them literally and process `buf` normally.
                self.inner.write_all(&triple[..prev_len])?;
            }
        }

        let mut pos = 0;
        while pos < buf.len() {
            match memchr::memchr3(b'\\', b'\'', b'<', &buf[pos..]) {
                Some(rel) => {
                    let idx = pos + rel;
                    if idx > pos {
                        self.write_clean_slice(&buf[pos..idx])?;
                        // If a trailing 0xE2 was buffered right before `\`, `'`, or `<`, it cannot be U+2028/U+2029.
                        if self.pending_len > 0 {
                            self.inner.write_all(&self.pending[..self.pending_len])?;
                            self.pending_len = 0;
                        }
                    }
                    match buf[idx] {
                        b'\\' => self.inner.write_all(b"\\\\")?,
                        b'\'' => self.inner.write_all(b"\\'")?,
                        b'<' => self.inner.write_all(b"\\u003c")?,
                        _ => unreachable!(),
                    }
                    pos = idx + 1;
                }
                None => {
                    self.write_clean_slice(&buf[pos..])?;
                    break;
                }
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{JsStringEscapingWriter, escape_inline_tag};

    fn escape_chunked(input: &str, chunk_size: usize) -> String {
        let mut out = Vec::new();
        let mut w = JsStringEscapingWriter::new(&mut out);
        for chunk in input.as_bytes().chunks(chunk_size) {
            w.write_all(chunk).unwrap();
        }
        w.finish().unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn escapes_what_breaks_a_js_string_across_any_chunk_boundary() {
        let cases = [
            (r"a\b'c", r"a\\b\'c"),
            (
                "</script></SCRIPT><!--</style>",
                r"\u003c/script>\u003c/SCRIPT>\u003c!--\u003c/style>",
            ),
            ("x\u{2028}y\u{2029}z", r"x\u2028y\u2029z"),
            ("é日本\u{2028}←\u{2029}", "é日本\\u2028←\\u2029"),
            ("arrow→here", "arrow→here"),
        ];
        for (input, expected) in cases {
            for chunk in [1, 2, 3, 5, 64] {
                assert_eq!(
                    escape_chunked(input, chunk),
                    expected,
                    "chunk={chunk} input={input:?}"
                );
            }
        }
    }

    #[test]
    fn escape_inline_tag_is_zero_copy_when_clean_and_case_insensitive_when_dirty() {
        assert!(matches!(
            escape_inline_tag("body { color: red; }", "style"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(
            escape_inline_tag("a</STYLE>b</style>c", "style"),
            "a<\\/STYLE>b<\\/style>c"
        );
        assert_eq!(escape_inline_tag("x</ScRiPt>y", "script"), "x<\\/ScRiPt>y");
    }
}
