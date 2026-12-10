mod err;
mod github;
mod text;

use std::io::{self, Write};

use oxcruise_graph::analyses::strongly_connected_all;

use crate::model::StreamedResult;
use crate::{CruiseResult, GraphReport, OutputFormat, Summary, violation_outs};

#[derive(Debug, Clone, Default)]
pub struct ReporterOptions {
    /// ANSI colors in `default` output.
    pub color: bool,
    /// Rule documentation for `long`: `(rule name, docs)`.
    pub rule_docs: Vec<(String, String)>,
}

/// Plugin-provided reporters (`-f acme/json-lines`). The `oxcruise` app implements this
/// on top of its napi callbacks; the core reporters never depend on it.
pub trait ExternalReporters: Send + Sync {
    /// Whether a loaded plugin provides the named reporter (`plugin/reporter`).
    fn reporter_exists(&self, _name: &str) -> bool {
        true
    }
    /// Render `result_json` (the native `json` format) with the named reporter.
    fn render(&self, name: &str, result_json: &str) -> Result<String, String>;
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
            serde_json::to_writer_pretty(&mut *out, result).map_err(io::Error::other)?;
            writeln!(out)
        }
        OutputFormat::Github => github::render(result, out),
        OutputFormat::Text => text::render(result, out),
        OutputFormat::External(name) => {
            let host = external.ok_or_else(|| {
                io::Error::other(format!(
                    "reporter `{name}` is provided by a plugin, which needs the npm package (`npx oxcruise`)"
                ))
            })?;
            let json = serde_json::to_string(result).map_err(io::Error::other)?;
            let rendered = host.render(name, &json).map_err(io::Error::other)?;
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
            let streamed = StreamedResult::new(report, scc);
            serde_json::to_writer_pretty(&mut *out, &streamed).map_err(io::Error::other)?;
            writeln!(out)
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
            let rendered = host.render(name, &json).map_err(io::Error::other)?;
            out.write_all(rendered.as_bytes())
        }
    }
}
