//! The Node side of the plugin system, reached through napi `ThreadsafeFunction`s.
//!
//! Everything here is called from the *blocking* thread that runs the synchronous
//! `CliRunner`, never from a rayon worker or the JS thread, so `block_on` on a JS promise
//! cannot deadlock the event loop.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use napi::Status;
use napi::bindgen_prelude::{Buffer, Promise, block_on};
use napi::threadsafe_function::ThreadsafeFunction;
use oxcruise_config::{ConfigError, JsConfigLoader};
use oxcruise_core::{CycleStep, EdgeId, Fix, Graph, Loc, ModuleId};
use oxcruise_graph::analyses::ExportUsage;
use oxcruise_report::ExternalReporters;
use oxcruise_resolve::WorkspacePackage;
use oxcruise_rules::{
    AnalysisCache, ExternalRuleId, ExternalRuleSpec, ExternalRules, ExternalTarget,
    ExternalViolation, PluginRef,
};
use serde::Deserialize;

use super::graph_buffer;

/// `(string) -> Promise<string>`
pub(crate) type StringCb = ThreadsafeFunction<String, Promise<String>, String, Status, false>;
/// `({ graph, rules }) -> Promise<string>`
pub(crate) type GraphCb =
    ThreadsafeFunction<RunRulesRequest, Promise<String>, RunRulesRequest, Status, false>;
/// `({ name, resultJson }) -> Promise<string>`
pub(crate) type PairCb =
    ThreadsafeFunction<RenderRequest, Promise<String>, RenderRequest, Status, false>;

/// Everything the plugin rules need, sent once per run.
#[expect(unreachable_pub)]
#[napi_derive::napi(object)]
pub struct RunRulesRequest {
    /// The graph in the layout of `graph_buffer`.
    pub graph: Buffer,
    /// JSON `[{ id, name, level, options }]`.
    pub rules: String,
    /// Whether the host should cache this graph as the primary run's graph for custom reporters.
    /// `false` during secondary runs such as `--diff` base evaluation.
    pub retain_graph: bool,
}

#[expect(unreachable_pub)]
#[napi_derive::napi(object)]
pub struct RenderRequest {
    /// `plugin/reporter`
    pub name: String,
    /// The native `json` result.
    pub result_json: String,
}

/// The four functions `src-js/cli.ts` hands to `run()`.
pub(crate) struct Callbacks {
    pub(crate) load_plugin: StringCb,
    pub(crate) run_rules: GraphCb,
    pub(crate) render_report: PairCb,
    pub(crate) load_js_config: StringCb,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadedPlugin {
    name: String,
    #[serde(default)]
    rules: Vec<String>,
    #[serde(default)]
    reporters: Vec<String>,
    /// Globs of modules the plugin declares as entry points.
    #[serde(default)]
    entries: Vec<String>,
    /// Globs of modules the plugin declares as dev entry points.
    #[serde(default)]
    dev_entries: Vec<String>,
    /// The plugin reads exports and used names (`needs: ["symbols"]`).
    #[serde(default)]
    symbols: bool,
    /// Custom `JSDoc` tag names (without leading `@`) requested by the plugin (`jsdocTags`).
    #[serde(default)]
    jsdoc_tags: Vec<String>,
    /// Per-rule fix kind (`"safe"` or `"dangerous"`), populated from `meta.fixable` / `meta.fixKind`.
    #[serde(default)]
    rule_fix_kinds: rustc_hash::FxHashMap<String, oxcruise_core::FixKind>,
    /// Per-rule documentation string from `meta.docs`.
    #[serde(default)]
    rule_docs: rustc_hash::FxHashMap<String, String>,
}

/// A graph buffer with the `(modules, edges)` of the graph it encodes.
type Encoded = ((usize, usize), Vec<u8>);

pub(crate) struct Host {
    cb: Callbacks,
    plugins: Mutex<Vec<LoadedPlugin>>,
    cwd: Mutex<Option<String>>,
    /// The graph as last sent to the plugin rules, for `cruise()` to hand back to JS instead of
    /// encoding it again. `(modules, edges)` guards against a different graph.
    encoded: Mutex<Option<Encoded>>,
    /// Keep a copy of the buffer in `encoded`; only `cruise()` reuses it.
    keep_encoded: AtomicBool,
    /// True during secondary runs (such as `--diff` base evaluation) so neither `encoded` nor the
    /// JS reporter's cached head graph is overwritten by the base revision.
    secondary_run: AtomicBool,
    /// Warnings emitted via `ctx.warn()` during the last `run()` call.
    warnings: Mutex<Vec<String>>,
}

impl Host {
    pub(crate) fn new(cb: Callbacks) -> Self {
        Self {
            cb,
            plugins: Mutex::new(vec![]),
            cwd: Mutex::new(None),
            encoded: Mutex::new(None),
            keep_encoded: AtomicBool::new(false),
            secondary_run: AtomicBool::new(false),
            warnings: Mutex::new(vec![]),
        }
    }

    /// Remember the buffer sent to plugin rules, for `take_encoded`.
    pub(crate) fn keep_encoded_graph(&self) {
        self.keep_encoded.store(true, Ordering::Relaxed);
    }

    /// The buffer of `graph` that plugin rules were given, if they ran on this graph.
    pub(crate) fn take_encoded(&self, graph: &Graph) -> Option<Vec<u8>> {
        let (shape, bytes) = self.encoded.lock().expect("poisoned").take()?;
        (shape == (graph.module_count(), graph.edge_count())).then_some(bytes)
    }
}

fn js_err(e: napi::Error) -> String {
    e.reason
}

impl ExternalRules for Host {
    fn load_plugins(&self, plugins: &[PluginRef], cwd: &Path) -> Result<(), String> {
        *self.cwd.lock().expect("poisoned") = Some(cwd.to_string_lossy().into_owned());
        let mut errors = vec![];
        for plugin in plugins {
            let spec = &plugin.specifier;
            let request =
                serde_json::json!({ "specifier": spec, "alias": plugin.alias, "cwd": cwd })
                    .to_string();
            let reply = match block_on(async {
                let promise = self.cb.load_plugin.call_async(request).await?;
                promise.await
            }) {
                Ok(r) => r,
                Err(e) => {
                    errors.push(format!("loading plugin `{spec}`: {}", js_err(e)));
                    continue;
                }
            };
            let plugin: LoadedPlugin = match serde_json::from_str(&reply) {
                Ok(p) => p,
                Err(e) => {
                    errors.push(format!("plugin `{spec}` returned invalid metadata: {e}"));
                    continue;
                }
            };
            let mut glob_errs = vec![];
            if let Err(e) = oxcruise_rules::validate_entry_globs(&plugin.entries) {
                glob_errs.push(format!("plugin `{spec}`: invalid `entries` glob: {e}"));
            }
            if let Err(e) = oxcruise_rules::validate_entry_globs(&plugin.dev_entries) {
                glob_errs.push(format!("plugin `{spec}`: invalid `devEntries` glob: {e}"));
            }
            if !glob_errs.is_empty() {
                errors.extend(glob_errs);
                continue;
            }
            self.plugins.lock().expect("poisoned").push(plugin);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }

    fn entries(&self) -> Vec<String> {
        let plugins = self.plugins.lock().expect("poisoned");
        plugins
            .iter()
            .flat_map(|p| p.entries.iter().cloned())
            .collect()
    }

    fn dev_entries(&self) -> Vec<String> {
        let plugins = self.plugins.lock().expect("poisoned");
        plugins
            .iter()
            .flat_map(|p| p.dev_entries.iter().cloned())
            .collect()
    }

    fn needs_symbols(&self) -> bool {
        self.plugins
            .lock()
            .expect("poisoned")
            .iter()
            .any(|p| p.symbols)
    }

    fn rule_exists(&self, name: &str) -> bool {
        self.plugins
            .lock()
            .expect("poisoned")
            .iter()
            .any(|p| p.rules.iter().any(|r| is_qualified(name, &p.name, r)))
    }

    fn custom_jsdoc_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = self
            .plugins
            .lock()
            .expect("poisoned")
            .iter()
            .flat_map(|p| p.jsdoc_tags.iter().cloned())
            .collect();
        tags.sort();
        tags.dedup();
        tags
    }

    fn rule_fix_kind(&self, name: &str) -> Option<oxcruise_core::FixKind> {
        let plugins = self.plugins.lock().expect("poisoned");
        for p in plugins.iter() {
            if let Some(local) = name
                .strip_prefix(&p.name)
                .and_then(|rest| rest.strip_prefix('/'))
                && let Some(&kind) = p.rule_fix_kinds.get(local)
            {
                return Some(kind);
            }
        }
        None
    }

    fn rule_docs(&self, name: &str) -> Option<String> {
        let plugins = self.plugins.lock().expect("poisoned");
        for p in plugins.iter() {
            if let Some(local) = name
                .strip_prefix(&p.name)
                .and_then(|rest| rest.strip_prefix('/'))
                && let Some(docs) = p.rule_docs.get(local)
            {
                return Some(docs.clone());
            }
        }
        None
    }

    fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *self.warnings.lock().expect("poisoned"))
    }

    fn swap_retain_encoded(&self, retain: bool) -> bool {
        self.keep_encoded.swap(retain, Ordering::Relaxed)
    }

    fn swap_secondary_run(&self, secondary: bool) -> bool {
        self.secondary_run.swap(secondary, Ordering::Relaxed)
    }

    fn run(
        &self,
        graph: &Graph,
        workspace: &[WorkspacePackage],
        rules: &[ExternalRuleSpec],
        usage: Option<&ExportUsage>,
        analyses: &AnalysisCache,
    ) -> Result<Vec<ExternalViolation>, String> {
        let cwd = self.cwd.lock().expect("poisoned").clone();
        let bytes =
            graph_buffer::encode_with_cwd(graph, workspace, usage, analyses, cwd.as_deref());
        let shape = (graph.module_count(), graph.edge_count());
        let retain_graph = !self.secondary_run.load(Ordering::Relaxed);
        if retain_graph && self.keep_encoded.load(Ordering::Relaxed) {
            *self.encoded.lock().expect("poisoned") = Some((shape, bytes.clone()));
        }
        let buffer = Buffer::from(bytes);
        let specs: Vec<_> = rules
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id.0,
                    "name": r.name,
                    "level": r.level.as_str(),
                    "options": r.options,
                })
            })
            .collect();
        let reply = block_on(async {
            let promise = self
                .cb
                .run_rules
                .call_async(RunRulesRequest {
                    graph: buffer,
                    rules: serde_json::Value::Array(specs).to_string(),
                    retain_graph,
                })
                .await?;
            promise.await
        })
        .map_err(js_err)?;
        let (violations, warnings) = parse_run_output(&reply, rules, graph)?;
        if !warnings.is_empty() {
            self.warnings.lock().expect("poisoned").extend(warnings);
        }
        Ok(violations)
    }
}

/// Is `name` the plugin's `plugin/item`?
fn is_qualified(name: &str, plugin: &str, item: &str) -> bool {
    name.strip_prefix(plugin)
        .and_then(|rest| rest.strip_prefix('/'))
        == Some(item)
}

#[derive(Deserialize)]
struct RawLoc {
    line: u32,
    col: u32,
}

#[derive(Deserialize)]
struct RawHop {
    module: u32,
    edge: Option<u32>,
}

#[derive(Deserialize)]
struct RawEdit {
    start: u32,
    end: u32,
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFix {
    file: Option<String>,
    #[serde(default)]
    edits: Vec<RawEdit>,
    #[serde(default)]
    delete_file: bool,
    #[serde(default)]
    kind: Option<oxcruise_core::FixKind>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawViolation {
    id: u32,
    module: Option<u32>,
    /// With `module`: the index of the export in the module's exports.
    export: Option<u32>,
    edge: Option<u32>,
    file: Option<String>,
    path_target: Option<String>,
    message: String,
    detail: Option<String>,
    loc: Option<RawLoc>,
    hops: Option<Vec<RawHop>>,
    fix: Option<RawFix>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawRunOutput {
    WithWarnings {
        #[serde(default)]
        violations: Vec<RawViolation>,
        #[serde(default)]
        warnings: Vec<String>,
    },
    List(Vec<RawViolation>),
}

/// `null`, `[{ ... }]`, or `{ violations: [...], warnings: [...] }`.
fn parse_run_output(
    reply: &str,
    rules: &[ExternalRuleSpec],
    graph: &Graph,
) -> Result<(Vec<ExternalViolation>, Vec<String>), String> {
    let parsed: Option<RawRunOutput> = serde_json::from_str(reply)
        .map_err(|e| format!("plugin host returned invalid violations: {e}"))?;
    let (raw, warnings) = match parsed {
        None => (vec![], vec![]),
        Some(RawRunOutput::List(v)) => (v, vec![]),
        Some(RawRunOutput::WithWarnings {
            violations,
            warnings,
        }) => (violations, warnings),
    };
    let mut out = vec![];
    for v in raw {
        if !rules.iter().any(|r| r.id.0 == v.id) {
            return Err(format!(
                "plugin host reported a violation for unknown rule id {}",
                v.id
            ));
        }
        let target = match (v.module, v.export, v.edge, v.file, v.path_target) {
            (Some(m), None, None, None, None) if (m as usize) < graph.module_count() => {
                ExternalTarget::Module(ModuleId(m))
            }
            (Some(m), Some(x), None, None, None)
                if (m as usize) < graph.module_count()
                    && (x as usize) < graph.module(ModuleId(m)).exports.len() =>
            {
                ExternalTarget::Export(ModuleId(m), x)
            }
            (None, None, Some(e), None, None) if (e as usize) < graph.edge_count() => {
                ExternalTarget::Edge(EdgeId(e))
            }
            (None, None, None, Some(f), None) => ExternalTarget::File(f),
            (None, None, None, None, Some(p)) => ExternalTarget::Path(p),
            _ => {
                return Err(
                    "plugin violation must name exactly one existing module, export, dependency, file or path"
                        .into(),
                );
            }
        };
        let default_file = match &target {
            ExternalTarget::Module(m) | ExternalTarget::Export(m, _) => {
                Some(graph.module(*m).path.clone())
            }
            ExternalTarget::Edge(e) => Some(graph.module(graph.edge(*e).from).path.clone()),
            ExternalTarget::File(f) | ExternalTarget::Path(f) => Some(f.clone()),
        };
        let fix = match v.fix {
            Some(rf) => {
                if rf.delete_file {
                    if !rf.edits.is_empty() {
                        return Err(
                            "plugin fix cannot combine `deleteFile: true` with `edits`".into()
                        );
                    }
                    if rf.kind == Some(oxcruise_core::FixKind::Safe) {
                        return Err(
                            "plugin fix with `deleteFile: true` must not set `kind: \"safe\"`"
                                .into(),
                        );
                    }
                } else {
                    if rf.edits.is_empty() {
                        return Err(
                            "plugin fix must contain at least one edit or set `deleteFile: true`"
                                .into(),
                        );
                    }
                    if let Some(bad) = rf.edits.iter().find(|e| e.start > e.end) {
                        return Err(format!(
                            "plugin fix edit has start offset {} greater than end offset {}",
                            bad.start, bad.end
                        ));
                    }
                }
                match rf.file.or(default_file) {
                    Some(file) if rf.delete_file => Some(Fix::delete_file(file)),
                    Some(file) => Some(Fix {
                        file,
                        edits: rf
                            .edits
                            .into_iter()
                            .map(|e| (e.start, e.end, e.text))
                            .collect(),
                        delete_file: false,
                        kind: rf.kind.unwrap_or(oxcruise_core::FixKind::Safe),
                    }),
                    None => None,
                }
            }
            None => None,
        };
        let path = v
            .hops
            .unwrap_or_default()
            .into_iter()
            .filter(|h| (h.module as usize) < graph.module_count())
            .map(|h| CycleStep {
                module: ModuleId(h.module),
                edge: h
                    .edge
                    .filter(|&e| (e as usize) < graph.edge_count())
                    .map(EdgeId),
            })
            .collect();
        out.push(ExternalViolation {
            rule: ExternalRuleId(v.id),
            target,
            message: v.message,
            detail: v.detail,
            loc: v.loc.map(|l| Loc {
                line: l.line,
                col: l.col,
            }),
            path,
            fix,
        });
    }
    Ok((out, warnings))
}

impl ExternalReporters for Host {
    fn reporter_exists(&self, name: &str) -> bool {
        self.plugins
            .lock()
            .expect("poisoned")
            .iter()
            .any(|p| p.reporters.iter().any(|r| is_qualified(name, &p.name, r)))
    }

    fn render(&self, name: &str, result_json: &str) -> Result<String, String> {
        if !self.reporter_exists(name) {
            return Err(format!(
                "no loaded plugin provides the reporter `{name}`; is its plugin listed in `jsPlugins`?"
            ));
        }
        block_on(async {
            let promise = self
                .cb
                .render_report
                .call_async(RenderRequest {
                    name: name.to_string(),
                    result_json: result_json.to_string(),
                })
                .await?;
            promise.await
        })
        .map_err(js_err)
    }
}

/// Evaluates JS/TS configs inside the host Node process, so `import { defineConfig } from "oxcruise"`
/// and TS syntax work without spawning a second Node.
pub(crate) struct HostConfigLoader<'a>(pub(crate) &'a Host);

impl JsConfigLoader for HostConfigLoader<'_> {
    fn load(&self, path: &Path) -> Result<serde_json::Value, ConfigError> {
        let reply = block_on(async {
            let promise = self
                .0
                .cb
                .load_js_config
                .call_async(path.to_string_lossy().into_owned())
                .await?;
            promise.await
        })
        .map_err(|e| ConfigError::Js {
            path: path.to_path_buf(),
            message: js_err(e),
        })?;
        serde_json::from_str(&reply).map_err(|e| ConfigError::Js {
            path: path.to_path_buf(),
            message: format!("config did not serialise to JSON: {e}"),
        })
    }
}
