use std::borrow::Cow;
use std::io::{self, Write};

use oxcruise_core::ViolationLevel;

use crate::{CruiseResult, Summary, ViolationOut};

#[inline]
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
    )
}

fn escape_code_content(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if is_bidi_control(c) || c == '\r' {
            continue;
        }
        match c {
            '|' => out.push_str("\\|"),
            '\n' => out.push(' '),
            _ => out.push(c),
        }
    }
    out
}

/// Return true if `rest` contains a backtick run of exact length `ticks` (`CommonMark` code span
/// closing delimiter).
fn has_closing_backticks(rest: &str, ticks: usize) -> bool {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - start == ticks {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn strip_cr_and_bidi(s: &str) -> Cow<'_, str> {
    if !s.chars().any(|c| c == '\r' || is_bidi_control(c)) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(
        s.chars()
            .filter(|&c| c != '\r' && !is_bidi_control(c))
            .collect(),
    )
}

/// Escape untrusted message text for a Markdown table cell:
/// - strips Unicode bidi control characters and carriage returns before delimiter analysis
/// - escapes `|` and collapses newlines everywhere
/// - outside inline backtick code spans (tracking `CommonMark` delimiter run lengths and backslash
///   escapes), escapes `<`, `>`, `[`, `]` and breaks `@mentions` / `#123` with a zero-width space
///   so PR comments cannot trigger unintended pings or HTML/link injection.
fn escape_cell(s: &str) -> String {
    let norm = strip_cr_and_bidi(s);
    let mut out = String::with_capacity(norm.len());
    let mut code_ticks: usize = 0;
    let mut chars = norm.char_indices().peekable();
    while let Some((idx, c)) = chars.next() {
        if code_ticks == 0 && c == '\\' {
            match chars.peek().copied() {
                Some((_, '\\')) => {
                    chars.next();
                    out.push_str("\\\\");
                    continue;
                }
                Some((_, '`')) => {
                    chars.next();
                    out.push_str("\\`");
                    continue;
                }
                Some((_, next @ ('[' | ']' | '|'))) => {
                    chars.next();
                    out.push_str("\\\\\\");
                    out.push(next);
                    continue;
                }
                Some((_, '<')) => {
                    chars.next();
                    out.push_str("\\\\&lt;");
                    continue;
                }
                Some((_, '>')) => {
                    chars.next();
                    out.push_str("\\\\&gt;");
                    continue;
                }
                Some((_, next @ ('@' | '#'))) => {
                    chars.next();
                    out.push_str("\\\\");
                    out.push(next);
                    out.push('\u{200B}');
                    continue;
                }
                _ => {
                    out.push('\\');
                    continue;
                }
            }
        }
        if c == '`' {
            let mut run = 1usize;
            let mut end = idx + 1;
            while let Some(&(next_idx, '`')) = chars.peek() {
                chars.next();
                run += 1;
                end = next_idx + 1;
            }
            for _ in 0..run {
                out.push('`');
            }
            if code_ticks == 0 {
                if has_closing_backticks(&norm[end..], run) {
                    code_ticks = run;
                }
            } else if run == code_ticks {
                code_ticks = 0;
            }
            continue;
        }
        let in_code = code_ticks > 0;
        match c {
            '|' => out.push_str("\\|"),
            '\n' => out.push(' '),
            '<' if !in_code => out.push_str("&lt;"),
            '>' if !in_code => out.push_str("&gt;"),
            '[' if !in_code => out.push_str("\\["),
            ']' if !in_code => out.push_str("\\]"),
            '@' | '#' if !in_code => {
                out.push(c);
                out.push('\u{200B}');
            }
            _ => out.push(c),
        }
    }
    out
}

fn code_cell(s: &str) -> String {
    let escaped = escape_code_content(s);
    if !escaped.contains('`') {
        return format!("`{escaped}`");
    }
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for b in escaped.bytes() {
        if b == b'`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    let fence = "`".repeat(max_run + 1);
    let pad = if escaped.starts_with('`')
        || escaped.ends_with('`')
        || escaped.starts_with(' ')
        || escaped.ends_with(' ')
    {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{escaped}{pad}{fence}")
}

/// Concise Markdown summary and table for GitHub/GitLab PR comments.
pub(super) fn render(result: &CruiseResult, out: &mut dyn Write) -> io::Result<()> {
    render_violations(&result.violations, &result.summary, out)
}

pub(super) fn render_violations(
    violations: &[ViolationOut],
    summary: &Summary,
    out: &mut dyn Write,
) -> io::Result<()> {
    if violations.is_empty() {
        writeln!(
            out,
            "**Oxcruise:** no violations found ({} modules, {} dependencies).",
            summary.total_modules, summary.total_dependencies
        )?;
        return Ok(());
    }

    let err_word = if summary.error == 1 {
        "error"
    } else {
        "errors"
    };
    let warn_word = if summary.warn == 1 {
        "warning"
    } else {
        "warnings"
    };
    writeln!(
        out,
        "### Oxcruise: {} {err_word}, {} {warn_word}\n",
        summary.error, summary.warn
    )?;
    writeln!(out, "| Level | Rule | Location | Message |")?;
    writeln!(out, "| --- | --- | --- | --- |")?;
    for v in violations {
        let level = match v.level {
            ViolationLevel::Error => "error",
            ViolationLevel::Warn => "warn",
        };
        let loc = match (v.line, v.col) {
            (Some(l), Some(c)) if c > 0 => format!("{}:{l}:{c}", v.from),
            (Some(l), _) => format!("{}:{l}", v.from),
            _ => v.from.clone(),
        };
        writeln!(
            out,
            "| {level} | {} | {} | {} |",
            code_cell(&v.rule),
            code_cell(&loc),
            escape_cell(&v.message)
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ViolationKind;

    #[test]
    fn renders_empty_and_non_empty_markdown() {
        let summary = Summary {
            error: 0,
            warn: 0,
            suppressed: 0,
            baselined: 0,
            total_modules: 4,
            total_dependencies: 3,
        };
        let mut buf = vec![];
        render_violations(&[], &summary, &mut buf).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "**Oxcruise:** no violations found (4 modules, 3 dependencies).\n"
        );

        let vs = vec![ViolationOut {
            rule: "unused-exports".into(),
            level: ViolationLevel::Warn,
            kind: ViolationKind::Export,
            from: "src/a.ts".into(),
            to: None,
            line: Some(4),
            col: Some(14),
            end_line: None,
            end_col: None,
            message: "unused export `foo | bar`".into(),
            path: vec![],
        }];
        let mut buf = vec![];
        render_violations(&vs, &Summary { warn: 1, ..summary }, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("### Oxcruise: 0 errors, 1 warning"));
        assert!(text.contains(
            "| warn | `unused-exports` | `src/a.ts:4:14` | unused export `foo \\| bar` |"
        ));

        let tick_vs = vec![ViolationOut {
            rule: "custom`rule".into(),
            level: ViolationLevel::Error,
            kind: ViolationKind::Module,
            from: "src/a`b.ts".into(),
            to: None,
            line: Some(1),
            col: None,
            end_line: None,
            end_col: None,
            message: "bad".into(),
            path: vec![],
        }];
        let mut tick_buf = vec![];
        render_violations(
            &tick_vs,
            &Summary {
                error: 1,
                ..summary
            },
            &mut tick_buf,
        )
        .unwrap();
        let tick_text = String::from_utf8(tick_buf).unwrap();
        assert!(
            tick_text.contains("| error | ``custom`rule`` | ``src/a`b.ts:1`` | bad |"),
            "{tick_text}"
        );
    }

    #[test]
    fn escapes_html_links_mentions_and_bidi_controls() {
        assert_eq!(
            escape_cell(
                "ping @alice & #123 <img src=x> [click](https://x) `keep @ok <T>` \u{202E}spoof"
            ),
            "ping @\u{200B}alice & #\u{200B}123 &lt;img src=x&gt; \\[click\\](https://x) `keep @ok <T>` spoof"
        );
        // Multi-backtick CommonMark code spans preserve `<T>` and single inner backticks.
        assert_eq!(
            escape_cell("bad ``<T>`` and `` `a` `` <raw>"),
            "bad ``<T>`` and `` `a` `` &lt;raw&gt;"
        );
        // Unclosed backtick is literal text, not a code span, so `<script>` is still escaped.
        assert_eq!(escape_cell("stray ` <script>"), "stray ` &lt;script&gt;");
        // Backslash-escaped backtick must not open a two-backtick code span.
        assert_eq!(
            escape_cell("cannot resolve ``x`` \\``[click](/attacker)``x``"),
            "cannot resolve ``x`` \\``\\[click\\](/attacker)``x``"
        );
        // Even number of backslashes does NOT escape the following code-span opener.
        assert_eq!(
            escape_cell("\\\\``<T>`` [click](/x)"),
            "\\\\``<T>`` \\[click\\](/x)"
        );
        // Removing `\r` or bidi controls before delimiter counting prevents merged runs from
        // leaving links unescaped.
        assert_eq!(
            escape_cell("cannot resolve ``\r````[click](/attacker)``x`"),
            "cannot resolve ``````\\[click\\](/attacker)``x`"
        );
        assert_eq!(
            escape_cell("cannot resolve ``\u{202E}````[click](/attacker)``x`"),
            "cannot resolve ``````\\[click\\](/attacker)``x`"
        );
        // Backslash before brackets must not collapse into `\\[` and unescape a link.
        assert_eq!(
            escape_cell("\\[click\\](/attacker)"),
            "\\\\\\[click\\\\\\](/attacker)"
        );
        assert_eq!(code_cell("src/\u{202E}evil.ts"), "`src/evil.ts`");
    }
}
