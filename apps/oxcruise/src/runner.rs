use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use clap::Parser;
use oxcruise_config::{Category, JsConfigLoader, NodeSubprocessLoader};
use oxcruise_core::ViolationLevel;
use oxcruise_graph::analyses::{BitSet, ExportUsage, Scc};
use oxcruise_graph::{CruiseTimings, cruise_in_pool};
use oxcruise_report::{
    CruiseResult, ExternalReporters, GraphReport, OutputFormat, ReporterOptions, Totals,
    render_graph,
};
use oxcruise_rules::{
    Engine, EntrySet, ExternalRules, LayersInfo, PluginRef, RunTimings, builtin_rules,
};

use crate::args::{Cli, Mode};
use crate::baseline::{self, Baseline};
use crate::result::CliRunResult;
use crate::{config_io, init, migrate, options, rules_list};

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
    /// Default entry points (only populated for `--visualize`).
    pub entries: Option<EntrySet>,
    /// Active `layers` rule summary (only populated for `--visualize`).
    pub layers: Option<LayersInfo>,
    /// Directly changed modules when `--affected` or `--affected-files` was used.
    pub changed_modules: Option<BitSet>,
    /// Changed modules plus transitive dependents when `--affected` or `--affected-files` was used.
    pub affected_modules: Option<BitSet>,
    /// Git ref passed to `--affected`, if any.
    pub affected_ref: Option<String>,
    /// Whether `--production` was passed.
    pub production: bool,
    pub errors: usize,
    pub warnings: usize,
    /// Config and engine warnings (dead `forbid` rules, no-entry warnings, etc.).
    pub report_warnings: Vec<String>,
    pub cruise_timings: CruiseTimings,
    pub run_timings: RunTimings,
}

pub struct CliRunner {
    args: Vec<String>,
    js_loader: Box<dyn JsConfigLoader>,
    external_rules: Option<Arc<dyn ExternalRules>>,
    external_reporters: Option<Arc<dyn ExternalReporters>>,
    cwd: Option<PathBuf>,
    stdout_is_tty: bool,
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

    pub fn run_stdio(mut self) -> CliRunResult {
        self.stdout_is_tty = std::io::stdout().is_terminal();
        let (stdout, stderr) = (std::io::stdout(), std::io::stderr());
        let mut out = std::io::BufWriter::with_capacity(64 * 1024, stdout.lock());
        let result = self.run(&mut out, &mut stderr.lock());
        let _ = out.flush();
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
            Mode::Migrate => {
                let cwd = self.resolve_cwd(cli.cwd.as_deref());
                let source = cli.migrate.as_ref().and_then(|s| s.as_deref());
                migrate::run(
                    source,
                    cli.config.as_deref(),
                    &cwd,
                    self.js_loader.as_ref(),
                    out,
                    err,
                )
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
            Mode::Check => return self.analyze(&cli, true, err),
            Mode::Init => "--init",
            Mode::Migrate => "--migrate",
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
                Ok(l) => Some(l.config),
                Err(e) => return fail(err, e),
            }
        } else {
            None
        };
        match args.format.as_str() {
            "json" => {
                rules_list::json(out, config.as_ref());
                CliRunResult::Success
            }
            "default" => {
                rules_list::table(out, config.as_ref());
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
        let need_report_usage = matches!(format, OutputFormat::Json | OutputFormat::External(_));
        let analysis = match self.analyze(args, need_report_usage, err) {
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
            errors,
            warnings,
            report_warnings,
            cruise_timings,
            run_timings,
            ..
        } = analysis;
        let (violations, errors, warnings) = if args.fix {
            match crate::fix::apply(&cwd, violations) {
                Ok(applied) => {
                    let count = |s| applied.fixed.iter().filter(|v| v.level == s).count();
                    let (fixed_errors, fixed_warnings) =
                        (count(ViolationLevel::Error), count(ViolationLevel::Warn));
                    if !applied.fixed.is_empty() {
                        let _ = writeln!(
                            err,
                            "fixed {} problem(s); run again to see what that unlocked",
                            applied.fixed.len()
                        );
                    }
                    (
                        applied.remaining,
                        errors - fixed_errors,
                        warnings - fixed_warnings,
                    )
                }
                Err(e) => return fail(err, e),
            }
        } else {
            (violations, errors, warnings)
        };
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
            .map(|u| move |m, name: &str| u.is_used(m, name));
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
        };
        let t_report = Instant::now();
        if let Err(e) = render_graph(
            &format,
            &report,
            &reporter_opts,
            self.external_reporters.as_deref(),
            out,
        ) {
            return fail(err, e);
        }
        let report_elapsed = t_report.elapsed();
        if std::env::var_os("OXCRUISE_TIMINGS").is_some_and(|v| !v.is_empty() && v != "0") {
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
        if format == OutputFormat::Human || format == OutputFormat::Long {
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

        if args.fail_on_stale_baseline && !stale_baseline.is_empty() {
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

        if errors > 0 {
            return CliRunResult::FoundErrors { errors };
        }
        if let Some(max) = args.max_warnings
            && warnings > max as usize
        {
            let _ = writeln!(
                err,
                "error: found {warnings} warning(s), which exceeds the maximum of {max}"
            );
            return CliRunResult::MaxWarningsExceeded { warnings, max };
        }
        if args.fail_on_stale_baseline && !stale_baseline.is_empty() {
            return CliRunResult::StaleBaseline {
                stale: stale_baseline.len(),
            };
        }
        CliRunResult::Success
    }

    /// Write all current violations to a baseline file.
    fn write_baseline(&self, args: &Cli, out: &mut dyn Write, err: &mut dyn Write) -> CliRunResult {
        let analysis = match self.analyze(args, false, err) {
            Ok(a) => a,
            Err(result) => return result,
        };
        let Analysis {
            cwd,
            graph,
            violations,
            ..
        } = analysis;
        let violations = if args.fix {
            match crate::fix::apply(&cwd, violations) {
                Ok(applied) => {
                    if !applied.fixed.is_empty() {
                        let _ = writeln!(
                            err,
                            "fixed {} problem(s); run again to see what that unlocked",
                            applied.fixed.len()
                        );
                    }
                    applied.remaining
                }
                Err(e) => return fail(err, e),
            }
        } else {
            violations
        };
        let target_arg = args
            .write_baseline
            .as_deref()
            .expect("WriteBaseline requires --write-baseline");
        let target = baseline::resolve_path(&cwd, target_arg);
        let count = match Baseline::write(&target, &graph, &violations) {
            Ok(n) => n,
            Err(e) => return fail(err, e),
        };
        let plural = if count == 1 { "entry" } else { "entries" };
        let _ = writeln!(out, "wrote {} ({count} {plural})", target.display());
        CliRunResult::Success
    }

    /// Remove stale entries from an existing baseline file without adding new violations.
    fn prune_baseline(&self, args: &Cli, out: &mut dyn Write, err: &mut dyn Write) -> CliRunResult {
        let analysis = match self.analyze(args, false, err) {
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
        CliRunResult::Success
    }

    /// Write the architecture site. It shows the graph, so it does not gate: violations do not fail it.
    fn visualize(&self, args: &Cli, err: &mut dyn Write) -> CliRunResult {
        let analysis = match self.analyze(args, true, err) {
            Ok(a) => a,
            Err(result) => return result,
        };
        let mut result = result_of(
            &analysis.cwd,
            &analysis.graph,
            &analysis.workspace,
            &analysis.violations,
            Totals {
                error: analysis.errors,
                warn: analysis.warnings,
                suppressed: analysis.suppressed,
                baselined: analysis.baselined,
            },
            analysis.scc_all.as_ref(),
            analysis.usage.as_ref(),
        )
        .with_stale_baseline(analysis.stale_baseline);
        result.warnings = analysis.report_warnings;

        let n = analysis.graph.module_count();
        let bitset_to_vec = |bs: &BitSet| -> Vec<bool> { (0..n).map(|i| bs.contains(i)).collect() };
        let (is_entry, is_dev_entry) = match &analysis.entries {
            Some(e) => (bitset_to_vec(&e.declared), bitset_to_vec(&e.dev_declared)),
            None => (vec![], vec![]),
        };
        let is_changed = analysis
            .changed_modules
            .as_ref()
            .map(bitset_to_vec)
            .unwrap_or_default();
        let is_affected = analysis
            .affected_modules
            .as_ref()
            .map(bitset_to_vec)
            .unwrap_or_default();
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
        let layers = analysis.layers.map(|l| oxcruise_visualize::VizLayersInput {
            names: l.names,
            allow: l.allow,
            default_allow: l.default_allow,
            module_layer: l.module_layer,
        });
        let ctx = oxcruise_visualize::VizContext {
            graph: Some(&analysis.graph),
            workspace,
            raw_violations: &analysis.violations,
            is_entry,
            is_dev_entry,
            is_changed,
            is_affected,
            affected_ref: analysis.affected_ref.as_deref(),
            layers,
            production: analysis.production,
        };

        let dir = match args.visualize.as_ref().and_then(|d| d.as_deref()) {
            Some(d) if d.is_absolute() => d.to_path_buf(),
            Some(d) => analysis.cwd.join(d),
            None => analysis.cwd.join("oxcruise-report"),
        };
        if let Err(e) = oxcruise_visualize::write_site_with(&dir, &result, &ctx) {
            return fail(err, format!("cannot write {}: {e}", dir.display()));
        }
        let index_html = dir.join("index.html");
        let _ = writeln!(
            err,
            "wrote {} ({} modules, {} violations)",
            index_html.display(),
            result.modules.len(),
            result.violations.len()
        );
        if args.open
            && let Err(e) = open_in_browser(&index_html)
        {
            let _ = writeln!(
                err,
                "warning: could not open {} in browser: {e}",
                index_html.display()
            );
        }
        CliRunResult::Success
    }

    /// Everything up to the report: config, graph, rules.
    fn analyze(
        &self,
        args: &Cli,
        need_report_usage: bool,
        err: &mut dyn Write,
    ) -> Result<Analysis, CliRunResult> {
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

        let loaded = match config_io::load(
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
        if !pre_errors.is_empty() {
            for msg in pre_errors {
                let _ = writeln!(err, "error: {msg}");
            }
            return Err(CliRunResult::InvalidOptions);
        }
        let engine = engine.expect("no errors implies engine");
        let mut opts = opts.expect("no errors implies opts");
        // symbols cost a second walk over every file, so they are extracted only when asked for
        // (`symbols`, `--symbols`), or when a rule or a plugin reads them
        let is_visualize = args.mode() == Mode::Visualize;
        let plugins_need_symbols = self
            .external_rules
            .as_ref()
            .is_some_and(|x| x.needs_symbols());
        let need_report_usage = need_report_usage || plugins_need_symbols;
        opts.extract.symbols =
            engine.wants_symbols() || config.symbols() || args.symbols || plugins_need_symbols;
        // what is used depends on the manifests (entry points), whichever rules are on
        opts.manifests = engine.wants_manifests() || opts.extract.symbols || is_visualize;
        opts.manifest_peers = engine.wants_peers();
        opts.manifest_tool_configs =
            engine.wants_tool_configs() || opts.extract.symbols || is_visualize;
        opts.manifest_tool_config_entries =
            engine.wants_tool_config_entries() || opts.extract.symbols || is_visualize;
        opts.file_tree = engine.wants_file_tree();
        let symbols = opts.extract.symbols;
        let pool = match rayon::ThreadPoolBuilder::new()
            .num_threads(opts.threads.unwrap_or(0))
            .build()
        {
            Ok(p) => p,
            Err(e) => return Err(fail(err, e)),
        };
        let output = match cruise_in_pool(&opts, &pool) {
            Ok(o) => o,
            Err(e) => return Err(fail(err, e)),
        };
        let run = pool.install(|| {
            if is_visualize {
                engine.run_for_visualize(
                    &output.graph,
                    &cwd,
                    &output.workspace,
                    &output.manifests,
                    output.file_tree.as_ref(),
                    symbols,
                )
            } else {
                engine.run_for_report(
                    &output.graph,
                    &cwd,
                    &output.workspace,
                    &output.manifests,
                    output.file_tree.as_ref(),
                    symbols,
                    need_report_usage,
                )
            }
        });
        if !run.fatal.is_empty() {
            for f in &run.fatal {
                let _ = writeln!(err, "error: {f}");
            }
            return Err(CliRunResult::InvalidOptions);
        }
        let (raw_violations, changed_modules, affected_modules) = match affected_changed {
            Some(changed) => {
                let (changed_set, affected_set) =
                    crate::affected::changed_and_affected_modules(&output.graph, &changed);
                let filtered = crate::affected::filter_violations(
                    &output.graph,
                    &affected_set,
                    run.violations,
                );
                (filtered, Some(changed_set), Some(affected_set))
            }
            None => (run.violations, None, None),
        };
        let (violations, baselined, stale_baseline) = match loaded_baseline {
            Some(b) => {
                let applied = b.apply(&output.graph, raw_violations);
                (applied.remaining, applied.baselined, applied.stale)
            }
            None => (raw_violations, 0, vec![]),
        };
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
        // problems with the config itself (a forbid rule that matches nothing) go to stderr
        if !args.quiet {
            for w in &run.warnings {
                let _ = writeln!(err, "warning: {w}");
            }
        }
        let mut report_warnings = loaded.warnings;
        report_warnings.extend(run.warnings);
        let usage = run.usage.or_else(|| {
            (symbols && need_report_usage).then(|| ExportUsage::empty(output.graph.module_count()))
        });
        Ok(Analysis {
            cwd,
            graph: output.graph,
            workspace: output.workspace,
            violations,
            suppressed: run.suppressed,
            baselined,
            stale_baseline,
            usage,
            scc_all: run.scc_all,
            entries: run.entries,
            layers: run.layers,
            changed_modules,
            affected_modules,
            affected_ref: args.affected.clone(),
            production: args.production,
            errors,
            warnings,
            report_warnings,
            cruise_timings: output.timings,
            run_timings: run.timings,
        })
    }
}

/// The result of an analysis, as the reporters and the site read it.
fn result_of(
    cwd: &Path,
    graph: &oxcruise_core::Graph,
    workspace: &[oxcruise_resolve::WorkspacePackage],
    violations: &[oxcruise_core::Violation],
    totals: Totals,
    scc_all: Option<&Scc>,
    usage: Option<&ExportUsage>,
) -> CruiseResult {
    let used = usage.map(|u| move |m, name: &str| u.is_used(m, name));
    CruiseResult::build_with_scc(
        graph,
        workspace,
        cwd.to_path_buf(),
        violations,
        totals,
        vec![],
        scc_all,
        used.as_ref().map(|f| f as &oxcruise_report::ExportUsed<'_>),
    )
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
