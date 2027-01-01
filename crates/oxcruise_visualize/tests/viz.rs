#![expect(clippy::unwrap_used)]

use std::path::PathBuf;

use oxcruise_config::OxcruiseConfig;
use oxcruise_graph::{CruiseOptions, cruise};
use oxcruise_report::{CruiseResult, GraphReport, Totals};
use oxcruise_rules::Engine;
use oxcruise_visualize::{
    VizContext, VizData, VizDiffInput, VizLayersInput, VizPackageChange, VizRemovedEdge,
    VizRemovedModule, data_script, render_html, write_html, write_html_from_graph,
};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/monorepo")
        .canonicalize()
        .unwrap()
}

fn result() -> CruiseResult {
    let root = fixture();
    let out = cruise(&CruiseOptions::new(&root, vec!["packages".into()])).unwrap();
    let config = OxcruiseConfig::default();
    let run = Engine::new(&config, None).unwrap().run(
        &out.graph,
        &root,
        &out.workspace,
        &out.manifests,
        None,
        false,
    );
    CruiseResult::build(
        &out.graph,
        &out.workspace,
        root,
        &run.violations,
        Totals::of(&run.violations, run.suppressed),
        run.warnings,
        None,
    )
}

fn data() -> VizData {
    VizData::build(&result(), &VizContext::default(), 0)
}

#[test]
fn the_monorepo_payload() {
    let mut data = data();
    data.root = "<root>".into();
    insta::assert_json_snapshot!(data);
}

#[test]
fn externals_live_under_one_folder() {
    let data = data();
    let external = data.dirs.name.iter().position(|n| n == "(external)");
    if let Some(external) = external {
        let external = external as u32;
        for (i, kind) in data.modules.kind.iter().enumerate() {
            if *kind != 0 {
                let mut dir = data.modules.dir[i];
                while data.dirs.parent[dir as usize] != 0 {
                    dir = data.dirs.parent[dir as usize];
                }
                assert_eq!(dir, external, "{}", data.modules.name[i]);
            }
        }
    }
    // columns agree
    let m = &data.modules;
    let n = m.dir.len();
    assert!(
        [m.name.len(), m.kind.len(), m.flags.len(), m.package.len()]
            .iter()
            .all(|&l| l == n)
    );
    assert_eq!(data.edges.from.len(), data.edges.to.len());
    assert_eq!(data.edges.from.len(), data.edges.line.len());
}

#[test]
fn v4_context_populates_entries_layers_diff_workspace_and_symbols() {
    let root = fixture();
    let mut opts = CruiseOptions::new(&root, vec!["packages".into()]);
    opts.extract.symbols = true;
    opts.manifests = true;
    let out = cruise(&opts).unwrap();
    let config = OxcruiseConfig::default();
    let run = Engine::new(&config, None).unwrap().run_for_visualize(
        &out.graph,
        &root,
        &out.workspace,
        &out.manifests,
        None,
        true,
    );
    let used = run
        .usage
        .as_ref()
        .map(|u| move |m, idx: usize| u.is_export_used(m, idx));
    let totals = Totals::of(&run.violations, run.suppressed);
    let warnings = vec!["sample warning".to_string()];
    let stale_baseline = vec!["stale-key".to_string()];
    let report = GraphReport {
        graph: &out.graph,
        workspace: &out.workspace,
        root: &root,
        violations: &run.violations,
        totals,
        warnings: &warnings,
        stale_baseline: &stale_baseline,
        scc_all: run.scc_all.as_ref(),
        metrics: run.metrics.as_deref(),
        symbols: used.as_ref().map(|f| f as &oxcruise_report::ExportUsed<'_>),
    };

    let n = out.graph.module_count();
    let first_local = out
        .graph
        .module_ids()
        .find(|&id| out.graph.module(id).kind == oxcruise_core::ModuleKind::Local)
        .unwrap();
    let diff_in = VizDiffInput {
        base_ref: "HEAD~1".into(),
        base_sha: "abc1234".into(),
        head_label: "working tree".into(),
        head_graph_module_count: n as u32,
        added_head_graph_ids: vec![first_local.0],
        modified_head_graph_ids: vec![],
        impacted_head_graph_ids: vec![],
        added_head_edge_ids: vec![],
        added_violation_indices: vec![],
        removed_modules: vec![VizRemovedModule {
            path: "packages/core/src/legacy.ts".into(),
            kind: oxcruise_core::ModuleKind::Local,
            package: Some("@fixture/core".into()),
            not_followed: false,
        }],
        removed_edges: vec![VizRemovedEdge {
            from: first_local.0,
            to: n as u32,
            kinds: oxcruise_core::DepKinds::IMPORT | oxcruise_core::DepKinds::LOCAL,
            line: 1,
        }],
        resolved_violations: vec![],
        package_changes: vec![VizPackageChange {
            name: "react".into(),
            kind: "external".into(),
            change: "minor".into(),
            from_version: Some("^18.2.0".into()),
            to_version: Some("^18.3.0".into()),
            required_by: vec![],
        }],
    };
    let ctx = VizContext {
        graph: Some(&out.graph),
        workspace: out
            .workspace
            .iter()
            .map(|p| (p.name.clone(), p.rel_dir.clone()))
            .collect(),
        raw_violations: &run.violations,
        is_entry: run.entries.as_ref().map(|e| &e.declared),
        is_dev_entry: run.entries.as_ref().map(|e| &e.dev_declared),
        layers: Some(VizLayersInput {
            names: vec!["pkg".into()],
            allow: vec![Some(vec![])],
            default_allow: true,
            module_layer: vec![0; n],
        }),
        diff: Some(&diff_in),
        production: true,
    };

    let v1 = VizData::build_from_graph(&report, &ctx, 0);
    let v2 = VizData::build_from_graph(&report, &ctx, 0);
    assert_eq!(v1, v2, "VizData v4 must be deterministic");
    assert_eq!(v1.version, 4);
    assert!(v1.symbols);
    assert!(v1.production);
    assert_eq!(v1.warnings, vec!["sample warning"]);
    assert_eq!(v1.stale_baseline, vec!["stale-key"]);
    assert!(!v1.workspace_packages.is_empty());
    assert!(v1.layers.is_some());
    assert_eq!(
        v1.layers.as_ref().unwrap().module_layer.len(),
        v1.modules.name.len()
    );
    let diff = v1.diff.as_ref().unwrap();
    assert_eq!(diff.base_ref, "HEAD~1");
    assert_eq!(diff.base_sha, "abc1234");
    assert_eq!(diff.added_modules, 1);
    assert_eq!(diff.removed_modules, 1);
    assert_eq!(diff.removed_edges, 1);
    assert_eq!(diff.package_changes.len(), 1);
    assert_eq!(diff.removed_mod_start as usize, v1.modules.name.len() - 1);
    assert_eq!(diff.removed_edge_start as usize, v1.edges.from.len() - 1);
    // Edge names aligned with edges when symbols=true (including ghost edges)
    assert_eq!(v1.edges.names.len(), v1.edges.from.len());
    assert_eq!(v1.exports.len(), v1.modules.name.len());

    let dir = tempfile::tempdir().unwrap();
    let out_file = dir.path().join("nested/report.html");
    write_html_from_graph(&out_file, &report, &ctx).unwrap();
    let html = std::fs::read_to_string(&out_file).unwrap();
    assert!(html.contains("<style>"));
    assert!(html.contains("globalThis.OXCRUISE_DATA = JSON.parse('"));
    assert!(!html.contains("src=\"app.js\""));
    assert!(!html.contains("href=\"app.css\""));
}

#[test]
fn data_js_is_a_parseable_string() {
    let mut data = data();
    data.root = "it's a \\ </script> \u{2028} root".into();
    let js = data_script(&data);
    let prefix = "globalThis.OXCRUISE_DATA = JSON.parse('";
    assert!(js.starts_with(prefix), "{js}");
    assert!(!js.contains("</script"));
    assert!(!js.contains('\u{2028}'));
    // undo the JS string escapes and read it back
    let body = js[prefix.len()..].trim_end().strip_suffix("');").unwrap();
    let unescaped = body
        .replace("\\u2028", "\u{2028}")
        .replace("\\u003c", "<")
        .replace("\\'", "'")
        .replace("\\\\", "\\");
    let back: serde_json::Value = serde_json::from_str(&unescaped).unwrap();
    assert_eq!(back["root"], data.root.as_str());
    assert_eq!(back["version"], 4);
}

#[test]
fn write_html_writes_single_self_contained_file() {
    let dir = tempfile::tempdir().unwrap();
    let out_file = dir.path().join("sub/oxcruise-report.html");
    let d = data();
    write_html(&out_file, &d).unwrap();
    let written = std::fs::read_to_string(&out_file).unwrap();
    assert_eq!(written, render_html(&d));
    assert!(written.starts_with("<!doctype html>"));
    assert!(written.contains("globalThis.OXCRUISE_DATA = JSON.parse('"));
    assert!(!written.contains("src=\"data.js\""));
}

#[test]
fn build_from_graph_keeps_exports_empty_when_has_symbols_is_false() {
    let graph = oxcruise_core::Graph::build(
        vec![oxcruise_core::Module::new(
            "src/isolated.ts",
            oxcruise_core::ModuleKind::Local,
        )],
        vec![],
    );
    let used = |_: oxcruise_core::ModuleId, _: usize| false;
    let report = GraphReport {
        graph: &graph,
        workspace: &[],
        root: std::path::Path::new("."),
        violations: &[],
        totals: Totals::of(&[], 0),
        warnings: &[],
        stale_baseline: &[],
        scc_all: None,
        metrics: None,
        symbols: Some(&used),
    };
    let v = VizData::build_from_graph(&report, &VizContext::default(), 0);
    assert!(!v.symbols);
    assert!(v.exports.is_empty());
}
