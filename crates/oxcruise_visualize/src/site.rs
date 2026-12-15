use std::io::{self, BufWriter, Write};
use std::path::Path;

use oxcruise_report::CruiseResult;

use crate::{VizContext, VizData};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const APP_JS: &str = include_str!("../assets/app.js");
const APP_CSS: &str = include_str!("../assets/app.css");

/// Write the site into `dir`. Only our four files are replaced; other files stay.
pub fn write_site(dir: &Path, result: &CruiseResult) -> io::Result<()> {
    write_data_site(dir, &VizData::from_result(result))
}

/// Write the site into `dir`, enriching the payload with extra analysis context.
pub fn write_site_with(dir: &Path, result: &CruiseResult, ctx: &VizContext<'_>) -> io::Result<()> {
    write_data_site(dir, &VizData::from_result_with(result, ctx))
}

pub(crate) fn write_data_site(dir: &Path, data: &VizData) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("index.html"), INDEX_HTML)?;
    std::fs::write(dir.join("app.js"), APP_JS)?;
    std::fs::write(dir.join("app.css"), APP_CSS)?;
    let file = std::fs::File::create(dir.join("data.js"))?;
    let mut w = BufWriter::with_capacity(64 * 1024, file);
    w.write_all(b"globalThis.OXCRUISE_DATA = JSON.parse('")?;
    let json = serde_json::to_string(data).expect("viz data serialises");
    write_escaped_js_string(&json, &mut w)?;
    w.write_all(b"');\n")?;
    w.flush()
}

fn write_escaped_js_string(s: &str, out: &mut impl Write) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut clean = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let rep: Option<(&[u8], usize)> = match b {
            b'\\' => Some((b"\\\\", 1)),
            b'\'' => Some((b"\\'", 1)),
            b'<' if bytes[i..].starts_with(b"</script") => Some((b"<\\/script", 8)),
            0xe2 if bytes.get(i..i + 3) == Some(&[0xe2, 0x80, 0xa8]) => Some((b"\\u2028", 3)),
            0xe2 if bytes.get(i..i + 3) == Some(&[0xe2, 0x80, 0xa9]) => Some((b"\\u2029", 3)),
            _ => None,
        };
        if let Some((r, len)) = rep {
            out.write_all(&bytes[clean..i])?;
            out.write_all(r)?;
            i += len;
            clean = i;
        } else {
            i += 1;
        }
    }
    out.write_all(&bytes[clean..])
}

/// `data.js`: the data as a string for `JSON.parse`, which is faster than an object literal and
/// opens from `file://` (a script needs no CORS).
pub fn data_script(data: &VizData) -> String {
    let json = serde_json::to_string(data).expect("viz data serialises");
    format!(
        "globalThis.OXCRUISE_DATA = JSON.parse('{}');\n",
        escape_js_string(&json)
    )
}

fn escape_js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 16);
    let bytes = s.as_bytes();
    let mut clean = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let rep = match b {
            b'\\' => Some(("\\\\", 1)),
            b'\'' => Some(("\\'", 1)),
            b'<' if bytes[i..].starts_with(b"</script") => Some(("<\\/script", 8)),
            0xe2 if bytes.get(i..i + 3) == Some(&[0xe2, 0x80, 0xa8]) => Some(("\\u2028", 3)),
            0xe2 if bytes.get(i..i + 3) == Some(&[0xe2, 0x80, 0xa9]) => Some(("\\u2029", 3)),
            _ => None,
        };
        if let Some((r, len)) = rep {
            out.push_str(&s[clean..i]);
            out.push_str(r);
            i += len;
            clean = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&s[clean..]);
    out
}

#[cfg(test)]
mod tests {
    use super::escape_js_string;

    #[test]
    fn escapes_what_breaks_a_js_string() {
        assert_eq!(escape_js_string(r"a\b'c"), r"a\\b\'c");
        assert_eq!(escape_js_string("</script><b>"), "<\\/script><b>");
        assert_eq!(escape_js_string("x\u{2028}y\u{2029}"), "x\\u2028y\\u2029");
        assert_eq!(escape_js_string("é日本"), "é日本");
    }
}
