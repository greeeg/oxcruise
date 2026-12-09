use std::io::{self, Write};

use oxcruise_core::ViolationLevel;

use crate::{CruiseResult, ViolationOut};

fn data(s: &str) -> String {
    s.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn property(s: &str) -> String {
    data(s).replace(':', "%3A").replace(',', "%2C")
}

/// GitHub Actions workflow commands: `::error file=..,line=..,col=..,title=..::message`.
pub fn render(result: &CruiseResult, out: &mut dyn Write) -> io::Result<()> {
    render_violations(&result.violations, out)
}

pub fn render_violations(violations: &[ViolationOut], out: &mut dyn Write) -> io::Result<()> {
    for v in violations {
        let level = match v.level {
            ViolationLevel::Error => "error",
            ViolationLevel::Warn => "warning",
        };
        let mut props = format!("file={}", property(&v.from));
        if let Some(l) = v.line {
            props.push_str(&format!(",line={l}"));
        }
        if let Some(c) = v.col {
            props.push_str(&format!(",col={c}"));
        }
        props.push_str(&format!(",title={}", property(&v.rule)));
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
    }
}
