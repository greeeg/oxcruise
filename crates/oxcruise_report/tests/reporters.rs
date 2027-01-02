#![expect(clippy::unwrap_used)]

use std::path::PathBuf;

use oxcruise_config::OxcruiseConfig;
use oxcruise_graph::{CruiseOptions, cruise};
use oxcruise_report::{
    CruiseResult, ExternalReporters, OutputFormat, ReporterOptions, Totals, render,
};
use oxcruise_rules::{Engine, builtin_rules};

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

fn rendered(format: &str, opts: &ReporterOptions) -> String {
    let mut buf = vec![];
    render(&format.parse().unwrap(), &result(), opts, None, &mut buf).unwrap();
    String::from_utf8(buf).unwrap()
}

fn plain() -> ReporterOptions {
    ReporterOptions::default()
}

#[test]
fn long_adds_rule_docs() {
    let docs = builtin_rules()
        .into_iter()
        .map(|r| (r.name.to_string(), r.docs.to_string()))
        .collect();
    let out = rendered(
        "long",
        &ReporterOptions {
            rule_docs: docs,
            ..Default::default()
        },
    );
    assert!(out.contains("About `circular-dependencies`"), "{out}");
    assert!(
        out.contains("Reports dependencies that are part of a circular chain"),
        "{out}"
    );
    assert!(!rendered("default", &plain()).contains("About `"));
}

#[test]
fn color_only_when_asked() {
    assert!(!rendered("default", &plain()).contains('\x1b'));
    assert!(
        rendered(
            "default",
            &ReporterOptions {
                color: true,
                ..Default::default()
            }
        )
        .contains("\x1b[1;31m")
    );
}

#[test]
fn json() {
    insta::assert_snapshot!(rendered("json", &plain()));
}

#[test]
fn saved_json_renders_the_same_as_a_live_run() {
    let live = result();
    let saved: CruiseResult = serde_json::from_str(&serde_json::to_string(&live).unwrap()).unwrap();
    for f in ["text", "github"] {
        let fmt: OutputFormat = f.parse().unwrap();
        let (mut a, mut b) = (vec![], vec![]);
        render(&fmt, &live, &plain(), None, &mut a).unwrap();
        render(&fmt, &saved, &plain(), None, &mut b).unwrap();
        assert_eq!(
            String::from_utf8(a).unwrap(),
            String::from_utf8(b).unwrap(),
            "{f}"
        );
    }
}

struct Upper;
impl ExternalReporters for Upper {
    fn render(&self, name: &str, result_json: &str, _color: bool) -> Result<String, String> {
        let v: serde_json::Value = serde_json::from_str(result_json).map_err(|e| e.to_string())?;
        Ok(format!(
            "{name}: {} violations",
            v["violations"].as_array().unwrap().len()
        ))
    }
}

#[test]
fn external_reporters() {
    let mut buf = vec![];
    render(
        &"acme/count".parse().unwrap(),
        &result(),
        &plain(),
        Some(&Upper),
        &mut buf,
    )
    .unwrap();
    assert!(String::from_utf8(buf).unwrap().starts_with("acme/count: "));

    let err = render(
        &"acme/count".parse().unwrap(),
        &result(),
        &plain(),
        None,
        &mut vec![],
    )
    .unwrap_err();
    assert!(err.to_string().contains("npm package"), "{err}");
}

#[test]
fn owned_and_streamed_json_agree_on_metrics_and_non_ascii_end_col() {
    use oxcruise_core::{
        DepKinds, Edge, Graph, Loc, Module, ModuleId, ModuleKind, ModuleSystem, UsedNames,
        Violation, ViolationLevel,
    };
    use oxcruise_graph::analyses::module_metrics;
    use oxcruise_report::{GraphReport, render_graph};

    let mut local = Module::new("src/a.ts", ModuleKind::Local);
    local.package = None;
    let pkg = Module::new("node_modules/pkg/index.js", ModuleKind::Package);
    let edge = Edge {
        from: ModuleId(0),
        to: ModuleId(1),
        specifier: "./é".into(),
        kinds: DepKinds::IMPORT,
        module_system: ModuleSystem::Esm,
        loc: Some(Loc { line: 1, col: 8 }),
        suppressed: vec![],
        used: UsedNames::All,
    };
    let graph = Graph::build(vec![local, pkg], vec![edge]);
    let eid = oxcruise_core::EdgeId(0);
    let built_edge = graph.edge(eid);
    let metrics: Vec<_> = graph
        .module_ids()
        .map(|m| module_metrics(&graph, m))
        .collect();
    let v = Violation {
        rule: "no-pkg".into(),
        level: ViolationLevel::Error,
        from: built_edge.from,
        to: Some(built_edge.to),
        edge: Some(eid),
        message: "forbidden".into(),
        loc: Some(Loc { line: 1, col: 8 }),
        path: vec![],
        subject: oxcruise_core::Subject::Module,
        detail: None,
        fix: None,
    };
    let violations = [v];
    let totals = Totals::of(&violations, 0);
    let owned = CruiseResult::build_with_analyses(
        &graph,
        &[],
        PathBuf::from("."),
        &violations,
        totals,
        vec![],
        None,
        Some(&metrics),
        None,
    );
    // Non-ASCII specifier `./é` is 3 Unicode code points (+ 2 quotes = 5), so 8 + 5 = 13.
    assert_eq!(owned.violations[0].end_col, Some(13));
    assert!(owned.modules.iter().all(|m| m.metrics.is_some()));

    let report = GraphReport {
        graph: &graph,
        workspace: &[],
        root: std::path::Path::new("."),
        violations: &violations,
        totals,
        warnings: &[],
        stale_baseline: &[],
        scc_all: None,
        metrics: Some(&metrics),
        symbols: None,
    };
    let (mut owned_buf, mut streamed_buf) = (vec![], vec![]);
    render(&OutputFormat::Json, &owned, &plain(), None, &mut owned_buf).unwrap();
    render_graph(
        &OutputFormat::Json,
        &report,
        &plain(),
        None,
        &mut streamed_buf,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(owned_buf).unwrap(),
        String::from_utf8(streamed_buf).unwrap()
    );
}
