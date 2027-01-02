use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use oxcruise_config::{Category, JsConfigLoader, NodeSubprocessLoader};
use oxcruise_core::{FixKind, ModuleKind, ViolationLevel};
use oxcruise_graph::analyses::{ExportUsage, Metrics, Scc};
use oxcruise_graph::{
    CruiseReuseCache, CruiseTimings, cruise_base_in_pool, cruise_in_pool,
    cruise_in_pool_with_cache, cruise_incremental_in_pool,
};
use oxcruise_report::{
    ExternalReporters, GraphReport, OutputFormat, ReporterOptions, Totals, render_graph_in_pool,
};
use oxcruise_rules::{
    Engine, EntrySet, ExternalRules, LayersInfo, PluginRef, ReportNeeds, RunTimings, builtin_rules,
};

use crate::args::{Cli, Mode};
use crate::baseline::{self, Baseline};
use crate::result::CliRunResult;
use crate::{config_io, init, options, rules_list};

#[derive(Debug, Default, Clone, Copy)]
pub struct DiffTimings {
    pub git_diff: Duration,
    pub base_cruise: Duration,
    pub base_rules: Duration,
    pub compute_diff: Duration,
}

/// What a run found, before it is rendered.
pub struct Analysis {
    pub cwd: PathBuf,
    pub graph: oxcruise_core::Graph,
    pub workspace: Vec<oxcruise_resolve::WorkspacePackage>,
    /// Sorted, with suppressed and baselined violations removed.
    pub violations: Vec<oxcruise_core::Violation>,
    pub suppressed: usize,
    /// How many violations matched `--baseline` and were hidden.
    pub baselined: usize,
    /// Sorted `--baseline` entries that matched no violation in this run.
    pub stale_baseline: Vec<String>,
    /// Which exports are used, when symbols were extracted.
    pub usage: Option<ExportUsage>,
    /// All-edges strongly connected components, when already computed during the run.
    pub scc_all: Option<Scc>,
    /// Per-module coupling metrics, when `Analyses::METRICS` ran.
    pub metrics: Option<Vec<Metrics>>,
    /// Default entry points (only populated for `--visualize`).
    pub entries: Option<EntrySet>,
    /// Active `layers` rule summary (only populated for `--visualize`).
    pub layers: Option<LayersInfo>,
    /// Structural git diff & blast radius when `--visualize --diff` was used.
    pub diff: Option<oxcruise_visualize::VizDiffInput>,
    /// Whether `--production` was passed.
    pub production: bool,
    pub errors: usize,
    pub warnings: usize,
    /// Config and engine warnings (dead `forbid` rules, no-entry warnings, etc.).
    pub report_warnings: Vec<String>,
    pub cruise_timings: CruiseTimings,
    pub run_timings: RunTimings,
    pub diff_timings: DiffTimings,
    pub(crate) pool: rayon::ThreadPool,
}

pub struct CliRunner {
    args: Vec<String>,
    js_loader: Box<dyn JsConfigLoader>,
    external_rules: Option<Arc<dyn ExternalRules>>,
    external_reporters: Option<Arc<dyn ExternalReporters>>,
    cwd: Option<PathBuf>,
    stdout_is_tty: bool,
    fast_exit: bool,
}

impl CliRunner {
    pub fn new(args: Vec<String>) -> Self {
        Self {
            args,
            js_loader: Box::new(NodeSubprocessLoader),
            external_rules: None,
            external_reporters: None,
            cwd: None,
            stdout_is_tty: false,
            fast_exit: false,
        }
    }

    /// Replace how JS/TS configs are evaluated (the napi build calls back into the host Node).
    #[must_use]
    pub fn with_js_config_loader(mut self, loader: Box<dyn JsConfigLoader>) -> Self {
        self.js_loader = loader;
        self
    }

    /// Plug in JS plugin rules and reporters.
    #[must_use]
    pub fn with_plugins(
        mut self,
        rules: Arc<dyn ExternalRules>,
        reporters: Arc<dyn ExternalReporters>,
    ) -> Self {
        self.external_rules = Some(rules);
        self.external_reporters = Some(reporters);
        self
    }

    #[must_use]
    pub fn with_cwd(mut self, cwd: PathBuf) -> Self {
        self.cwd = Some(cwd);
        self
    }

    /// Skip dropping large pure-memory structures (graph, violations, worker pool) after
    /// flushing output. Only for the standalone CLI binary, which exits immediately after.
    #[must_use]
    pub fn with_fast_exit(mut self, enabled: bool) -> Self {
        self.fast_exit = enabled;
        self
    }

    pub fn run_stdio(mut self) -> CliRunResult {
        self.stdout_is_tty = std::io::stdout().is_terminal();
        let (stdout, stderr) = (std::io::stdout(), std::io::stderr());
        let mut out = std::io::BufWriter::with_capacity(256 * 1024, stdout.lock());
        let mut err = stderr.lock();
        let result = self.run(&mut out, &mut err);
        let _ = out.flush();
        let _ = err.flush();
        result
    }

    fn parse(&self, out: &mut dyn Write, err: &mut dyn Write) -> Result<Cli, CliRunResult> {
        let argv = std::iter::once("oxcruise".to_string()).chain(self.args.iter().cloned());
        Cli::try_parse_from(argv).map_err(|e| {
            let text = e.to_string();
            if e.use_stderr() {
                let _ = write!(err, "{text}");
                CliRunResult::InvalidOptions
            } else {
                let _ = write!(out, "{text}");
                CliRunResult::Success
            }
        })
    }

    pub fn run(self, out: &mut dyn Write, err: &mut dyn Write) -> CliRunResult {
        let cli = match self.parse(out, err) {
            Ok(c) => c,
            Err(result) => return result,
        };
        match cli.mode() {
            Mode::Init => {
                let cwd = self.resolve_cwd(cli.cwd.as_deref());
                init::run(cli.config.as_deref(), &cwd, out, err)
            }
            Mode::Rules => self.list_rules(&cli, out, err),
            Mode::PrintConfig => self.print_config(&cli, out, err),
            Mode::Visualize => self.visualize(&cli, err),
            Mode::WriteBaseline => self.write_baseline(&cli, out, err),
            Mode::PruneBaseline => self.prune_baseline(&cli, out, err),
            Mode::Check => self.check(&cli, out, err),
        }
    }

    /// Run a check and return what it found instead of rendering a report (the `cruise()` API).
    /// Messages go to `err`; `Err` carries the failure that stopped the run.
    pub fn analyze_only(self, err: &mut dyn Write) -> Result<Analysis, CliRunResult> {
        let cli = self.parse(&mut std::io::sink(), err)?;
        let not_a_cruise = match cli.mode() {
            Mode::Check => return self.analyze(&cli, true, true, true, err),
            Mode::Init => "--init",
            Mode::Rules => "--rules",
            Mode::PrintConfig => "--print-config",
            Mode::Visualize => "--visualize",
            Mode::WriteBaseline => "--write-baseline",
            Mode::PruneBaseline => "--prune-baseline",
        };
        Err(fail(err, format!("`{not_a_cruise}` is not a cruise")))
    }

    fn resolve_cwd(&self, flag: Option<&Path>) -> PathBuf {
        let base = self
            .cwd
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        match flag {
            Some(p) if p.is_absolute() => p.to_path_buf(),
            Some(p) => base.join(p),
            None => base,
        }
    }

    /// On for a terminal unless `NO_COLOR` is set; a non-empty `FORCE_COLOR` (not `0`) forces it on.
    fn color(&self) -> bool {
        let forced = std::env::var_os("FORCE_COLOR").is_some_and(|v| !v.is_empty() && v != "0");
        forced || (self.stdout_is_tty && std::env::var_os("NO_COLOR").is_none())
    }

    fn list_rules(&self, args: &Cli, out: &mut dyn Write, err: &mut dyn Write) -> CliRunResult {
        let config = if args.config.is_some() || args.cwd.is_some() {
            let cwd = match self.canonical_cwd(args) {
                Ok(c) => c,
                Err(e) => return fail(err, e),
            };
            match config_io::load(
                &cwd,
                args.config.as_deref(),
                args.disable_nested_config,
                self.js_loader.as_ref(),
            ) {
                Ok(l) => {
                    if !l.config.js_plugins.is_empty()
                        && let Some(ext) = self.external_rules.as_deref()
                    {
                        let refs: Vec<PluginRef> = l
                            .config
                            .js_plugins
                            .iter()
                            .map(|p| PluginRef {
                                specifier: p.specifier().to_string(),
                                alias: p.alias().map(str::to_string),
                            })
                            .collect();
                        if let Err(e) = ext.load_plugins(&refs, &cwd) {
                            return fail(err, e);
                        }
                    }
                    Some(l.config)
                }
                Err(e) => return fail(err, e),
            }
        } else {
            None
        };
        match args.format.as_str() {
            "json" => {
                rules_list::json(out, config.as_ref(), self.external_rules.as_deref());
                CliRunResult::Success
            }
            "default" => {
                rules_list::table(out, config.as_ref(), self.external_rules.as_deref());
                CliRunResult::Success
            }
            other => fail(
                err,
                format!("`--rules` supports `-f json`, not `-f {other}`"),
            ),
        }
    }

    fn print_config(&self, args: &Cli, out: &mut dyn Write, err: &mut dyn Write) -> CliRunResult {
        let cwd = match self.canonical_cwd(args) {
            Ok(c) => c,
            Err(e) => return fail(err, e),
        };
        let loaded = match config_io::load(
            &cwd,
            args.config.as_deref(),
            args.disable_nested_config,
            self.js_loader.as_ref(),
        ) {
            Ok(l) => l,
            Err(e) => return fail(err, e),
        };
        if !args.quiet {
            for w in &loaded.warnings {
                let _ = writeln!(err, "warning: {w}");
            }
        }
        let mut config = loaded.config;
        for c in Category::ALL {
            config
                .categories
                .entry(c)
                .or_insert_with(|| c.default_level());
        }
        let json = serde_json::to_string_pretty(&config).expect("config serialises");
        let _ = writeln!(out, "{json}");
        CliRunResult::Success
    }

    fn canonical_cwd(&self, args: &Cli) -> Result<PathBuf, String> {
        match self.resolve_cwd(args.cwd.as_deref()).canonicalize() {
            Ok(c) => Ok(oxcruise_resolve::simplify_path(&c)),
            Err(e) => Err(format!("cannot use working directory: {e}")),
        }
    }

    fn check(&self, args: &Cli, out: &mut dyn Write, err: &mut dyn Write) -> CliRunResult {
        let format: OutputFormat = match args.format.parse() {
            Ok(f) => f,
            Err(e) => return fail(err, e),
        };
        let started = Instant::now();
        let is_structured = matches!(format, OutputFormat::Json | OutputFormat::External(_));
        let analysis = match self.analyze_for_check(
            args,
            is_structured,
            is_structured,
            args.fix_enabled(),
            err,
        ) {
            Ok(a) => a,
            Err(result) => return result,
        };
        let Analysis {
            cwd,
            graph,
            workspace,
            violations,
            suppressed,
            baselined,
            stale_baseline,
            usage,
            scc_all,
            metrics,
            errors,
            warnings,
            report_warnings,
            cruise_timings,
            run_timings,
            diff_timings,
            pool,
            ..
        } = analysis;
        let (violations, displayed_warnings) = if args.quiet {
            (
                violations
                    .into_iter()
                    .filter(|v| v.level == ViolationLevel::Error)
                    .collect(),
                0,
            )
        } else {
            (violations, warnings)
        };
        let used = usage
            .as_ref()
            .map(|u| move |m, idx: usize| u.is_export_used(m, idx));
        // Human/Long already printed config/engine warnings to stderr; pass them into structured formats.
        let structured_warnings: &[String] =
            if !args.quiet && matches!(format, OutputFormat::Json | OutputFormat::External(_)) {
                &report_warnings
            } else {
                &[]
            };
        let report = GraphReport {
            graph: &graph,
            workspace: &workspace,
            root: &cwd,
            violations: &violations,
            totals: Totals {
                error: errors,
                warn: displayed_warnings,
                suppressed,
                baselined,
            },
            warnings: structured_warnings,
            stale_baseline: &stale_baseline,
            scc_all: scc_all.as_ref(),
            metrics: metrics.as_deref(),
            symbols: used.as_ref().map(|f| f as &oxcruise_report::ExportUsed<'_>),
        };

        let reporter_opts = ReporterOptions {
            color: self.color(),
            rule_docs: if format == OutputFormat::Long {
                builtin_rules()
                    .into_iter()
                    .map(|r| (r.name.to_string(), r.docs.to_string()))
                    .collect()
            } else {
                vec![]
            },
            builtin_rules: if format == OutputFormat::Sarif {
                builtin_rules()
                    .into_iter()
                    .map(|r| r.name.to_string())
                    .collect()
            } else {
                vec![]
            },
        };
        let t_report = Instant::now();
        let mut broken_pipe = false;
        if let Err(e) = render_graph_in_pool(
            &pool,
            &format,
            &report,
            &reporter_opts,
            self.external_reporters.as_deref(),
            out,
        ) {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                broken_pipe = true;
            } else {
                return fail(err, e);
            }
        }
        let report_elapsed = t_report.elapsed();
        if !broken_pipe
            && std::env::var_os("OXCRUISE_TIMINGS").is_some_and(|v| !v.is_empty() && v != "0")
        {
            if args.diff.is_some() {
                let _ = writeln!(
                    err,
                    "timings: walk={:.1}ms extract+resolve={:.1}ms freeze={:.1}ms analyses={:.1}ms rules={:.1}ms plugins={:.1}ms git_diff={:.1}ms base_cruise={:.1}ms base_rules={:.1}ms diff={:.1}ms report={:.1}ms total={:.1}ms",
                    cruise_timings.walk.as_secs_f64() * 1000.0,
                    cruise_timings.discover.as_secs_f64() * 1000.0,
                    cruise_timings.freeze.as_secs_f64() * 1000.0,
                    run_timings.analyses.as_secs_f64() * 1000.0,
                    run_timings.rules.as_secs_f64() * 1000.0,
                    run_timings.plugins.as_secs_f64() * 1000.0,
                    diff_timings.git_diff.as_secs_f64() * 1000.0,
                    diff_timings.base_cruise.as_secs_f64() * 1000.0,
                    diff_timings.base_rules.as_secs_f64() * 1000.0,
                    diff_timings.compute_diff.as_secs_f64() * 1000.0,
                    report_elapsed.as_secs_f64() * 1000.0,
                    started.elapsed().as_secs_f64() * 1000.0,
                );
            } else {
                let _ = writeln!(
                    err,
                    "timings: walk={:.1}ms extract+resolve={:.1}ms freeze={:.1}ms analyses={:.1}ms rules={:.1}ms plugins={:.1}ms report={:.1}ms total={:.1}ms",
                    cruise_timings.walk.as_secs_f64() * 1000.0,
                    cruise_timings.discover.as_secs_f64() * 1000.0,
                    cruise_timings.freeze.as_secs_f64() * 1000.0,
                    run_timings.analyses.as_secs_f64() * 1000.0,
                    run_timings.rules.as_secs_f64() * 1000.0,
                    run_timings.plugins.as_secs_f64() * 1000.0,
                    report_elapsed.as_secs_f64() * 1000.0,
                    started.elapsed().as_secs_f64() * 1000.0,
                );
            }
        }
        if !broken_pipe && (format == OutputFormat::Human || format == OutputFormat::Long) {
            if !stale_baseline.is_empty() && !args.fail_on_stale_baseline {
                let plural = if stale_baseline.len() == 1 {
                    "entry"
                } else {
                    "entries"
                };
                let _ = writeln!(
                    err,
                    "{} stale baseline {plural}; run `--write-baseline {}` to update",
                    stale_baseline.len(),
                    args.baseline
                        .as_deref()
                        .expect("stale requires baseline")
                        .display(),
                );
            }
            let _ = writeln!(
                err,
                "finished in {:.0?} on {} thread(s)",
                started.elapsed(),
                threads(args.threads)
            );
        }

        if !broken_pipe && args.fail_on_stale_baseline && !stale_baseline.is_empty() {
            let plural = if stale_baseline.len() == 1 {
                "entry"
            } else {
                "entries"
            };
            let _ = writeln!(
                err,
                "error: {} stale baseline {plural} (run `--write-baseline {}` to update):",
                stale_baseline.len(),
                args.baseline
                    .as_deref()
                    .expect("stale requires baseline")
                    .display(),
            );
            for key in &stale_baseline {
                let _ = writeln!(err, "  {key}");
            }
        }

        let result = if errors > 0 {
            CliRunResult::FoundErrors { errors }
        } else if let Some(max) = args.max_warnings
            && warnings > max as usize
        {
            if !broken_pipe {
                let _ = writeln!(
                    err,
                    "error: found {warnings} warning(s), which exceeds the maximum of {max}"
                );
            }
            CliRunResult::MaxWarningsExceeded { warnings, max }
        } else if args.fail_on_stale_baseline && !stale_baseline.is_empty() {
            CliRunResult::StaleBaseline {
                stale: stale_baseline.len(),
            }
        } else {
            CliRunResult::Success
        };

        if !broken_pipe {
            let _ = out.flush();
        }
        let _ = err.flush();
        if self.fast_exit {
            std::mem::forget((
                graph,
                workspace,
                violations,
                stale_baseline,
                usage,
                scc_all,
                metrics,
                report_warnings,
                pool,
            ));
        }
        result
    }

    /// Run analysis and (when requested) apply `--fix`, `--fix-dry-run`, or `--fix-dangerously`.
    /// Config, plugins, compiled rules, and the worker pool are initialized once and reused across
    /// convergence passes so multi-pass fixes avoid repeated setup and duplicate warnings.
    fn analyze_for_check(
        &self,
        args: &Cli,
        need_report_usage: bool,
        need_report_scc: bool,
        collect_fixes: bool,
        err: &mut dyn Write,
    ) -> Result<Analysis, CliRunResult> {
        let mut prep =
            self.prepare_run(args, need_report_usage, need_report_scc, collect_fixes, err)?;
        if !args.fix_enabled() {
            let pass = self.run_prepared(&mut prep, args, true, false, false, None, err)?;
            return Ok(prep.into_analysis(pass));
        }

        let fix_opts = crate::fix::FixOptions {
            dry_run: args.fix_dry_run,
            dangerous: args.fix_dangerously,
        };
        if fix_opts.dry_run {
            let mut pass = self.run_prepared(&mut prep, args, true, false, false, None, err)?;
            if let Some((count, first)) = first_parse_error(&pass.graph) {
                let _ = writeln!(
                    err,
                    "oxcruise: skipping --fix-dry-run because {count} file(s) failed to parse (first: {first})"
                );
                return Ok(prep.into_analysis(pass));
            }
            let ws_scope = prep
                .workspace_matcher
                .as_ref()
                .map(|m| WorkspaceScope::new(&pass.workspace, m));
            let applied = apply_fixes_for_pass(&prep, ws_scope.as_ref(), pass.violations, fix_opts)
                .map_err(|e| fail(err, e))?;
            if !applied.fixed.is_empty() {
                let _ = writeln!(
                    err,
                    "would fix {} violation(s) (dry run):",
                    applied.fixed.len()
                );
                for v in &applied.fixed {
                    if let Some(fix) = &v.fix {
                        if fix.delete_file {
                            let _ = writeln!(err, "  delete {} ({})", fix.file, v.rule);
                        } else {
                            let _ =
                                writeln!(err, "  edit {} ({}: {})", fix.file, v.rule, v.message);
                        }
                    }
                }
            }
            let deleted_files = applied.deleted_files;
            pass.violations = if deleted_files.is_empty() {
                applied.remaining
            } else {
                applied
                    .remaining
                    .into_iter()
                    .filter(|v| {
                        let raw = match &v.subject {
                            oxcruise_core::Subject::File(f) | oxcruise_core::Subject::Path(f) => {
                                f.as_str()
                            }
                            _ => pass.graph.module(v.from).path.as_str(),
                        };
                        crate::fix::normalize_rel_target(raw)
                            .is_none_or(|norm| !deleted_files.contains(&norm))
                    })
                    .collect()
            };
            pass.errors = pass
                .violations
                .iter()
                .filter(|v| v.level == ViolationLevel::Error)
                .count();
            pass.warnings = pass
                .violations
                .iter()
                .filter(|v| v.level == ViolationLevel::Warn)
                .count();
            return Ok(prep.into_analysis(pass));
        }

        let mut pass = self.run_prepared(&mut prep, args, false, true, true, None, err)?;
        let mut total_cruise = pass.cruise_timings;
        let mut total_run = pass.run_timings;
        let mut total_diff = pass.diff_timings;
        let mut total_fixed = 0usize;
        let mut converged = false;
        let mut aborted_on_parse_error = false;
        for _ in 0..crate::fix::MAX_FIX_PASSES {
            if let Some((count, first)) = first_parse_error(&pass.graph) {
                let action = if total_fixed == 0 {
                    "skipping"
                } else {
                    "stopping"
                };
                let _ = writeln!(
                    err,
                    "oxcruise: {action} --fix because {count} file(s) failed to parse (first: {first})"
                );
                aborted_on_parse_error = true;
                break;
            }
            let ws_scope = prep
                .workspace_matcher
                .as_ref()
                .map(|m| WorkspaceScope::new(&pass.workspace, m));
            let applied = apply_fixes_for_pass(&prep, ws_scope.as_ref(), pass.violations, fix_opts)
                .map_err(|e| fail(err, e))?;
            if applied.fixed.is_empty() {
                pass.violations = applied.remaining;
                converged = true;
                break;
            }
            total_fixed += applied.fixed.len();
            if !applied.deleted_files.is_empty() {
                prune_deleted_entries(&prep.cwd, &mut prep.opts.entries, &applied.deleted_files);
            }
            let explicit_tsconfig = match &prep.opts.resolve.tsconfig {
                oxcruise_resolve::TsconfigMode::File(p) => Some(p.as_path()),
                _ => None,
            };
            let delta = FixDelta::from_applied(&prep.cwd, &applied, explicit_tsconfig);
            pass = self.run_prepared(&mut prep, args, false, true, true, Some(&delta), err)?;
            total_cruise.walk += pass.cruise_timings.walk;
            total_cruise.discover += pass.cruise_timings.discover;
            total_cruise.freeze += pass.cruise_timings.freeze;
            total_run.analyses += pass.run_timings.analyses;
            total_run.rules += pass.run_timings.rules;
            total_run.plugins += pass.run_timings.plugins;
            total_diff.git_diff += pass.diff_timings.git_diff;
            total_diff.base_cruise += pass.diff_timings.base_cruise;
            total_diff.base_rules += pass.diff_timings.base_rules;
            total_diff.compute_diff += pass.diff_timings.compute_diff;
        }
        pass.cruise_timings = total_cruise;
        pass.run_timings = total_run;
        pass.diff_timings = total_diff;
        if !converged && !aborted_on_parse_error {
            if let Some((count, first)) = first_parse_error(&pass.graph) {
                let _ = writeln!(
                    err,
                    "oxcruise: stopping --fix because {count} file(s) failed to parse (first: {first})"
                );
            } else {
                let ws_scope = prep
                    .workspace_matcher
                    .as_ref()
                    .map(|m| WorkspaceScope::new(&pass.workspace, m));
                converged = !has_eligible_fix(ws_scope.as_ref(), &pass.violations, fix_opts);
            }
        }
        if !args.quiet {
            for w in &pass.pass_warnings {
                let _ = writeln!(err, "warning: {w}");
            }
        }
        if total_fixed > 0 {
            if converged {
                let _ = writeln!(err, "fixed {total_fixed} violation(s)");
            } else {
                let _ = writeln!(
                    err,
                    "fixed {total_fixed} violation(s); run again to see what that unlocked"
                );
            }
        }
        Ok(prep.into_analysis(pass))
    }

    /// Write all current violations to a baseline file.
    fn write_baseline(&self, args: &Cli, out: &mut dyn Write, err: &mut dyn Write) -> CliRunResult {
        let analysis = match self.analyze_for_check(args, false, false, args.fix_enabled(), err) {
            Ok(a) => a,
            Err(result) => return result,
        };
        let target_arg = args
            .write_baseline
            .as_deref()
            .expect("WriteBaseline requires --write-baseline");
        let target = baseline::resolve_path(&analysis.cwd, target_arg);
        let count = match Baseline::write(&target, &analysis.graph, &analysis.violations) {
            Ok(n) => n,
            Err(e) => return fail(err, e),
        };
        let plural = if count == 1 { "entry" } else { "entries" };
        let _ = writeln!(out, "wrote {} ({count} {plural})", target.display());
        let _ = out.flush();
        let _ = err.flush();
        if self.fast_exit {
            std::mem::forget(analysis);
        }
        CliRunResult::Success
    }

    /// Remove stale entries from an existing baseline file without adding new violations.
    fn prune_baseline(&self, args: &Cli, out: &mut dyn Write, err: &mut dyn Write) -> CliRunResult {
        let analysis = match self.analyze(args, false, false, false, err) {
            Ok(a) => a,
            Err(result) => return result,
        };
        let target_arg = args
            .prune_baseline
            .as_deref()
            .expect("PruneBaseline requires --prune-baseline");
        let target = baseline::resolve_path(&analysis.cwd, target_arg);
        let (kept, removed) = match Baseline::prune(&target, &analysis.graph, &analysis.violations)
        {
            Ok(counts) => counts,
            Err(e) => return fail(err, e),
        };
        let plural = if removed == 1 { "entry" } else { "entries" };
        let _ = writeln!(
            out,
            "pruned {removed} stale baseline {plural} from {} ({kept} remaining)",
            target.display()
        );
        let _ = out.flush();
        let _ = err.flush();
        if self.fast_exit {
            std::mem::forget(analysis);
        }
        CliRunResult::Success
    }

    /// Write the self-contained HTML architecture report. It shows the graph, so it does not gate: violations do not fail it.
    fn visualize(&self, args: &Cli, err: &mut dyn Write) -> CliRunResult {
        let t_total = Instant::now();
        let mut analysis = match self.analyze(args, true, true, true, err) {
            Ok(a) => a,
            Err(result) => return result,
        };
        let raw_target = match args.visualize.as_ref().and_then(|p| p.as_deref()) {
            Some(p) if p.is_absolute() => p.to_path_buf(),
            Some(p) => analysis.cwd.join(p),
            None => analysis.cwd.join("oxcruise-report.html"),
        };
        let out_file = if raw_target.is_dir() {
            raw_target.join("index.html")
        } else {
            raw_target
        };

        let layers = analysis
            .layers
            .take()
            .map(|l| oxcruise_visualize::VizLayersInput {
                names: l.names,
                allow: l.allow,
                default_allow: l.default_allow,
                module_layer: l.module_layer,
            });
        let html_elapsed = {
            let totals = Totals {
                error: analysis.errors,
                warn: analysis.warnings,
                suppressed: analysis.suppressed,
                baselined: analysis.baselined,
            };
            let used = analysis
                .usage
                .as_ref()
                .map(|u| move |m, idx: usize| u.is_export_used(m, idx));
            let report = GraphReport {
                graph: &analysis.graph,
                workspace: &analysis.workspace,
                root: &analysis.cwd,
                violations: &analysis.violations,
                totals,
                warnings: &analysis.report_warnings,
                stale_baseline: &analysis.stale_baseline,
                scc_all: analysis.scc_all.as_ref(),
                metrics: analysis.metrics.as_deref(),
                symbols: used.as_ref().map(|f| f as &oxcruise_report::ExportUsed<'_>),
            };

            let workspace: Vec<(String, String)> = analysis
                .workspace
                .iter()
                .map(|p| {
                    let dir = p
                        .dir
                        .strip_prefix(&analysis.cwd)
                        .ok()
                        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                        .unwrap_or_else(|| p.rel_dir.clone());
                    (p.name.clone(), dir)
                })
                .collect();
            let ctx = oxcruise_visualize::VizContext {
                graph: Some(&analysis.graph),
                workspace,
                raw_violations: &analysis.violations,
                is_entry: analysis.entries.as_ref().map(|e| &e.declared),
                is_dev_entry: analysis.entries.as_ref().map(|e| &e.dev_declared),
                layers,
                diff: analysis.diff.as_ref(),
                production: analysis.production,
            };

            let t_html = Instant::now();
            if let Err(e) = oxcruise_visualize::write_html_from_graph(&out_file, &report, &ctx) {
                return fail(err, format!("cannot write {}: {e}", out_file.display()));
            }
            t_html.elapsed()
        };

        let total_modules = analysis
            .graph
            .module_ids()
            .filter(|&m| analysis.graph.module(m).kind != ModuleKind::Unresolved)
            .count();
        let _ = writeln!(
            err,
            "wrote {} ({total_modules} modules, {} violations)",
            out_file.display(),
            analysis.violations.len()
        );
        if std::env::var_os("OXCRUISE_TIMINGS").is_some() {
            let ct = analysis.cruise_timings;
            let rt = analysis.run_timings;
            let dt = analysis.diff_timings;
            let _ = writeln!(
                err,
                "timings: walk={:.1}ms discover={:.1}ms freeze={:.1}ms rules={:.1}ms git_diff={:.1}ms base_cruise={:.1}ms base_rules={:.1}ms diff={:.1}ms html={:.1}ms total={:.1}ms",
                ct.walk.as_secs_f64() * 1e3,
                ct.discover.as_secs_f64() * 1e3,
                ct.freeze.as_secs_f64() * 1e3,
                (rt.analyses + rt.rules + rt.plugins).as_secs_f64() * 1e3,
                dt.git_diff.as_secs_f64() * 1e3,
                dt.base_cruise.as_secs_f64() * 1e3,
                dt.base_rules.as_secs_f64() * 1e3,
                dt.compute_diff.as_secs_f64() * 1e3,
                html_elapsed.as_secs_f64() * 1e3,
                t_total.elapsed().as_secs_f64() * 1e3,
            );
        }
        if args.open
            && let Err(e) = open_in_browser(&out_file)
        {
            let _ = writeln!(
                err,
                "warning: could not open {} in browser: {e}",
                out_file.display()
            );
        }
        let _ = err.flush();
        if self.fast_exit {
            std::mem::forget(analysis);
        }
        CliRunResult::Success
    }

    /// Everything up to the report: config, graph, rules.
    fn analyze(
        &self,
        args: &Cli,
        need_report_usage: bool,
        need_report_scc: bool,
        collect_fixes: bool,
        err: &mut dyn Write,
    ) -> Result<Analysis, CliRunResult> {
        let mut prep =
            self.prepare_run(args, need_report_usage, need_report_scc, collect_fixes, err)?;
        let pass = self.run_prepared(&mut prep, args, true, false, false, None, err)?;
        Ok(prep.into_analysis(pass))
    }

    /// Load config, compile rules, validate flags, and create the worker pool once per CLI invocation.
    fn prepare_run(
        &self,
        args: &Cli,
        need_report_usage: bool,
        need_report_scc: bool,
        collect_fixes: bool,
        err: &mut dyn Write,
    ) -> Result<PreparedRun, CliRunResult> {
        let cwd = match self.canonical_cwd(args) {
            Ok(c) => c,
            Err(e) => return Err(fail(err, e)),
        };

        let mut pre_errors: Vec<String> = vec![];

        // Load `--baseline` up front, collecting any error alongside config/rule errors.
        let loaded_baseline = match args.baseline.as_deref() {
            Some(path) => {
                let resolved = baseline::resolve_path(&cwd, path);
                match Baseline::load(&resolved) {
                    Ok(b) => Some(b),
                    Err(e) => {
                        pre_errors.push(e);
                        None
                    }
                }
            }
            None => None,
        };

        let mut loaded = match config_io::load(
            &cwd,
            args.config.as_deref(),
            args.disable_nested_config,
            self.js_loader.as_ref(),
        ) {
            Ok(l) => l,
            Err(e) => {
                pre_errors.push(e.to_string());
                for msg in pre_errors {
                    let _ = writeln!(err, "error: {msg}");
                }
                return Err(CliRunResult::InvalidOptions);
            }
        };
        if !args.quiet {
            for w in &loaded.warnings {
                let _ = writeln!(err, "warning: {w}");
            }
        }
        let config = loaded.config;

        if !config.js_plugins.is_empty() && self.external_rules.is_none() {
            pre_errors.push(
                "`jsPlugins` need the npm package: run oxcruise through `npx oxcruise` (the standalone binary has no JS runtime)".into(),
            );
            for msg in pre_errors {
                let _ = writeln!(err, "error: {msg}");
            }
            return Err(CliRunResult::InvalidOptions);
        }

        let plugins: Vec<PluginRef> = config
            .js_plugins
            .iter()
            .map(|p| PluginRef {
                specifier: p.specifier().to_string(),
                alias: p.alias().map(str::to_string),
            })
            .collect();
        if let Some(rules) = &self.external_rules
            && let Err(e) = rules.load_plugins(&plugins, &cwd)
        {
            pre_errors.push(e);
            for msg in pre_errors {
                let _ = writeln!(err, "error: {msg}");
            }
            return Err(CliRunResult::InvalidOptions);
        }
        // Validate external reporter up front before walking the graph.
        if let Ok(OutputFormat::External(ref name)) = args.format.parse::<OutputFormat>() {
            match &self.external_reporters {
                None => pre_errors.push(format!(
                    "reporter `{name}` needs the npm package: run oxcruise through `npx oxcruise` (the standalone binary has no JS runtime)"
                )),
                Some(host) if !host.reporter_exists(name) => pre_errors.push(format!(
                    "no loaded plugin provides the reporter `{name}`; is its plugin listed in `jsPlugins`?"
                )),
                Some(_) => {}
            }
        }
        let parsed_overrides = crate::args::parse_rule_overrides(&args.rule);
        let built_engine = Engine::new(&config, self.external_rules.clone());
        let built_opts = options::build(&cwd, &config, args);

        let engine = match (built_engine, parsed_overrides) {
            (Ok(mut e), Ok(overrides)) => {
                if let Some(level) = args.report_unused_disable_directives {
                    e.set_report_unused_disable_directives(level);
                }
                if let Err(errors) = e.apply_cli_overrides(args.production, &overrides) {
                    pre_errors.extend(errors);
                }
                Some(e)
            }
            (engine_res, overrides_res) => {
                if let Err(errors) = engine_res {
                    pre_errors.extend(errors);
                }
                if let Err(errors) = overrides_res {
                    pre_errors.extend(errors);
                }
                None
            }
        };
        let opts = match built_opts {
            Ok(o) => Some(o),
            Err(errors) => {
                pre_errors.extend(errors);
                None
            }
        };
        // Compute `--affected` / `--affected-files` changed list up front so git errors fail fast.
        let affected_changed: Option<Vec<String>> =
            if args.affected.is_some() || !args.affected_files.is_empty() {
                let mut files = args.affected_files.clone();
                if let Some(git_ref) = args.affected.as_deref() {
                    match crate::affected::changed_files_from_git(&cwd, git_ref) {
                        Ok(git_files) => files.extend(git_files),
                        Err(e) => pre_errors.push(e),
                    }
                }
                Some(files)
            } else {
                None
            };
        // Compile `--workspace` globs up front so invalid patterns fail fast with exit 2.
        let workspace_matcher = if args.workspace.is_empty() {
            None
        } else {
            match oxcruise_graph::PathMatcher::new(&args.workspace) {
                Ok(m) => Some(m),
                Err(e) => {
                    pre_errors.push(format!("invalid `--workspace` glob: {e}"));
                    None
                }
            }
        };
        // Validate `--diff` up front so invalid git refs or non-git directories fail fast with exit 2.
        let is_visualize = args.mode() == Mode::Visualize;
        let plugins_need_symbols = self
            .external_rules
            .as_ref()
            .is_some_and(|x| x.needs_symbols());
        let need_report_usage = need_report_usage || plugins_need_symbols;
        let diff_wants_file_tree = engine.as_ref().is_some_and(Engine::wants_file_tree);
        let diff_wants_tool_config_entries = is_visualize
            || engine.as_ref().is_some_and(|e| {
                e.wants_tool_config_entries()
                    || ((e.wants_symbols()
                        || config.symbols()
                        || args.symbols
                        || plugins_need_symbols)
                        && need_report_usage)
            });
        let mut initial_git_diff = None;
        let mut initial_git_diff_elapsed = Duration::ZERO;
        let mut diff_warnings = Vec::new();
        if let (Some(git_ref), Some(o)) = (args.diff.as_deref(), opts.as_ref()) {
            let t = Instant::now();
            match crate::git_diff::resolve_git_diff(
                &cwd,
                git_ref,
                &o.ignore,
                diff_wants_file_tree,
                diff_wants_tool_config_entries,
            ) {
                Ok(mut g) => {
                    initial_git_diff_elapsed = t.elapsed();
                    diff_warnings.append(&mut g.warnings);
                    initial_git_diff = Some(g);
                }
                Err(e) => {
                    pre_errors.push(e);
                }
            }
        }
        if !pre_errors.is_empty() {
            for msg in pre_errors {
                let _ = writeln!(err, "error: {msg}");
            }
            return Err(CliRunResult::InvalidOptions);
        }
        if !diff_warnings.is_empty() {
            if !args.quiet {
                for w in &diff_warnings {
                    let _ = writeln!(err, "warning: {w}");
                }
            }
            loaded.warnings.append(&mut diff_warnings);
        }
        let engine = engine.expect("no errors implies engine");
        let mut opts = opts.expect("no errors implies opts");
        // symbols cost a second walk over every file, so they are extracted only when asked for
        // (`symbols`, `--symbols`), or when a rule or a plugin reads them
        opts.extract.symbols =
            engine.wants_symbols() || config.symbols() || args.symbols || plugins_need_symbols;
        let mut custom_tags = engine.custom_jsdoc_tags();
        if let Some(ext) = self.external_rules.as_deref() {
            for tag in ext.custom_jsdoc_tags() {
                if !custom_tags.contains(&tag) {
                    custom_tags.push(tag);
                }
            }
            custom_tags.sort();
        }
        opts.extract.custom_jsdoc_tags = custom_tags;
        // Only force manifests/tool-configs for symbols when the report/plugins actually compute
        // `ExportUsage` (e.g. `barrel-files` alone only needs `package.json` manifests, not tool configs).
        let usage_needs_entries = opts.extract.symbols && need_report_usage;
        opts.manifests = engine.wants_manifests() || usage_needs_entries || is_visualize;
        opts.manifest_peers = engine.wants_peers();
        opts.manifest_tool_configs =
            engine.wants_tool_configs() || usage_needs_entries || is_visualize;
        opts.manifest_tool_config_entries =
            engine.wants_tool_config_entries() || usage_needs_entries || is_visualize;
        opts.file_tree = engine.wants_file_tree();
        let symbols = opts.extract.symbols;
        let pool = match rayon::ThreadPoolBuilder::new()
            .num_threads(opts.threads.unwrap_or(0))
            .build()
        {
            Ok(p) => p,
            Err(e) => return Err(fail(err, e)),
        };
        let base_needs_symbols = engine.wants_symbols() || plugins_need_symbols;

        Ok(PreparedRun {
            cwd,
            loaded_baseline,
            loaded_warnings: loaded.warnings,
            engine,
            opts,
            affected_changed,
            workspace_matcher,
            initial_git_diff,
            initial_git_diff_elapsed,
            cached_diff_base: None,
            fix_reuse_cache: None,
            is_visualize,
            plugins_need_symbols,
            need_report_usage,
            need_report_scc,
            collect_fixes,
            symbols,
            base_needs_symbols,
            production: args.production,
            pool,
        })
    }

    /// Execute one graph cruise + rule evaluation pass using a [`PreparedRun`].
    #[expect(clippy::too_many_arguments)]
    fn run_prepared(
        &self,
        prep: &mut PreparedRun,
        args: &Cli,
        emit_warnings: bool,
        cache_diff_base: bool,
        retain_fix_cache: bool,
        fix_delta: Option<&FixDelta>,
        err: &mut dyn Write,
    ) -> Result<PassResult, CliRunResult> {
        let mut diff_timings = DiffTimings::default();
        let git_diff_input = if prep.cached_diff_base.is_some() {
            None
        } else if let Some(initial) = prep.initial_git_diff.take() {
            diff_timings.git_diff = prep.initial_git_diff_elapsed;
            Some(initial)
        } else if let Some(git_ref) = args.diff.as_deref() {
            let t = Instant::now();
            match crate::git_diff::resolve_git_diff(
                &prep.cwd,
                git_ref,
                &prep.opts.ignore,
                prep.opts.file_tree,
                prep.opts.manifest_tool_config_entries,
            ) {
                Ok(g) => {
                    diff_timings.git_diff = t.elapsed();
                    if emit_warnings && !args.quiet {
                        for w in &g.warnings {
                            let _ = writeln!(err, "warning: {w}");
                        }
                    }
                    Some(g)
                }
                Err(e) => return Err(fail(err, e)),
            }
        } else {
            None
        };

        let need_base_cruise = git_diff_input.as_ref().is_some_and(|g| !g.is_empty());
        let cache_symbols = prep.base_needs_symbols || (retain_fix_cache && prep.symbols);
        let (output, reuse_cache) =
            if let (Some(prev_cache), Some(delta)) = (prep.fix_reuse_cache.take(), fix_delta) {
                match cruise_incremental_in_pool(
                    &prep.opts,
                    &prep.pool,
                    prev_cache,
                    &delta.modified,
                    &delta.deleted,
                    delta.resolve_config_changed,
                    delta.tool_config_changed,
                    cache_symbols,
                ) {
                    Ok((o, c)) => (o, Some(c)),
                    Err(e) => return Err(fail(err, e)),
                }
            } else if need_base_cruise || retain_fix_cache {
                match cruise_in_pool_with_cache(&prep.opts, &prep.pool, cache_symbols) {
                    Ok((o, c)) => (o, Some(c)),
                    Err(e) => return Err(fail(err, e)),
                }
            } else {
                match cruise_in_pool(&prep.opts, &prep.pool) {
                    Ok(o) => (o, None),
                    Err(e) => return Err(fail(err, e)),
                }
            };
        let engine = &prep.engine;
        let cwd = &prep.cwd;
        let is_visualize = prep.is_visualize;
        let symbols = prep.symbols;
        let need_report_usage = prep.need_report_usage;
        let need_report_scc = prep.need_report_scc;
        let collect_fixes = prep.collect_fixes;
        let run = prep.pool.install(|| {
            if is_visualize {
                engine.run_for_visualize(
                    &output.graph,
                    cwd,
                    &output.workspace,
                    &output.manifests,
                    output.file_tree.as_ref(),
                    symbols,
                )
            } else {
                engine.run_with_needs(
                    &output.graph,
                    cwd,
                    &output.workspace,
                    &output.manifests,
                    output.file_tree.as_ref(),
                    symbols,
                    ReportNeeds {
                        usage: need_report_usage,
                        entries: false,
                        layers: false,
                        scc_all: need_report_scc,
                        collect_fixes,
                    },
                )
            }
        });
        if !run.fatal.is_empty() {
            for f in &run.fatal {
                let _ = writeln!(err, "error: {f}");
            }
            return Err(CliRunResult::InvalidOptions);
        }
        let raw_violations = match prep.affected_changed.as_deref() {
            Some(changed) => {
                let (_changed_set, affected_set) =
                    crate::affected::changed_and_affected_modules(&output.graph, changed);
                crate::affected::filter_violations(&output.graph, &affected_set, run.violations)
            }
            None => run.violations,
        };
        // Apply `--baseline` before `--workspace` so entries belonging to other workspaces are
        // not falsely reported as stale when scoping a check to one workspace.
        let (baselined_remaining, baselined, stale_baseline) = match prep.loaded_baseline.as_ref() {
            Some(b) => {
                let applied = b.apply(&output.graph, raw_violations);
                (applied.remaining, applied.baselined, applied.stale)
            }
            None => (raw_violations, 0, vec![]),
        };
        let mut extra_warnings: Vec<String> = vec![];
        let mut violations = match prep.workspace_matcher.as_ref() {
            Some(matcher) => {
                let scope = WorkspaceScope::new(&output.workspace, matcher);
                if !scope.matched_any {
                    if output.workspace.is_empty() {
                        extra_warnings.push(
                            "`--workspace` matched no workspace packages (no workspaces found)"
                                .to_string(),
                        );
                    } else {
                        extra_warnings
                            .push("`--workspace` matched no workspace packages".to_string());
                    }
                }
                scope.filter_violations(&output.graph, baselined_remaining)
            }
            None => baselined_remaining,
        };

        // Run incremental Base cruise when `--diff` is active (either for `--visualize --diff`
        // structural blast radius, or check-mode PR gating on newly introduced violations).
        let diff = if let Some(cached) = &prep.cached_diff_base {
            if !violations.is_empty() {
                let t_diff = Instant::now();
                violations = crate::git_diff::filter_added_violations(
                    &cached.graph,
                    &output.graph,
                    &cached.violations,
                    violations,
                );
                diff_timings.compute_diff = t_diff.elapsed();
            }
            None
        } else {
            match (
                git_diff_input.as_ref(),
                need_base_cruise.then_some(reuse_cache.as_ref()).flatten(),
            ) {
                (Some(git_in), None) => {
                    if prep.is_visualize {
                        Some(git_in.empty_viz_diff(&output.graph))
                    } else {
                        // Base and Head are identical for all inputs: zero newly introduced violations.
                        violations.clear();
                        None
                    }
                }
                (Some(_), Some(_)) if !prep.is_visualize && violations.is_empty() => {
                    // Head has no violations at all, so Base cannot have fewer: skip Base cruise.
                    None
                }
                (Some(git_in), Some(cache)) => {
                    let mut base_opts = prep.opts.clone();
                    base_opts.extract.symbols = prep.base_needs_symbols;
                    let base_usage_needs_entries =
                        base_opts.extract.symbols && prep.plugins_need_symbols;
                    base_opts.manifests = prep.engine.wants_manifests() || base_usage_needs_entries;
                    base_opts.manifest_peers = prep.engine.wants_peers();
                    base_opts.manifest_tool_configs =
                        prep.engine.wants_tool_configs() || base_usage_needs_entries;
                    base_opts.manifest_tool_config_entries =
                        prep.engine.wants_tool_config_entries() || base_usage_needs_entries;
                    base_opts.file_tree = prep.engine.wants_file_tree();

                    let t_base = Instant::now();
                    let base_out =
                        match cruise_base_in_pool(&base_opts, &prep.pool, &git_in.overlay, cache) {
                            Ok(o) => o,
                            Err(e) => return Err(fail(err, e)),
                        };
                    diff_timings.base_cruise = t_base.elapsed();

                    let t_rules = Instant::now();
                    let plugins_need_symbols = prep.plugins_need_symbols;
                    let base_violations = if engine.has_active_rules() {
                        let prev_secondary = self
                            .external_rules
                            .as_deref()
                            .is_some_and(|r| r.swap_secondary_run(true));
                        let base_run = prep.pool.install(|| {
                            engine.run_with_needs(
                                &base_out.graph,
                                cwd,
                                &base_out.workspace,
                                &base_out.manifests,
                                base_out.file_tree.as_ref(),
                                base_opts.extract.symbols,
                                ReportNeeds {
                                    usage: plugins_need_symbols,
                                    entries: false,
                                    layers: false,
                                    scc_all: false,
                                    collect_fixes: prep.is_visualize,
                                },
                            )
                        });
                        if let Some(r) = self.external_rules.as_deref() {
                            r.swap_secondary_run(prev_secondary);
                        }
                        if !base_run.fatal.is_empty() {
                            for f in &base_run.fatal {
                                let _ = writeln!(err, "error: {f}");
                            }
                            return Err(CliRunResult::InvalidOptions);
                        }
                        let base_after_baseline = match prep.loaded_baseline.as_ref() {
                            Some(b) => b.apply(&base_out.graph, base_run.violations).remaining,
                            None => base_run.violations,
                        };
                        match prep.workspace_matcher.as_ref() {
                            Some(matcher) => WorkspaceScope::new(&base_out.workspace, matcher)
                                .filter_violations(&base_out.graph, base_after_baseline),
                            None => base_after_baseline,
                        }
                    } else {
                        vec![]
                    };
                    diff_timings.base_rules = t_rules.elapsed();

                    let t_diff = Instant::now();
                    let computed = if prep.is_visualize {
                        let pkg_changes = crate::git_diff::collect_package_changes(
                            &prep.cwd,
                            &base_out.workspace,
                            &output.workspace,
                            &git_in.overlay,
                        );
                        Some(crate::git_diff::compute_graph_diff(
                            &base_out.graph,
                            &base_out.workspace,
                            &output.graph,
                            &base_violations,
                            &violations,
                            git_in,
                            pkg_changes,
                        ))
                    } else {
                        violations = crate::git_diff::filter_added_violations(
                            &base_out.graph,
                            &output.graph,
                            &base_violations,
                            violations,
                        );
                        if cache_diff_base {
                            prep.cached_diff_base = Some(CachedDiffBase {
                                graph: base_out.graph,
                                violations: base_violations,
                            });
                        }
                        None
                    };
                    diff_timings.compute_diff = t_diff.elapsed();
                    computed
                }
                (None, _) => None,
            }
        };
        if retain_fix_cache {
            prep.fix_reuse_cache = reuse_cache;
        }
        let (errors, warnings) = (
            violations
                .iter()
                .filter(|v| v.level == ViolationLevel::Error)
                .count(),
            violations
                .iter()
                .filter(|v| v.level == ViolationLevel::Warn)
                .count(),
        );
        let mut pass_warnings = run.warnings;
        pass_warnings.extend(extra_warnings);
        if emit_warnings && !args.quiet {
            for w in &pass_warnings {
                let _ = writeln!(err, "warning: {w}");
            }
        }
        let usage = run.usage.or_else(|| {
            (prep.symbols && prep.need_report_usage)
                .then(|| ExportUsage::empty(output.graph.module_count()))
        });
        Ok(PassResult {
            graph: output.graph,
            workspace: output.workspace,
            violations,
            suppressed: run.suppressed,
            baselined,
            stale_baseline,
            usage,
            scc_all: run.scc_all,
            metrics: run.metrics,
            entries: run.entries,
            layers: run.layers,
            diff,
            errors,
            warnings,
            pass_warnings,
            cruise_timings: output.timings,
            run_timings: run.timings,
            diff_timings,
        })
    }
}

struct CachedDiffBase {
    graph: oxcruise_core::Graph,
    violations: Vec<oxcruise_core::Violation>,
}

struct PreparedRun {
    cwd: PathBuf,
    loaded_baseline: Option<Baseline>,
    loaded_warnings: Vec<String>,
    engine: Engine,
    opts: oxcruise_graph::CruiseOptions,
    affected_changed: Option<Vec<String>>,
    workspace_matcher: Option<oxcruise_graph::PathMatcher>,
    initial_git_diff: Option<crate::git_diff::GitDiffInput>,
    initial_git_diff_elapsed: Duration,
    cached_diff_base: Option<CachedDiffBase>,
    fix_reuse_cache: Option<CruiseReuseCache>,
    is_visualize: bool,
    plugins_need_symbols: bool,
    need_report_usage: bool,
    need_report_scc: bool,
    collect_fixes: bool,
    symbols: bool,
    base_needs_symbols: bool,
    production: bool,
    pool: rayon::ThreadPool,
}

impl PreparedRun {
    fn into_analysis(self, pass: PassResult) -> Analysis {
        let mut report_warnings = self.loaded_warnings;
        report_warnings.extend(pass.pass_warnings);
        Analysis {
            cwd: self.cwd,
            graph: pass.graph,
            workspace: pass.workspace,
            violations: pass.violations,
            suppressed: pass.suppressed,
            baselined: pass.baselined,
            stale_baseline: pass.stale_baseline,
            usage: pass.usage,
            scc_all: pass.scc_all,
            metrics: pass.metrics,
            entries: pass.entries,
            layers: pass.layers,
            diff: pass.diff,
            production: self.production,
            errors: pass.errors,
            warnings: pass.warnings,
            report_warnings,
            cruise_timings: pass.cruise_timings,
            run_timings: pass.run_timings,
            diff_timings: pass.diff_timings,
            pool: self.pool,
        }
    }
}

struct PassResult {
    graph: oxcruise_core::Graph,
    workspace: Vec<oxcruise_resolve::WorkspacePackage>,
    violations: Vec<oxcruise_core::Violation>,
    suppressed: usize,
    baselined: usize,
    stale_baseline: Vec<String>,
    usage: Option<ExportUsage>,
    scc_all: Option<Scc>,
    metrics: Option<Vec<Metrics>>,
    entries: Option<EntrySet>,
    layers: Option<LayersInfo>,
    diff: Option<oxcruise_visualize::VizDiffInput>,
    errors: usize,
    warnings: usize,
    pass_warnings: Vec<String>,
    cruise_timings: CruiseTimings,
    run_timings: RunTimings,
    diff_timings: DiffTimings,
}

struct FixDelta {
    modified: rustc_hash::FxHashSet<PathBuf>,
    deleted: rustc_hash::FxHashSet<PathBuf>,
    resolve_config_changed: bool,
    tool_config_changed: bool,
}

impl FixDelta {
    fn from_applied(
        cwd: &Path,
        applied: &crate::fix::Applied,
        explicit_tsconfig: Option<&Path>,
    ) -> Self {
        let mut resolve_config_changed = false;
        let mut tool_config_changed = false;
        let explicit_tsconfig = explicit_tsconfig.map(clean_path);
        let to_abs = |rel: &str, res_cfg: &mut bool, tool_cfg: &mut bool| -> PathBuf {
            let abs = cwd.join(rel);
            let name = abs.file_name().and_then(|s| s.to_str());
            if crate::git_diff::is_resolve_config_path(&abs)
                || explicit_tsconfig.as_deref() == Some(abs.as_path())
            {
                *res_cfg = true;
            } else if crate::git_diff::is_tool_config_path(&abs)
                || name.is_some_and(|n| n.ends_with(".html") && n != "oxcruise-report.html")
            {
                *tool_cfg = true;
            }
            abs
        };
        let modified = applied
            .modified_files
            .iter()
            .map(|f| to_abs(f, &mut resolve_config_changed, &mut tool_config_changed))
            .collect();
        let deleted = applied
            .deleted_files
            .iter()
            .map(|f| to_abs(f, &mut resolve_config_changed, &mut tool_config_changed))
            .collect();
        Self {
            modified,
            deleted,
            resolve_config_changed,
            tool_config_changed,
        }
    }
}

struct WorkspaceScope<'a> {
    selected: Vec<bool>,
    by_dir: rustc_hash::FxHashMap<&'a str, usize>,
    root_idx: Option<usize>,
    matched_any: bool,
}

impl<'a> WorkspaceScope<'a> {
    fn new(
        workspace: &'a [oxcruise_resolve::WorkspacePackage],
        matcher: &oxcruise_graph::PathMatcher,
    ) -> Self {
        let selected: Vec<bool> = workspace
            .iter()
            .map(|ws| matcher.is_match_any(&[ws.name.as_str(), ws.rel_dir.as_str()]))
            .collect();
        let matched_any = selected.iter().any(|&s| s);
        let mut by_dir =
            rustc_hash::FxHashMap::with_capacity_and_hasher(workspace.len(), Default::default());
        let mut root_idx = None;
        for (i, ws) in workspace.iter().enumerate() {
            if ws.rel_dir.is_empty() {
                root_idx = Some(i);
            } else {
                by_dir.insert(ws.rel_dir.as_str(), i);
            }
        }
        Self {
            selected,
            by_dir,
            root_idx,
            matched_any,
        }
    }

    /// Nearest workspace package for a project-relative path in O(directory depth).
    fn index_of_path(&self, path: &str) -> Option<usize> {
        let normalized = crate::fix::normalize_rel_target(path);
        let mut cur = normalized.as_deref().unwrap_or(path);
        loop {
            if let Some(&idx) = self.by_dir.get(cur) {
                return Some(idx);
            }
            match cur.rsplit_once('/') {
                Some((parent, _)) => cur = parent,
                None => return self.root_idx,
            }
        }
    }

    fn contains_path(&self, path: &str) -> bool {
        self.index_of_path(path)
            .is_some_and(|idx| self.selected.get(idx).copied().unwrap_or(false))
    }

    fn contains_module(&self, graph: &oxcruise_core::Graph, m: oxcruise_core::ModuleId) -> bool {
        graph
            .module(m)
            .package
            .is_some_and(|idx| self.selected.get(idx as usize).copied().unwrap_or(false))
    }

    fn filter_violations(
        &self,
        graph: &oxcruise_core::Graph,
        violations: Vec<oxcruise_core::Violation>,
    ) -> Vec<oxcruise_core::Violation> {
        if !self.matched_any {
            return vec![];
        }
        violations
            .into_iter()
            .filter(|v| match &v.subject {
                oxcruise_core::Subject::File(path) | oxcruise_core::Subject::Path(path) => {
                    self.contains_path(path)
                }
                _ => {
                    self.contains_module(graph, v.from)
                        || v.path
                            .iter()
                            .any(|step| self.contains_module(graph, step.module))
                }
            })
            .collect()
    }
}

fn first_parse_error(graph: &oxcruise_core::Graph) -> Option<(usize, &str)> {
    let mut count = 0usize;
    let mut first: Option<&str> = None;
    for m in graph.modules() {
        if m.kind == oxcruise_core::ModuleKind::Local && m.parse_error.is_some() {
            count += 1;
            if first.is_none() {
                first = Some(m.path.as_str());
            }
        }
    }
    first.map(|path| (count, path))
}

fn apply_fixes_for_pass(
    prep: &PreparedRun,
    ws_scope: Option<&WorkspaceScope<'_>>,
    violations: Vec<oxcruise_core::Violation>,
    fix_opts: crate::fix::FixOptions,
) -> Result<crate::fix::Applied, String> {
    crate::fix::apply_where(&prep.cwd, violations, fix_opts, |file| {
        ws_scope.is_none_or(|scope| scope.contains_path(file))
    })
}

fn has_eligible_fix(
    ws_scope: Option<&WorkspaceScope<'_>>,
    violations: &[oxcruise_core::Violation],
    fix_opts: crate::fix::FixOptions,
) -> bool {
    violations.iter().any(|v| {
        let Some(fix) = &v.fix else {
            return false;
        };
        if fix.kind == FixKind::Dangerous && !fix_opts.dangerous {
            return false;
        }
        if !fix.delete_file && fix.edits.is_empty() {
            return false;
        }
        match ws_scope {
            None => true,
            Some(scope) => crate::fix::normalize_rel_target(&fix.file)
                .is_some_and(|norm| scope.contains_path(&norm)),
        }
    })
}

fn clean_path(path: &Path) -> PathBuf {
    path.components().fold(PathBuf::new(), |mut acc, c| {
        match c {
            std::path::Component::ParentDir => {
                acc.pop();
            }
            std::path::Component::CurDir => {}
            other => acc.push(other),
        }
        acc
    })
}

fn prune_deleted_entries(
    root: &Path,
    entries: &mut Vec<String>,
    deleted: &rustc_hash::FxHashSet<String>,
) {
    entries.retain(|entry| {
        if entry.starts_with('!') || entry.contains(['*', '?', '[', '{']) {
            return true;
        }
        let cleaned = clean_path(&root.join(entry));
        let rel = oxcruise_resolve::relative_to(root, &cleaned);
        !crate::fix::normalize_rel_target(&rel).is_some_and(|norm| deleted.contains(&norm))
    });
}

fn threads(n: Option<usize>) -> usize {
    n.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from))
}

fn fail(err: &mut dyn Write, msg: impl std::fmt::Display) -> CliRunResult {
    let _ = writeln!(err, "error: {msg}");
    CliRunResult::InvalidOptions
}

fn open_in_browser(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/c", "start", ""]).arg(path);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_deleted_entries_matches_relative_and_absolute_paths_only() {
        let root = std::env::temp_dir().join("oxcruise-prune-test");
        let abs_dead = root.join("src/dead.ts").to_string_lossy().into_owned();
        let mut entries = vec![
            "src/dead.ts".into(),
            "./src/dead.ts".into(),
            abs_dead,
            "src/keep.ts".into(),
            "src/**/*.ts".into(),
            "src".into(),
        ];
        let deleted = rustc_hash::FxHashSet::from_iter(["src/dead.ts".to_string()]);
        prune_deleted_entries(&root, &mut entries, &deleted);
        assert_eq!(entries, vec!["src/keep.ts", "src/**/*.ts", "src"]);
    }

    #[test]
    fn fix_delta_marks_html_entries_as_tool_config_changes() {
        let cwd = Path::new("/repo");
        let applied_html = crate::fix::Applied {
            remaining: vec![],
            fixed: vec![],
            modified_files: rustc_hash::FxHashSet::from_iter(["index.html".to_string()]),
            deleted_files: rustc_hash::FxHashSet::default(),
        };
        assert!(FixDelta::from_applied(cwd, &applied_html, None).tool_config_changed);

        let applied_report = crate::fix::Applied {
            remaining: vec![],
            fixed: vec![],
            modified_files: rustc_hash::FxHashSet::from_iter(["oxcruise-report.html".to_string()]),
            deleted_files: rustc_hash::FxHashSet::default(),
        };
        assert!(!FixDelta::from_applied(cwd, &applied_report, None).tool_config_changed);

        let applied_custom_ts = crate::fix::Applied {
            remaining: vec![],
            fixed: vec![],
            modified_files: rustc_hash::FxHashSet::from_iter(["config/ts.json".to_string()]),
            deleted_files: rustc_hash::FxHashSet::default(),
        };
        assert!(!FixDelta::from_applied(cwd, &applied_custom_ts, None).resolve_config_changed);
        assert!(
            FixDelta::from_applied(
                cwd,
                &applied_custom_ts,
                Some(Path::new("/repo/./config/ts.json"))
            )
            .resolve_config_changed
        );
    }

    #[test]
    fn workspace_scope_normalizes_plugin_file_paths() {
        let ws = vec![
            oxcruise_resolve::WorkspacePackage {
                name: "@acme/a".into(),
                rel_dir: "packages/a".into(),
                dir: PathBuf::from("/repo/packages/a"),
            },
            oxcruise_resolve::WorkspacePackage {
                name: "@acme/b".into(),
                rel_dir: "packages/b".into(),
                dir: PathBuf::from("/repo/packages/b"),
            },
        ];
        let matcher = oxcruise_graph::PathMatcher::new(&["@acme/a".to_string()]).unwrap();
        let scope = WorkspaceScope::new(&ws, &matcher);
        assert!(scope.contains_path("packages/a/package.json"));
        assert!(scope.contains_path("./packages/a/package.json"));
        assert!(scope.contains_path("packages\\a\\package.json"));
        assert!(!scope.contains_path("./packages/b/package.json"));
    }

    #[test]
    fn broken_pipe_on_stdout_exits_cleanly_without_stderr() {
        struct BrokenPipeWriter;
        impl std::io::Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{ "main": "src/index.ts" }"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("src/index.ts"), "export const x = 1;\n").unwrap();

        for fmt in ["json", "sarif", "gitlab", "markdown", "github", "text"] {
            let mut out = BrokenPipeWriter;
            let mut err = Vec::new();
            let res = CliRunner::new(vec!["src".into(), "-f".into(), fmt.into()])
                .with_cwd(dir.path().to_path_buf())
                .run(&mut out, &mut err);
            assert_eq!(res, CliRunResult::Success, "format={fmt}");
            assert!(
                err.is_empty(),
                "expected empty stderr on BrokenPipe for {fmt}, got: {}",
                String::from_utf8_lossy(&err)
            );
        }

        // When violations exist, BrokenPipe must still preserve the policy verdict (`FoundErrors`)
        // instead of returning `Success`.
        std::fs::write(
            dir.path().join("src/index.ts"),
            "import './does-not-exist';\n",
        )
        .unwrap();
        let mut out = BrokenPipeWriter;
        let mut err = Vec::new();
        let res = CliRunner::new(vec!["src".into(), "-f".into(), "json".into()])
            .with_cwd(dir.path().to_path_buf())
            .run(&mut out, &mut err);
        assert!(
            matches!(res, CliRunResult::FoundErrors { errors } if errors > 0),
            "expected FoundErrors on BrokenPipe with violations, got {res:?}"
        );
        assert!(
            err.is_empty(),
            "expected empty stderr on BrokenPipe, got: {}",
            String::from_utf8_lossy(&err)
        );
    }
}
