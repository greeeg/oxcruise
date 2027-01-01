//! Extracts top-level ESM `import` and `export` statements (and top-level MDX
//! `{/* oxcruise-ignore-* */}` suppression comments) from `.mdx` files.
//!
//! Skips YAML (`---`) and TOML (`+++`) frontmatter as well as `CommonMark` fenced
//! code blocks. All byte offsets map back to the original `.mdx` file.

use oxc_allocator::Allocator;
use oxc_ast::ast::Statement;
use oxc_parser::{Parser, ParserReturn};
use oxc_span::{GetSpan, SourceType};

use crate::comments;
use crate::facts::FactsBuilder;

/// Maximum number of fallback blank-line extensions when delimiters are already balanced.
const MAX_BLANK_EXTENSIONS: usize = 4;

pub(crate) fn extract(allocator: &Allocator, source: &str, builder: &mut FactsBuilder<'_>) {
    let mut pos = skip_frontmatter(source);
    let mut fence: Option<(u8, usize)> = None;
    let mut may_have_mdx_comment_close = true;
    let mut in_paragraph = false;

    while pos < source.len() {
        let (line, next_pos) = next_line(source, pos);
        let trimmed = trim_start_fast(line);

        if let Some((fence_ch, fence_len)) = fence {
            if trimmed.as_bytes().first() == Some(&fence_ch)
                && is_closing_fence(trimmed, fence_ch, fence_len)
            {
                fence = None;
                in_paragraph = false;
            }
            pos = next_pos;
            continue;
        }

        let Some(&first) = trimmed.as_bytes().first() else {
            in_paragraph = false;
            pos = next_pos;
            continue;
        };

        match first {
            b'`' | b'~' => {
                if let Some(open) = parse_opening_fence(trimmed) {
                    fence = Some(open);
                    in_paragraph = false;
                    pos = next_pos;
                    continue;
                }
                in_paragraph = true;
                pos = next_pos;
            }
            b'{' if trimmed.starts_with("{/*") => {
                pos = scan_mdx_comment(
                    source,
                    pos,
                    line,
                    trimmed,
                    next_pos,
                    &mut may_have_mdx_comment_close,
                    builder,
                );
                in_paragraph = false;
            }
            b'i' | b'e'
                if !in_paragraph && trimmed.len() == line.len() && starts_esm_statement(line) =>
            {
                pos = parse_esm_block(allocator, source, pos, next_pos, builder);
                in_paragraph = false;
            }
            b'#' | b'-' | b'*' | b'_' | b'/' | b'<' => {
                in_paragraph = !ends_without_paragraph(trimmed);
                pos = next_pos;
            }
            _ => {
                in_paragraph = true;
                pos = next_pos;
            }
        }
    }
}

/// Fast-path `trim_start`: avoids UTF-8 decoding when the first byte is printable ASCII.
#[inline]
fn trim_start_fast(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b' ' || (0x09..=0x0d).contains(&b) {
            i += 1;
        } else if b < 0x80 {
            return &s[i..];
        } else {
            return s[i..].trim_start();
        }
    }
    ""
}

/// Returns `(line_without_eol, next_line_start)` starting at `pos`.
#[inline]
fn next_line(source: &str, pos: usize) -> (&str, usize) {
    let bytes = source.as_bytes();
    match memchr::memchr(b'\n', &bytes[pos..]) {
        Some(rel) => {
            let mut end = pos + rel;
            if end > pos && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            (&source[pos..end], pos + rel + 1)
        }
        None => {
            let mut end = source.len();
            if end > pos && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            (&source[pos..end], source.len())
        }
    }
}

/// Skips an optional UTF-8 BOM and an optional YAML (`---`) or TOML (`+++`) frontmatter block.
fn skip_frontmatter(source: &str) -> usize {
    let start = if source.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    if start >= source.len() {
        return start;
    }
    let (first_line, mut pos) = next_line(source, start);
    let delim = if is_frontmatter_delim(first_line, "---") {
        "---"
    } else if is_frontmatter_delim(first_line, "+++") {
        "+++"
    } else {
        return start;
    };

    while pos < source.len() {
        let (line, next_pos) = next_line(source, pos);
        if is_frontmatter_delim(line, delim) {
            return next_pos;
        }
        pos = next_pos;
    }

    // No closing delimiter (e.g. a Markdown horizontal rule `---`).
    start
}

fn is_frontmatter_delim(line: &str, delim: &str) -> bool {
    line.strip_prefix(delim)
        .is_some_and(|rest| rest.bytes().all(|b| b == b' ' || b == b'\t'))
}

/// `CommonMark` fenced code block opener on `trimmed = line.trim_start()`.
fn parse_opening_fence(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    // Backtick fence info strings cannot contain backticks (excludes inline ```code```).
    if first == b'`' && info.as_bytes().contains(&b'`') {
        return None;
    }
    Some((first, len))
}

fn is_closing_fence(trimmed: &str, fence_ch: u8, min_len: usize) -> bool {
    let len = trimmed.bytes().take_while(|&b| b == fence_ch).count();
    len >= min_len && trimmed[len..].bytes().all(|b| b == b' ' || b == b'\t')
}

#[inline]
fn ends_without_paragraph(trimmed: &str) -> bool {
    match trimmed.as_bytes().first().copied() {
        Some(b'#') => is_atx_heading(trimmed),
        Some(b'-' | b'*' | b'_') => is_thematic_break(trimmed),
        Some(b'/' | b'<') => {
            let line = trimmed.trim_end();
            line == "/>" || (line.starts_with('<') && line.ends_with('>'))
        }
        _ => false,
    }
}

fn is_atx_heading(trimmed: &str) -> bool {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        && trimmed
            .as_bytes()
            .get(hashes)
            .is_none_or(|&b| b == b' ' || b == b'\t')
}

fn is_thematic_break(trimmed: &str) -> bool {
    let Some(&first) = trimmed.as_bytes().first() else {
        return false;
    };
    if !matches!(first, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0;
    for b in trimmed.bytes() {
        if b == first {
            count += 1;
        } else if b != b' ' && b != b'\t' {
            return false;
        }
    }
    count >= 3
}

/// Scans a top-level `{/* ... */}` comment for `oxcruise-ignore-*` directives.
fn scan_mdx_comment(
    source: &str,
    line_start: usize,
    line: &str,
    trimmed: &str,
    next_line_start: usize,
    may_have_close: &mut bool,
    builder: &mut FactsBuilder<'_>,
) -> usize {
    if !*may_have_close {
        return next_line_start;
    }
    let open_pos = line_start + (line.len() - trimmed.len());
    let body_start = open_pos + "{/*".len();
    let Some(rel_close) = source[body_start..].find("*/}") else {
        *may_have_close = false;
        return next_line_start;
    };
    let body = &source[body_start..body_start + rel_close];
    let close_end = body_start + rel_close + "*/}".len();
    if let Some(s) = comments::parse_suppression(body, open_pos as u32, close_end as u32) {
        builder.suppressions.push(s);
    }
    // Advance past the line containing the closing `*/}`.
    match memchr::memchr(b'\n', &source.as_bytes()[close_end..]) {
        Some(nl) => close_end + nl + 1,
        None => source.len(),
    }
}

/// True if a column-0 line can start a top-level MDX ESM `import` or `export` statement.
/// Validates the second token so Markdown prose such as `"export your data"` or
/// `"import statements are hoisted"` skips `oxc_parser` completely.
#[inline]
fn starts_esm_statement(line: &str) -> bool {
    let bytes = line.as_bytes();
    if bytes.len() < 6 || (bytes[0] != b'i' && bytes[0] != b'e') {
        return false;
    }
    if let Some(rest) = line.strip_prefix("import") {
        if rest.is_empty()
            || rest.starts_with(['{', '*', '\'', '"'])
            || rest.starts_with("/*")
            || rest.starts_with("//")
        {
            return true;
        }
        if !rest.starts_with([' ', '\t']) {
            return false;
        }
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if trimmed.is_empty()
            || trimmed.starts_with(['{', '*', '\'', '"'])
            || trimmed.starts_with("/*")
            || trimmed.starts_with("//")
        {
            return true;
        }
        let (word, after_word) = split_js_ident(trimmed);
        if word.is_empty() {
            return false;
        }
        if matches!(word, "type" | "defer" | "source") {
            return true;
        }
        let after = after_word.trim_start_matches([' ', '\t']);
        return after.is_empty()
            || after.starts_with('=')
            || after.strip_prefix(',').is_some_and(|r| {
                let r = r.trim_start_matches([' ', '\t']);
                r.is_empty()
                    || r.starts_with(['{', '*'])
                    || r.starts_with("/*")
                    || r.starts_with("//")
            })
            || after.starts_with("/*")
            || after.starts_with("//")
            || after.strip_prefix("from").is_some_and(|r| {
                let r = r.trim_start_matches([' ', '\t']);
                r.is_empty()
                    || r.starts_with(['\'', '"'])
                    || r.starts_with("/*")
                    || r.starts_with("//")
            });
    }
    if let Some(rest) = line.strip_prefix("export") {
        if rest.is_empty()
            || rest.starts_with(['{', '*'])
            || rest.starts_with("/*")
            || rest.starts_with("//")
        {
            return true;
        }
        if !rest.starts_with([' ', '\t']) {
            return false;
        }
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if trimmed.is_empty()
            || trimmed.starts_with(['{', '*'])
            || trimmed.starts_with("/*")
            || trimmed.starts_with("//")
        {
            return true;
        }
        let (word, _) = split_js_ident(trimmed);
        return matches!(
            word,
            "default"
                | "const"
                | "let"
                | "var"
                | "function"
                | "async"
                | "class"
                | "type"
                | "interface"
                | "enum"
                | "abstract"
                | "declare"
                | "namespace"
                | "module"
                | "using"
        );
    }
    false
}

fn split_js_ident(s: &str) -> (&str, &str) {
    let mut end = 0;
    for (i, ch) in s.char_indices() {
        let ok = if i == 0 {
            ch.is_alphabetic() || ch == '_' || ch == '$'
        } else {
            ch.is_alphanumeric() || ch == '_' || ch == '$'
        };
        if !ok {
            break;
        }
        end = i + ch.len_utf8();
    }
    (&s[..end], &s[end..])
}

/// Scans forward from `from` until the start of the next blank line (or EOF).
fn scan_to_blank_line(source: &str, mut pos: usize) -> usize {
    while pos < source.len() {
        let (line, next_pos) = next_line(source, pos);
        if line.trim().is_empty() {
            return pos;
        }
        pos = next_pos;
    }
    source.len()
}

/// Skips blank lines starting at `pos`, then scans to the next blank line (or EOF).
fn extend_past_blank_lines(source: &str, mut pos: usize) -> usize {
    while pos < source.len() {
        let (line, next_pos) = next_line(source, pos);
        if !line.trim().is_empty() {
            return scan_to_blank_line(source, pos);
        }
        pos = next_pos;
    }
    source.len()
}

fn parse_esm_block(
    allocator: &Allocator,
    source: &str,
    block_start: usize,
    next_line_start: usize,
    builder: &mut FactsBuilder<'_>,
) -> usize {
    let mut end = scan_to_blank_line(source, next_line_start);
    let mut extensions = 0;

    loop {
        let text = &source[block_start..end];
        let ret = Parser::new(allocator, text, SourceType::tsx())
            .with_options(crate::parse_options())
            .parse();

        if !ret.fatal_error && ret.diagnostics.is_empty() {
            return handle_clean_parse(
                allocator,
                &ret,
                text,
                block_start,
                next_line_start,
                builder,
            );
        }

        let trimmed_len = text.trim_end().len();
        let err_span = first_error_span(&ret);
        let is_eof_error = err_span.is_none_or(|(_, err_end)| err_end >= trimmed_len);

        if is_eof_error && end < source.len() && extensions < MAX_BLANK_EXTENSIONS {
            match scan_balanced_end(source, block_start, end) {
                BalancedScan::BalancedAt(next) if next > end => {
                    end = next;
                    extensions += 1;
                    continue;
                }
                BalancedScan::AlreadyBalanced => {
                    let next = extend_past_blank_lines(source, end);
                    if next > end {
                        end = next;
                        extensions += 1;
                        continue;
                    }
                }
                BalancedScan::UnclosedAtEof | BalancedScan::BalancedAt(_) => {}
            }
        }

        // Try shrinking to a valid leading ESM prefix before the error (e.g. no blank line
        // between an `import`/`export` and `# Heading`, `<Component />`, or an ASI trap).
        let err_pos = err_span.map_or(trimmed_len, |(s, _)| s);
        if let Some(consumed) =
            try_shrink_and_collect(allocator, &ret, text, block_start, err_pos, builder)
        {
            return block_start + consumed;
        }

        // Malformed top-level ESM: record the first diagnostic and advance past this line so
        // subsequent valid ESM blocks in the file are still extracted.
        let msg = ret
            .diagnostics
            .first()
            .map_or_else(|| "parse error".to_string(), |d| d.message.to_string());
        builder.parse_error.get_or_insert(msg);
        return next_line_start;
    }
}

fn handle_clean_parse(
    allocator: &Allocator,
    ret: &ParserReturn<'_>,
    text: &str,
    block_start: usize,
    next_line_start: usize,
    builder: &mut FactsBuilder<'_>,
) -> usize {
    let body = &ret.program.body;
    if body.is_empty() {
        return block_start + text.len();
    }
    let leading_esm = body
        .iter()
        .take_while(|s| s.is_module_declaration())
        .count();
    if leading_esm == body.len() {
        crate::collect_parsed(ret, text, block_start as u32, builder);
        return block_start + text.len();
    }
    if leading_esm == 0 {
        return next_line_start;
    }
    let last_esm_end = body[leading_esm - 1].span().end as usize;
    let next_stmt_start = body[leading_esm].span().start as usize;
    let cut = cut_preserving_trailing_comment(text, last_esm_end, next_stmt_start);
    if !body[leading_esm..]
        .iter()
        .any(Statement::is_module_declaration)
    {
        crate::collect_parsed_prefix(ret, text, cut, leading_esm, block_start as u32, builder);
        return block_start + cut;
    }
    if collect_clean_esm_prefix(allocator, text, cut, block_start, builder) {
        return block_start + cut;
    }
    if cut != last_esm_end
        && collect_clean_esm_prefix(allocator, text, last_esm_end, block_start, builder)
    {
        return block_start + last_esm_end;
    }
    next_line_start
}

fn try_shrink_and_collect(
    allocator: &Allocator,
    ret: &ParserReturn<'_>,
    text: &str,
    block_start: usize,
    err_pos: usize,
    builder: &mut FactsBuilder<'_>,
) -> Option<usize> {
    let mut candidates = [None, None];
    let mut count = 0;

    // Candidate (a): end of the last leading ESM statement ending at or before `err_pos`.
    let last_esm_end = ret
        .program
        .body
        .iter()
        .take_while(|s| s.is_module_declaration() && (s.span().end as usize) <= err_pos)
        .last()
        .map(|s| s.span().end as usize);
    if let Some(end) = last_esm_end
        && end > 0
        && end < text.len()
    {
        let cut = cut_preserving_trailing_comment(text, end, err_pos);
        candidates[count] = Some(cut);
        count += 1;
    }

    // Candidate (b): end of the line immediately before `err_pos` (handles ASI traps like
    // `export const x = foo\n(markdown note)` and EOF errors on a trailing broken line).
    let search_end = err_pos.min(text.trim_end().len());
    if let Some(nl) = text[..search_end].rfind('\n') {
        let cut = nl + 1;
        if cut > 0 && cut < text.len() && !candidates[..count].contains(&Some(cut)) {
            candidates[count] = Some(cut);
            count += 1;
        }
    }

    for cut in candidates[..count].iter().flatten().copied() {
        if let Some(consumed) = try_prefix(allocator, text, cut, block_start, builder) {
            return Some(consumed);
        }
    }
    None
}

/// Re-parses `&text[..cut]`. If it parses cleanly with at least one leading ESM statement,
/// collects the leading ESM statements and returns the number of bytes consumed.
fn try_prefix(
    allocator: &Allocator,
    text: &str,
    cut: usize,
    block_start: usize,
    builder: &mut FactsBuilder<'_>,
) -> Option<usize> {
    let prefix = &text[..cut];
    let ret = Parser::new(allocator, prefix, SourceType::tsx())
        .with_options(crate::parse_options())
        .parse();
    if ret.fatal_error || !ret.diagnostics.is_empty() {
        return None;
    }
    let body = &ret.program.body;
    let leading_esm = body
        .iter()
        .take_while(|s| s.is_module_declaration())
        .count();
    if leading_esm == 0 {
        return None;
    }
    if leading_esm == body.len() {
        crate::collect_parsed(&ret, prefix, block_start as u32, builder);
        return Some(cut);
    }
    let last_esm_end = body[leading_esm - 1].span().end as usize;
    let next_stmt_start = body[leading_esm].span().start as usize;
    let inner_cut = cut_preserving_trailing_comment(prefix, last_esm_end, next_stmt_start);
    if !body[leading_esm..]
        .iter()
        .any(Statement::is_module_declaration)
    {
        crate::collect_parsed_prefix(
            &ret,
            prefix,
            inner_cut,
            leading_esm,
            block_start as u32,
            builder,
        );
        return Some(inner_cut);
    }
    if collect_clean_esm_prefix(allocator, prefix, inner_cut, block_start, builder) {
        return Some(inner_cut);
    }
    if inner_cut != last_esm_end
        && collect_clean_esm_prefix(allocator, prefix, last_esm_end, block_start, builder)
    {
        return Some(last_esm_end);
    }
    None
}

fn collect_clean_esm_prefix(
    allocator: &Allocator,
    text: &str,
    cut: usize,
    block_start: usize,
    builder: &mut FactsBuilder<'_>,
) -> bool {
    let prefix = &text[..cut];
    let ret = Parser::new(allocator, prefix, SourceType::tsx())
        .with_options(crate::parse_options())
        .parse();
    if ret.fatal_error
        || !ret.diagnostics.is_empty()
        || ret.program.body.is_empty()
        || !ret
            .program
            .body
            .iter()
            .all(Statement::is_module_declaration)
    {
        return false;
    }
    crate::collect_parsed(&ret, prefix, block_start as u32, builder);
    true
}

/// If a newline occurs between `stmt_end` and `limit`, extends the cut to include the rest of
/// `stmt_end`'s line (so a trailing `// oxcruise-ignore-line` comment stays attached).
fn cut_preserving_trailing_comment(text: &str, stmt_end: usize, limit: usize) -> usize {
    let bound = limit.min(text.len());
    if stmt_end < bound
        && let Some(nl) = text[stmt_end..bound].find('\n')
    {
        return stmt_end + nl + 1;
    }
    stmt_end
}

fn first_error_span(ret: &ParserReturn<'_>) -> Option<(usize, usize)> {
    let d = ret.diagnostics.first()?;
    let label = d.labels.first()?;
    let start = label.offset() as usize;
    Some((start, start + label.len() as usize))
}

enum BalancedScan {
    /// Delimiters are already balanced at `current_end` (e.g. `export const x =\n\n1`).
    AlreadyBalanced,
    /// Found a blank-line boundary past `current_end` where delimiters return to balanced.
    BalancedAt(usize),
    /// Reached EOF with unclosed delimiters, block comment, or template literal.
    UnclosedAtEof,
}

/// Scans `source[start..]` once to find where unclosed `{}`/`()`/`[]`/template/comment
/// delimiters return to depth 0 after `current_end`, avoiding quadratic blank-line re-parses.
fn scan_balanced_end(source: &str, start: usize, current_end: usize) -> BalancedScan {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut depth: usize = 0;
    let mut in_template = false;
    let mut template_expr_depths: Vec<usize> = Vec::new();
    let mut in_block_comment = false;
    let mut string_quote: u8 = 0;
    let mut checked_current_end = false;

    while i < len {
        if !checked_current_end && i >= current_end {
            checked_current_end = true;
            if depth == 0 && !in_template && !in_block_comment && string_quote == 0 {
                return BalancedScan::AlreadyBalanced;
            }
        }

        let b = bytes[i];

        if in_block_comment {
            if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
                if checked_current_end && depth == 0 && !in_template {
                    return BalancedScan::BalancedAt(scan_to_blank_line(source, i));
                }
                continue;
            }
            i += 1;
            continue;
        }

        if string_quote != 0 {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == string_quote || b == b'\n' {
                string_quote = 0;
            }
            i += 1;
            continue;
        }

        if in_template {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'`' {
                in_template = false;
                i += 1;
                if checked_current_end && depth == 0 {
                    return BalancedScan::BalancedAt(scan_to_blank_line(source, i));
                }
                continue;
            }
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
                template_expr_depths.push(depth);
                depth += 1;
                in_template = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        match b {
            b'/' if i + 1 < len && bytes[i + 1] == b'/' => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                in_block_comment = true;
                i += 2;
            }
            b'\'' | b'"' => {
                string_quote = b;
                i += 1;
            }
            b'`' => {
                in_template = true;
                i += 1;
            }
            b'{' | b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b')' | b']' => {
                if b == b'}'
                    && let Some(&saved) = template_expr_depths.last()
                    && depth == saved + 1
                {
                    template_expr_depths.pop();
                    depth = saved;
                    in_template = true;
                    i += 1;
                    continue;
                }
                depth = depth.saturating_sub(1);
                i += 1;
                if checked_current_end && depth == 0 && !in_template {
                    return BalancedScan::BalancedAt(scan_to_blank_line(source, i));
                }
            }
            _ => i += 1,
        }
    }

    if !checked_current_end && depth == 0 && !in_template && !in_block_comment && string_quote == 0
    {
        return BalancedScan::AlreadyBalanced;
    }
    BalancedScan::UnclosedAtEof
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use oxc_allocator::Allocator;

    use crate::{ExtractOptions, FileFacts, extract};

    fn run(source: &str) -> FileFacts {
        let opts = ExtractOptions {
            symbols: true,
            ..Default::default()
        };
        extract(Path::new("doc.mdx"), source, &opts, &Allocator::default())
    }

    fn specs(f: &FileFacts) -> Vec<&str> {
        f.deps.iter().map(|d| d.specifier.as_str()).collect()
    }

    fn export_names(f: &FileFacts) -> Vec<&str> {
        f.exports.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn skips_yaml_toml_crlf_bom_and_keeps_unclosed_hr() {
        let yaml = "---\ntitle: Hello\nimport fake from './yaml'\n---\n\nimport a from './a'\n";
        let f = run(yaml);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./a"]);
        assert_eq!(f.deps[0].loc.line, 6);

        let toml = "+++\ntitle = 'Hello'\nimport fake from './toml'\n+++\nimport b from './b'\n";
        let f = run(toml);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./b"]);
        assert_eq!(f.deps[0].loc.line, 5);

        let crlf_bom = "\u{feff}---  \r\ntitle: Hello\r\n---\r\n\r\nimport c from './c'\r\n";
        let f = run(crlf_bom);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./c"]);
        assert_eq!(f.deps[0].loc.line, 5);

        // Unclosed `---` is a horizontal rule, not frontmatter.
        let hr = "---\n\nimport d from './d'\n";
        let f = run(hr);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./d"]);
        assert_eq!(f.deps[0].loc.line, 3);
    }

    #[test]
    fn skips_fenced_code_blocks_and_handles_inline_code() {
        let src = "\
import real1 from './real1'

```ts
import fake1 from './fake1'
export const fakeExport = 1
```

~~~tsx
import fake2 from './fake2'
~~~

````md
```ts
import fake3 from './fake3'
```
````

- list item
  ```js
  import fake4 from './fake4'
  ```

Inline ```code``` should not open a fence.

import real2 from './real2'
";
        let f = run(src);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./real1", "./real2"]);
        assert!(f.exports.is_empty());
    }

    #[test]
    fn extracts_imports_type_imports_side_effects_and_reexports() {
        let src = "\
import './side-effect'
import {
  Alpha,
  Beta,
} from './components'
import type { Props } from './types'
export { a } from './re1'
export * from './re2'
export * as ns from './re3'
";
        let f = run(src);
        assert_eq!(f.parse_error, None);
        assert_eq!(
            specs(&f),
            [
                "./side-effect",
                "./components",
                "./types",
                "./re1",
                "./re2",
                "./re3"
            ]
        );
        assert_eq!(export_names(&f), ["a", "ns", "*"]);
    }

    #[test]
    fn handles_esm_immediately_followed_by_markdown_or_jsx() {
        let src = "\
import { FeatureTable } from './FeatureTable'
# Features

import { Badge } from './Badge'
<Badge label=\"new\" />
";
        let f = run(src);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./FeatureTable", "./Badge"]);
        assert_eq!(f.deps[0].loc.line, 1);
        assert_eq!(f.deps[1].loc.line, 4);
    }

    #[test]
    fn handles_multiline_exports_with_blank_lines_jsx_and_template_fences() {
        let src = "\
export const meta = {
  title: 'Guide',

  description: 'Spans a blank line',
}

export function Demo() {
  return <p>Don't forget!</p>
}

export const snippet = `
\\`\\`\\`ts
import fake from './inside-template'
\\`\\`\\`
`

import after from './after'
";
        let f = run(src);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./after"]);
        assert_eq!(export_names(&f), ["meta", "Demo", "snippet"]);
    }

    #[test]
    fn extracts_mid_document_and_eof_esm_and_ignores_indented_prose() {
        let src = "\
# Intro

  import files from the sidebar to begin.
importing data is easy.
exporting results works too.
import('./not-top-level-esm')

import mid from './mid'

Some paragraph.

export const end = 1";
        let f = run(src);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./mid"]);
        assert_eq!(export_names(&f), ["end"]);
    }

    #[test]
    fn malformed_esm_records_parse_error_and_continues() {
        let src = "\
import { from './broken'

import ok from './ok'
";
        let f = run(src);
        assert!(f.parse_error.is_some());
        assert_eq!(specs(&f), ["./ok"]);

        let unclosed = "\
export const broken = {

import stillOk from './still-ok'
";
        let f = run(unclosed);
        assert!(f.parse_error.is_some());
        assert_eq!(specs(&f), ["./still-ok"]);
    }

    #[test]
    fn handles_asi_trap_before_markdown_parenthetical() {
        let src = "\
export const x = foo
(markdown note)

import a from './a'
";
        let f = run(src);
        assert_eq!(f.parse_error, None);
        assert_eq!(export_names(&f), ["x"]);
        assert_eq!(specs(&f), ["./a"]);
    }

    #[test]
    fn collects_mdx_and_js_suppression_comments() {
        let src = "\
{/* oxcruise-ignore-file no-orphans -- doc page */}

{/* oxcruise-ignore-next-line unused-exports -- frontmatter replacement */}
export const meta = { title: 'Hi' }

import a from './a'
// oxcruise-ignore-next-line no-circular
import b from './b'
import c from './c' // oxcruise-ignore-line no-restricted-imports
<Widget />
";
        let f = run(src);
        assert_eq!(f.parse_error, None);
        assert_eq!(f.file_suppressions.len(), 1);
        assert_eq!(f.file_suppressions[0].rules, ["no-orphans"]);
        assert_eq!(f.file_suppressions[0].loc.line, 1);

        assert_eq!(f.exports[0].name, "meta");
        assert_eq!(f.exports[0].suppressed, ["unused-exports"]);

        assert_eq!(f.deps[0].specifier, "./a");
        assert!(f.deps[0].suppressed.is_empty());
        assert_eq!(f.deps[1].specifier, "./b");
        assert_eq!(f.deps[1].suppressed, ["no-circular"]);
        assert_eq!(f.deps[2].specifier, "./c");
        assert_eq!(f.deps[2].suppressed, ["no-restricted-imports"]);
    }

    #[test]
    fn handles_many_blank_lines_unclosed_blocks_and_unclosed_mdx_comments() {
        use std::fmt::Write as _;
        // Export spanning 40 blank lines with trailing `as const` and template literal.
        let mut long_export = String::from("export const meta = {\n  a: 1,\n");
        for i in 0..40 {
            let _ = writeln!(long_export, "\n  k{i}: {i},");
        }
        long_export.push_str("} as const\n\nexport const x =\n\n1\n\nimport ok from './ok'\n");
        let f = run(&long_export);
        assert_eq!(f.parse_error, None);
        assert_eq!(export_names(&f), ["meta", "x"]);
        assert_eq!(specs(&f), ["./ok"]);

        // Unclosed export followed by many paragraphs and a valid import.
        let mut unclosed = String::from("import before from './before'\nexport const broken = {\n");
        for i in 0..50 {
            let _ = writeln!(unclosed, "\nParagraph {i}.");
        }
        unclosed.push_str("\nimport after from './after'\n");
        let f = run(&unclosed);
        assert!(f.parse_error.is_some());
        assert_eq!(specs(&f), ["./before", "./after"]);

        // Many unclosed `{/*` lines do not degrade or skip following imports.
        let mut comments = String::new();
        for i in 0..200 {
            let _ = writeln!(comments, "{{/* unclosed {i}");
        }
        comments.push_str("import tail from './tail'\n");
        let f = run(&comments);
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./tail"]);
    }

    #[test]
    fn ignores_esm_like_prose_in_paragraphs_and_validates_import_syntax() {
        let src = "\
For each collection, the ranker uses the first of these times that is set:
import enqueue, unzip start, parse enqueue, import start, parse start, and
collection creation.

Another paragraph that wraps onto a line starting with
export default settings or
import type of data or
import a from './not-esm-in-paragraph'

import enqueue, unzip start, and parse enqueue at the start of a paragraph.

import data from the database.

# Heading
import afterHeading from './after-heading'

---
import afterHr from './after-hr'

<Callout>
  Text
</Callout>
import afterJsx from './after-jsx'

import Default, { named } from './default-and-named'
import DefaultNs, * as ns from './default-and-ns'
import Multiline,
  { item } from './multiline-comma'
import MultilineFrom from
  './multiline-from'
";
        let f = run(src);
        assert_eq!(f.parse_error, None);
        assert_eq!(
            specs(&f),
            [
                "./after-heading",
                "./after-hr",
                "./after-jsx",
                "./default-and-named",
                "./default-and-ns",
                "./multiline-comma",
                "./multiline-from",
            ]
        );
    }

    #[test]
    fn form_feed_and_vertical_tab_blank_lines_end_paragraphs() {
        let f =
            run("Text\n\u{000c}\nimport x from './x.js'\nMore\n\u{000b}\nimport y from './y.js'\n");
        assert_eq!(f.parse_error, None);
        assert_eq!(specs(&f), ["./x.js", "./y.js"]);
    }
}
