use std::sync::LazyLock;

use oxc_ast::ast::Program;
use oxc_span::GetSpan;
use oxcruise_core::{DepKinds, ExportFlags, ModuleSystem, Span};

use crate::facts::{FactsBuilder, ImportFact, PendingSuppression, SuppressionKind, UsedRefs};

static FIND_IMPORT: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(b"import"));
static FIND_JSX_IMPORT_SOURCE: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(b"@jsxImportSource"));

pub(crate) fn collect(program: &Program<'_>, text: &str, offset: u32, b: &mut FactsBuilder<'_>) {
    collect_within(program, text, u32::MAX, offset, b);
}

pub(crate) fn collect_within(
    program: &Program<'_>,
    text: &str,
    limit: u32,
    offset: u32,
    b: &mut FactsBuilder<'_>,
) {
    if program.comments.is_empty() {
        return;
    }
    let first_stmt = program.body.first().map(|s| s.span().start);
    for c in &program.comments {
        if c.span.end > limit {
            break;
        }
        let content = c.content_span();
        let body = &text[content.start as usize..content.end as usize];
        let abs_start = c.span.start + offset;
        let abs_end = c.span.end + offset;

        if let Some(s) = parse_suppression(body, abs_start, abs_end) {
            b.suppressions.push(s);
            continue;
        }

        if first_stmt.is_none_or(|s| c.span.start < s) {
            if c.is_line() {
                triple_slash(body, content.start + offset, c.span.start + offset, b);
            }
            jsx_import_source(body, content.start + offset, c.span.start + offset, b);
        }

        if c.is_jsdoc() {
            jsdoc(body, content.start + offset, c.span.start + offset, b);
            if b.opts.symbols {
                if b.opts.custom_jsdoc_tags.is_empty() {
                    let flags = jsdoc_export_flags(body);
                    if !flags.is_empty() {
                        b.jsdoc_tags.push((abs_end, flags));
                    }
                } else {
                    let (flags, custom) = jsdoc_export_tags(body, &b.opts.custom_jsdoc_tags);
                    if !flags.is_empty() {
                        b.jsdoc_tags.push((abs_end, flags));
                    }
                    if !custom.is_empty() {
                        b.jsdoc_custom_tags.push((abs_end, custom));
                    }
                }
            }
        }
    }
}

pub(crate) fn parse_suppression(body: &str, start: u32, end: u32) -> Option<PendingSuppression> {
    // Fast ASCII prefix check before full trimming: >99% of comments are not suppressions.
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | 0x09..=0x0d => i += 1,
            _ => break,
        }
    }
    if i < bytes.len() && bytes[i] < 0x80 {
        while i < bytes.len() && bytes[i] == b'*' {
            i += 1;
        }
        while i < bytes.len() {
            match bytes[i] {
                b' ' | 0x09..=0x0d => i += 1,
                _ => break,
            }
        }
        if i >= bytes.len() || (bytes[i] < 0x80 && bytes[i] != b'o') {
            return None;
        }
    }
    let body = body[i..].trim().trim_start_matches('*').trim();
    let after = body.strip_prefix("oxcruise-ignore-")?;
    let (kind, rest) = if let Some(r) = after.strip_prefix("next-line") {
        (SuppressionKind::NextLine, r)
    } else if let Some(r) = after.strip_prefix("line") {
        (SuppressionKind::Line, r)
    } else {
        let r = after.strip_prefix("file")?;
        (SuppressionKind::File, r)
    };
    // `-- reason` ends the rule list.
    let rest = rest.split("--").next().unwrap_or("");
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None; // e.g. `oxcruise-ignore-lines`
    }
    let rules = rest
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    Some(PendingSuppression {
        kind,
        rules,
        start,
        end,
    })
}

/// `/// <reference path="./x.d.ts" />` and friends.
fn triple_slash(body: &str, content_start: u32, stmt_start: u32, b: &mut FactsBuilder<'_>) {
    // A line comment's content starts after `//`, so triple-slash bodies begin with `/`.
    let Some(rest) = body.strip_prefix('/') else {
        return;
    };
    let rest = rest.trim_start();
    let (tag, ms_kind) = if rest.starts_with("<reference") {
        ("<reference", None)
    } else if rest.starts_with("<amd-dependency") {
        (
            "<amd-dependency",
            Some(DepKinds::TRIPLE_SLASH_AMD_DEPENDENCY),
        )
    } else {
        return;
    };
    let attrs = &rest[tag.len()..];
    let attr_base = (body.len() - rest.len() + tag.len()) as u32 + content_start;
    for (attr, kind) in [
        ("path", DepKinds::TRIPLE_SLASH_FILE_REFERENCE),
        ("types", DepKinds::TRIPLE_SLASH_TYPE_REFERENCE),
    ] {
        let Some((value, vs, ve)) = attr_value(attrs, attr) else {
            continue;
        };
        let (kinds, ms) = match ms_kind {
            Some(k) if attr == "path" => (DepKinds::TRIPLE_SLASH_DIRECTIVE | k, ModuleSystem::Amd),
            Some(_) => continue,
            None => (DepKinds::TRIPLE_SLASH_DIRECTIVE | kind, ModuleSystem::Tsd),
        };
        let span = Span::new(attr_base + vs as u32, attr_base + ve as u32);
        b.push_dep(value, kinds, ms, span, stmt_start);
    }
}

/// Find `name="value"` (or single quotes) in `attrs`; returns the value and its byte range.
fn attr_value<'a>(attrs: &'a str, name: &str) -> Option<(&'a str, usize, usize)> {
    let mut search = 0;
    while let Some(i) = attrs[search..].find(name) {
        let at = search + i;
        search = at + name.len();
        let before_ok = at == 0 || attrs.as_bytes()[at - 1].is_ascii_whitespace();
        let after = attrs[at + name.len()..].trim_start();
        if !before_ok || !after.starts_with('=') {
            continue;
        }
        let after = after[1..].trim_start();
        let quote = after.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let val_start = attrs.len() - after.len() + 1;
        let len = attrs[val_start..].find(quote)?;
        return Some((
            &attrs[val_start..val_start + len],
            val_start,
            val_start + len,
        ));
    }
    None
}

fn jsdoc_export_flags(body: &str) -> ExportFlags {
    let bytes = body.as_bytes();
    if memchr::memchr(b'@', bytes).is_none() {
        return ExportFlags::empty();
    }
    let mut flags = ExportFlags::empty();
    let mut pos = 0;
    while let Some(rel) = memchr::memchr(b'@', &bytes[pos..]) {
        let at = pos + rel;
        let start = at + 1;
        pos = start;
        if at > 0 && !bytes[at - 1].is_ascii_whitespace() && bytes[at - 1] != b'*' {
            continue;
        }
        let rest = &body[start..];
        let is_word = |tag: &str| {
            rest.strip_prefix(tag).is_some_and(|after| {
                after.is_empty()
                    || !matches!(after.as_bytes()[0], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_')
            })
        };
        match rest.as_bytes().first().copied() {
            Some(b'p') if is_word("public") => flags |= ExportFlags::PUBLIC,
            Some(b'i') if is_word("internal") => flags |= ExportFlags::INTERNAL,
            Some(b'i') if is_word("ignore") => flags |= ExportFlags::IGNORE,
            Some(b'a') if is_word("alpha") => flags |= ExportFlags::ALPHA,
            Some(b'b') if is_word("beta") => flags |= ExportFlags::BETA,
            Some(b'd') if is_word("deprecated") => flags |= ExportFlags::DEPRECATED,
            _ => {}
        }
    }
    flags
}

fn jsdoc_export_tags(body: &str, custom_wanted: &[String]) -> (ExportFlags, Vec<String>) {
    let bytes = body.as_bytes();
    if memchr::memchr(b'@', bytes).is_none() {
        return (ExportFlags::empty(), vec![]);
    }
    let mut flags = ExportFlags::empty();
    let mut custom = vec![];
    let mut pos = 0;
    while let Some(rel) = memchr::memchr(b'@', &bytes[pos..]) {
        let at = pos + rel;
        let start = at + 1;
        pos = start;
        if at > 0 && !bytes[at - 1].is_ascii_whitespace() && bytes[at - 1] != b'*' {
            continue;
        }
        let rest = &body[start..];
        let tag_len = rest
            .bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            .count();
        if tag_len == 0 {
            continue;
        }
        let tag = &rest[..tag_len];
        match tag {
            "public" => flags |= ExportFlags::PUBLIC,
            "internal" => flags |= ExportFlags::INTERNAL,
            "ignore" => flags |= ExportFlags::IGNORE,
            "alpha" => flags |= ExportFlags::ALPHA,
            "beta" => flags |= ExportFlags::BETA,
            "deprecated" => flags |= ExportFlags::DEPRECATED,
            other
                if custom_wanted.iter().any(|w| w == other)
                    && !custom.iter().any(|c| c == other) =>
            {
                custom.push(other.to_string());
            }
            _ => {}
        }
    }
    (flags, custom)
}

/// `JSDoc` `@import {X} from "y"` tags and `import("y")` type expressions.
fn jsdoc(body: &str, content_start: u32, stmt_start: u32, b: &mut FactsBuilder<'_>) {
    let bytes = body.as_bytes();
    let mut search = 0;
    while let Some(rel) = FIND_IMPORT.find(&bytes[search..]) {
        let start = search + rel;
        let after = start + "import".len();
        search = after;
        if start > 0 && bytes[start - 1] == b'@' {
            if let Some(f) = body[after..].find("from") {
                let tail = &body[after + f + 4..];
                if let Some((v, s, e)) = first_quoted(tail) {
                    let base = (after + f + 4) as u32 + content_start;
                    b.push_dep(
                        v,
                        DepKinds::JSDOC | DepKinds::JSDOC_IMPORT_TAG | DepKinds::TYPE_ONLY,
                        ModuleSystem::Esm,
                        Span::new(base + s as u32, base + e as u32),
                        stmt_start,
                    );
                }
            }
        } else if bytes.get(after) == Some(&b'(') {
            let at = after + 1;
            let before_ok = body[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_');
            if !before_ok {
                continue;
            }
            if let Some((v, s, e)) = first_quoted(&body[at..]) {
                // The quote must open the argument: `import("x")`, not `import(foo("x"))`.
                if body[at..at + s - 1].trim().is_empty() {
                    let base = at as u32 + content_start;
                    b.push_dep(
                        v,
                        DepKinds::JSDOC | DepKinds::JSDOC_BRACKET_IMPORT | DepKinds::TYPE_ONLY,
                        ModuleSystem::Esm,
                        Span::new(base + s as u32, base + e as u32),
                        stmt_start,
                    );
                }
            }
        }
    }
}

/// `@jsxImportSource <pkg>` pragma at the start of a comment line (ignoring mentions inside prose).
fn jsx_import_source(body: &str, content_start: u32, stmt_start: u32, b: &mut FactsBuilder<'_>) {
    if FIND_JSX_IMPORT_SOURCE.find(body.as_bytes()).is_none() {
        return;
    }
    let mut line_start = 0usize;
    for raw_line in body.split('\n') {
        let trimmed_start = raw_line
            .bytes()
            .take_while(|&ch| ch.is_ascii_whitespace())
            .count();
        let after_ws = &raw_line[trimmed_start..];
        let star_len = after_ws.bytes().take_while(|&ch| ch == b'*').count();
        let after_stars = &after_ws[star_len..];
        let after_stars_ws = after_stars
            .bytes()
            .take_while(|&ch| ch.is_ascii_whitespace())
            .count();
        let line_body = &after_stars[after_stars_ws..];
        if let Some(after_tag) = line_body.strip_prefix("@jsxImportSource")
            && let Some(first_ch) = after_tag.as_bytes().first()
            && first_ch.is_ascii_whitespace()
        {
            let ws_after_tag = after_tag
                .bytes()
                .take_while(|&ch| ch.is_ascii_whitespace())
                .count();
            let val_rest = &after_tag[ws_after_tag..];
            let val_len = val_rest
                .bytes()
                .take_while(|&ch| !ch.is_ascii_whitespace())
                .count();
            let spec = &val_rest[..val_len];
            let base = spec.trim_end_matches('/');
            if !base.is_empty()
                && !base.starts_with(['"', '\'', '`', '(', '{', '['])
                && !base.contains('*')
            {
                let spec_offset = line_start
                    + trimmed_start
                    + star_len
                    + after_stars_ws
                    + "@jsxImportSource".len()
                    + ws_after_tag;
                let span_start = content_start + spec_offset as u32;
                let runtime_spec = format!("{base}/jsx-runtime");
                b.push_dep(
                    &runtime_spec,
                    DepKinds::IMPORT,
                    ModuleSystem::Esm,
                    Span::new(span_start, span_start + val_len as u32),
                    stmt_start,
                );
                if b.opts.symbols {
                    b.imports.push(ImportFact {
                        specifier: runtime_spec,
                        imported: "*".to_string(),
                        local: None,
                        is_type: false,
                        module_system: ModuleSystem::Esm,
                        refs: UsedRefs::Opaque,
                    });
                }
            }
        }
        line_start += raw_line.len() + 1;
    }
}

/// First `"..."` or `'...'` in `s`, as `(value, start, end)` of the value.
fn first_quoted(s: &str) -> Option<(&str, usize, usize)> {
    let (qi, q) = s.char_indices().find(|(_, c)| *c == '"' || *c == '\'')?;
    let rest = &s[qi + 1..];
    let len = rest.find(q)?;
    Some((&rest[..len], qi + 1, qi + 1 + len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_suppression_accepts_vertical_tab_and_form_feed_prefixes() {
        for body in [
            "\x0boxcruise-ignore-next-line no-foo",
            "\x0coxcruise-ignore-next-line no-foo",
            "\x0b*\x0coxcruise-ignore-line no-foo",
            "*\x0boxcruise-ignore-file no-foo",
        ] {
            let parsed = parse_suppression(body, 0, body.len() as u32)
                .unwrap_or_else(|| panic!("expected suppression for {body:?}"));
            assert_eq!(parsed.rules, ["no-foo"]);
        }
    }
}
