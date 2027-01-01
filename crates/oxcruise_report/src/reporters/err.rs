use std::io::{self, Write};
use std::path::Path;

use oxcruise_core::{Graph, ModuleKind, ViolationLevel};
use rustc_hash::FxHashMap;

use super::ReporterOptions;
use crate::{CruiseResult, Summary, ViolationKind, ViolationOut};

type CachedFile = (String, Vec<usize>);
type FileCache = FxHashMap<String, Option<CachedFile>>;
const FILE_CACHE_LIMIT: usize = 64;

struct Paint(bool);

impl Paint {
    fn wrap(&self, code: &str, s: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn bold(&self, s: &str) -> String {
        self.wrap("1", s)
    }
    fn dim(&self, s: &str) -> String {
        self.wrap("2", s)
    }
    fn level(&self, s: ViolationLevel, text: &str) -> String {
        match s {
            ViolationLevel::Error => self.wrap("1;31", text),
            ViolationLevel::Warn => self.wrap("1;33", text),
        }
    }
}

pub(super) fn render(
    result: &CruiseResult,
    opts: &ReporterOptions,
    long: bool,
    out: &mut dyn Write,
) -> io::Result<()> {
    let parse_errors = result
        .modules
        .iter()
        .filter_map(|m| m.parse_error.as_deref().map(|err| (m.path.as_str(), err)));
    render_parts(
        &result.root,
        parse_errors,
        &result.warnings,
        &result.violations,
        &result.summary,
        opts,
        long,
        out,
    )
}

#[expect(clippy::too_many_arguments)]
pub(super) fn render_from_graph(
    root: &Path,
    graph: &Graph,
    warnings: &[String],
    violations: &[ViolationOut],
    summary: &Summary,
    opts: &ReporterOptions,
    long: bool,
    out: &mut dyn Write,
) -> io::Result<()> {
    let parse_errors = graph
        .modules()
        .iter()
        .filter(|m| m.kind != ModuleKind::Unresolved)
        .filter_map(|m| m.parse_error.as_deref().map(|err| (m.path.as_str(), err)));
    render_parts(
        root,
        parse_errors,
        warnings,
        violations,
        summary,
        opts,
        long,
        out,
    )
}

#[expect(clippy::too_many_arguments)]
fn render_parts<'a>(
    root: &Path,
    parse_errors: impl Iterator<Item = (&'a str, &'a str)>,
    warnings: &[String],
    violations: &[ViolationOut],
    summary: &Summary,
    opts: &ReporterOptions,
    long: bool,
    out: &mut dyn Write,
) -> io::Result<()> {
    let p = Paint(opts.color);

    for (path, err) in parse_errors {
        writeln!(
            out,
            "{} could not parse {path}: {err}",
            p.level(ViolationLevel::Warn, "warning:"),
        )?;
    }
    for w in warnings {
        writeln!(out, "{} {w}", p.level(ViolationLevel::Warn, "warning:"))?;
    }

    let mut file_cache: FileCache = FxHashMap::default();
    for v in violations {
        writeln!(
            out,
            "{}{}: {}",
            p.level(v.level, v.level.as_str()),
            p.dim(&format!("[{}]", v.rule)),
            p.bold(&v.message)
        )?;
        match (v.line, v.col) {
            (Some(l), Some(c)) => writeln!(out, "  {} {}:{l}:{c}", p.dim("-->"), v.from)?,
            _ => writeln!(out, "  {} {}", p.dim("-->"), v.from)?,
        }
        snippet(root, v, &p, &mut file_cache, out)?;
        if let Some(to) = &v.to
            && v.kind == ViolationKind::Dependency
        {
            writeln!(out, "   {} imports {to}", p.dim("="))?;
        }
        cycle(v, &p, out)?;
        writeln!(out)?;
    }

    if long {
        let mut seen: Vec<&str> = vec![];
        for v in violations {
            if seen.contains(&v.rule.as_str()) {
                continue;
            }
            seen.push(&v.rule);
            if let Some((_, docs)) = opts.rule_docs.iter().find(|(n, _)| *n == v.rule) {
                writeln!(out, "{}", p.bold(&format!("About `{}`", v.rule)))?;
                for line in docs.lines() {
                    writeln!(out, "  {line}")?;
                }
                writeln!(out)?;
            }
        }
    }

    let s = summary;
    let total = s.error + s.warn;
    if total == 0 {
        writeln!(
            out,
            "{} no violations found in {} modules, {} dependencies",
            p.wrap("1;32", "✔"),
            s.total_modules,
            s.total_dependencies
        )?;
    } else {
        writeln!(
            out,
            "{} {total} violation{} ({} error{}, {} warning{}) in {} modules, {} dependencies",
            p.wrap("1;31", "✖"),
            if total == 1 { "" } else { "s" },
            s.error,
            if s.error == 1 { "" } else { "s" },
            s.warn,
            if s.warn == 1 { "" } else { "s" },
            s.total_modules,
            s.total_dependencies,
        )?;
    }
    if s.suppressed > 0 {
        writeln!(out, "  {} suppressed by comments", s.suppressed)?;
    }
    if s.baselined > 0 {
        writeln!(out, "  {} hidden by baseline", s.baselined)?;
    }
    Ok(())
}

fn snippet(
    root: &Path,
    v: &ViolationOut,
    p: &Paint,
    file_cache: &mut FileCache,
    out: &mut dyn Write,
) -> io::Result<()> {
    let (Some(line), Some(col)) = (v.line, v.col) else {
        return Ok(());
    };
    if !file_cache.contains_key(&v.from) {
        if file_cache.len() >= FILE_CACHE_LIMIT {
            file_cache.clear();
        }
        let contents = std::fs::read_to_string(root.join(&v.from)).ok().map(|s| {
            let mut starts = vec![0usize];
            starts.extend(
                s.bytes()
                    .enumerate()
                    .filter_map(|(i, b)| (b == b'\n').then_some(i + 1)),
            );
            (s, starts)
        });
        file_cache.insert(v.from.clone(), contents);
    }
    let entry = file_cache.get(&v.from).and_then(Option::as_ref);
    let Some((text, starts)) = entry else {
        return Ok(());
    };
    let Some(line_idx) = (line as usize).checked_sub(1) else {
        return Ok(());
    };
    let Some(&start) = starts.get(line_idx) else {
        return Ok(());
    };
    let end = starts.get(line_idx + 1).copied().unwrap_or(text.len());
    let src = text[start..end].trim_end_matches(['\r', '\n']);
    let gutter = line.to_string();
    let pad = " ".repeat(gutter.len());
    let len = v
        .end_col
        .and_then(|ec| v.col.map(|c| ec.saturating_sub(c).max(1)))
        .unwrap_or(1) as usize;
    writeln!(out, " {pad} {}", p.dim("|"))?;
    writeln!(out, " {} {} {src}", p.dim(&gutter), p.dim("|"))?;
    writeln!(
        out,
        " {pad} {} {}{}",
        p.dim("|"),
        " ".repeat((col as usize).saturating_sub(1)),
        p.level(v.level, &"^".repeat(len.max(1)))
    )
}

/// A cycle drawn as a loop, like oxlint's no-cycle.
fn cycle(v: &ViolationOut, p: &Paint, out: &mut dyn Write) -> io::Result<()> {
    if v.path.is_empty() {
        return Ok(());
    }
    let n = v.path.len();
    let label = if v.kind == ViolationKind::Reachability {
        "path"
    } else {
        "cycle"
    };
    writeln!(out, "   {} {label}:", p.dim("="))?;
    if n == 1 {
        return writeln!(
            out,
            "     {} {} {}",
            p.dim("╰─▶"),
            v.path[0].module,
            p.dim("(imports itself)")
        );
    }
    for (i, hop) in v.path.iter().enumerate() {
        let lead = match (i, v.kind) {
            (0, ViolationKind::Cycle) => "╭─▶",
            (_, ViolationKind::Cycle) if i == n - 1 => "╰──",
            (_, ViolationKind::Cycle) => "│  ",
            (0, _) => "   ",
            _ => " └▶",
        };
        writeln!(out, "     {} {}", p.dim(lead), hop.module)?;
    }
    Ok(())
}
