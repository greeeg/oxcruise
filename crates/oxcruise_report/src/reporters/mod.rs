mod err;
mod github;
mod gitlab;
mod json;
mod markdown;
mod sarif;
mod text;

use std::io::{self, Write};

use oxcruise_graph::analyses::strongly_connected_all;

use crate::model::StreamedResult;
use crate::{CruiseResult, GraphReport, OutputFormat, Summary, violation_outs};

#[derive(Debug, Clone, Default)]
pub struct ReporterOptions {
    /// ANSI colors in `default` output (and forwarded to custom plugin reporters).
    pub color: bool,
    /// Rule documentation for `long`: `(rule name, docs)`.
    pub rule_docs: Vec<(String, String)>,
    /// Names of built-in rules, used by SARIF to emit `helpUri` only for documented built-ins.
    pub builtin_rules: Vec<String>,
}

/// Plugin-provided reporters (`-f acme/json-lines`). The `oxcruise` app implements this
/// on top of its napi callbacks; the core reporters never depend on it.
pub trait ExternalReporters: Send + Sync {
    /// Whether a loaded plugin provides the named reporter (`plugin/reporter`).
    fn reporter_exists(&self, _name: &str) -> bool {
        true
    }
    /// Render `result_json` (the native `json` format) with the named reporter.
    fn render(&self, name: &str, result_json: &str, color: bool) -> Result<String, String>;
}

/// Concrete buffered writer over `&mut dyn Write`: lets `serde_json` inline every byte write
/// into a `Vec<u8>` and flush in 64 KB chunks instead of making vtable calls per token.
pub(super) struct ChunkedWriter<'a> {
    buf: Vec<u8>,
    out: &'a mut dyn Write,
}

impl<'a> ChunkedWriter<'a> {
    const FLUSH_AT: usize = 64 * 1024;

    pub(super) fn new(out: &'a mut dyn Write) -> Self {
        Self {
            buf: Vec::with_capacity(Self::FLUSH_AT + 4096),
            out,
        }
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.out.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }
}

impl Write for ChunkedWriter<'_> {
    #[inline]
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= Self::FLUSH_AT {
            self.out.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(data.len())
    }

    #[inline]
    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= Self::FLUSH_AT {
            self.out.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.out.write_all(&self.buf)?;
            self.buf.clear();
        }
        self.out.flush()
    }
}

/// Render `result` in `format` to `out`.
pub fn render(
    format: &OutputFormat,
    result: &CruiseResult,
    opts: &ReporterOptions,
    external: Option<&dyn ExternalReporters>,
    out: &mut dyn Write,
) -> io::Result<()> {
    match format {
        OutputFormat::Human => err::render(result, opts, false, out),
        OutputFormat::Long => err::render(result, opts, true, out),
        OutputFormat::Json => {
            let mut w = ChunkedWriter::new(out);
            serde_json::to_writer_pretty(&mut w, result).map_err(io::Error::from)?;
            w.write_all(b"\n")?;
            w.finish()
        }
        OutputFormat::Github => github::render(result, out),
        OutputFormat::Gitlab => gitlab::render(result, out),
        OutputFormat::Markdown => markdown::render(result, out),
        OutputFormat::Sarif => sarif::render(result, &opts.builtin_rules, out),
        OutputFormat::Text => text::render(result, out),
        OutputFormat::External(name) => {
            let host = external.ok_or_else(|| {
                io::Error::other(format!(
                    "reporter `{name}` is provided by a plugin, which needs the npm package (`npx oxcruise`)"
                ))
            })?;
            let json = serde_json::to_string(result).map_err(io::Error::other)?;
            let rendered = host
                .render(name, &json, opts.color)
                .map_err(io::Error::other)?;
            out.write_all(rendered.as_bytes())
        }
    }
}

/// Render directly from a [`GraphReport`] without materialising an owned [`CruiseResult`].
pub fn render_graph(
    format: &OutputFormat,
    report: &GraphReport<'_>,
    opts: &ReporterOptions,
    external: Option<&dyn ExternalReporters>,
    out: &mut dyn Write,
) -> io::Result<()> {
    render_graph_with_pool(format, report, opts, external, None, out)
}

/// Like [`render_graph`], running parallel JSON serialization on `pool` so `--threads N` is
/// honored without spawning a second rayon thread pool or requiring `out: Send`.
pub fn render_graph_in_pool(
    pool: &rayon::ThreadPool,
    format: &OutputFormat,
    report: &GraphReport<'_>,
    opts: &ReporterOptions,
    external: Option<&dyn ExternalReporters>,
    out: &mut dyn Write,
) -> io::Result<()> {
    render_graph_with_pool(format, report, opts, external, Some(pool), out)
}

fn render_graph_with_pool(
    format: &OutputFormat,
    report: &GraphReport<'_>,
    opts: &ReporterOptions,
    external: Option<&dyn ExternalReporters>,
    pool: Option<&rayon::ThreadPool>,
    out: &mut dyn Write,
) -> io::Result<()> {
    match format {
        OutputFormat::Human | OutputFormat::Long => {
            let violations = violation_outs(report.graph, report.violations);
            let summary = Summary::new(report.graph, report.totals);
            err::render_from_graph(
                report.root,
                report.graph,
                report.warnings,
                &violations,
                &summary,
                opts,
                *format == OutputFormat::Long,
                out,
            )
        }
        OutputFormat::Github => {
            let violations = violation_outs(report.graph, report.violations);
            github::render_violations(&violations, out)
        }
        OutputFormat::Gitlab => {
            let violations = violation_outs(report.graph, report.violations);
            gitlab::render_violations(&violations, out)
        }
        OutputFormat::Markdown => {
            let violations = violation_outs(report.graph, report.violations);
            let summary = Summary::new(report.graph, report.totals);
            markdown::render_violations(&violations, &summary, out)
        }
        OutputFormat::Sarif => {
            let violations = violation_outs(report.graph, report.violations);
            sarif::render_violations(&violations, &opts.builtin_rules, out)
        }
        OutputFormat::Text => text::render_graph(report.graph, out),
        OutputFormat::Json => {
            let own_scc;
            let scc = match report.scc_all {
                Some(s) => s,
                None => {
                    own_scc = strongly_connected_all(report.graph);
                    &own_scc
                }
            };
            json::render_graph_pretty(report, scc, pool, out)
        }
        OutputFormat::External(name) => {
            let host = external.ok_or_else(|| {
                io::Error::other(format!(
                    "reporter `{name}` is provided by a plugin, which needs the npm package (`npx oxcruise`)"
                ))
            })?;
            let own_scc;
            let scc = match report.scc_all {
                Some(s) => s,
                None => {
                    own_scc = strongly_connected_all(report.graph);
                    &own_scc
                }
            };
            let streamed = StreamedResult::new(report, scc);
            let json = serde_json::to_string(&streamed).map_err(io::Error::other)?;
            let rendered = host
                .render(name, &json, opts.color)
                .map_err(io::Error::other)?;
            out.write_all(rendered.as_bytes())
        }
    }
}
