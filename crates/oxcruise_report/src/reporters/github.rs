use std::io::{self, Write};

use oxcruise_core::ViolationLevel;

use crate::{CruiseResult, ViolationOut};

#[inline]
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
    )
}

fn strip_ansi_and_bidi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            // Skip ANSI CSI sequence: ESC [ <parameter/intermediate bytes> <final byte 0x40..=0x7E>
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        if is_bidi_control(c) {
            continue;
        }
        out.push(c);
    }
    out
}

fn data(s: &str) -> String {
    strip_ansi_and_bidi(s)
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn property(s: &str) -> String {
    data(s).replace(':', "%3A").replace(',', "%2C")
}

/// GitHub Actions workflow commands: `::error file=..,line=..,col=..,title=..::message`.
pub(super) fn render(result: &CruiseResult, out: &mut dyn Write) -> io::Result<()> {
    render_violations(&result.violations, out)
}

pub(super) fn render_violations(
    violations: &[ViolationOut],
    out: &mut dyn Write,
) -> io::Result<()> {
    use std::fmt::Write as _;
    for v in violations {
        let level = match v.level {
            ViolationLevel::Error => "error",
            ViolationLevel::Warn => "warning",
        };
        let mut props = format!("file={}", property(&v.from));
        if let Some(l) = v.line {
            let _ = write!(props, ",line={l}");
        }
        if let Some(c) = v.col {
            let _ = write!(props, ",col={c}");
        }
        let _ = write!(props, ",title={}", property(&v.rule));
        writeln!(out, "::{level} {props}::{}", data(&v.message))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes() {
        assert_eq!(data("a%b\nc"), "a%25b%0Ac");
        assert_eq!(property("a:b,c"), "a%3Ab%2Cc");
        assert_eq!(data("\x1b[31mred\x1b[0m \u{202E}bidi"), "red bidi");
        assert_eq!(property("\x1b[1mfile:a,b\x1b[0m\u{2066}"), "file%3Aa%2Cb");
    }
}
