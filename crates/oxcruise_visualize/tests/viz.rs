use std::path::PathBuf;

use oxcruise_config::OxcruiseConfig;
use oxcruise_graph::{CruiseOptions, cruise};
use oxcruise_report::{CruiseResult, Totals};
use oxcruise_rules::Engine;
use oxcruise_visualize::{VizContext, VizData, VizLayersInput, data_script};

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
fn v3_context_populates_entries_layers_affected_workspace_and_symbols() {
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
        .map(|u| move |m, name: &str| u.is_used(m, name));
    let mut res = CruiseResult::build_with_scc(
        &out.graph,
        &out.workspace,
        root,
        &run.violations,
        Totals::of(&run.violations, run.suppressed),
        vec!["sample warning".into()],
        run.scc_all.as_ref(),
        used.as_ref().map(|f| f as &oxcruise_report::ExportUsed<'_>),
    )
    .with_stale_baseline(vec!["stale-key".into()]);
    res.warnings = vec!["sample warning".into()];

    let n = out.graph.module_count();
    let mut is_changed = vec![false; n];
    let mut is_affected = vec![false; n];
    if let Some(first_local) = out
        .graph
        .module_ids()
        .find(|&id| out.graph.module(id).kind == oxcruise_core::ModuleKind::Local)
    {
        is_changed[first_local.idx()] = true;
        is_affected[first_local.idx()] = true;
    }
    let ctx = VizContext {
        graph: Some(&out.graph),
        workspace: out
            .workspace
            .iter()
            .map(|p| (p.name.clone(), p.rel_dir.clone()))
            .collect(),
        raw_violations: &run.violations,
        is_entry: run
            .entries
            .as_ref()
            .map(|e| (0..n).map(|i| e.declared.contains(i)).collect())
            .unwrap_or_default(),
        is_dev_entry: run
            .entries
            .as_ref()
            .map(|e| (0..n).map(|i| e.dev_declared.contains(i)).collect())
            .unwrap_or_default(),
        is_changed,
        is_affected,
        affected_ref: Some("HEAD~1"),
        layers: Some(VizLayersInput {
            names: vec!["pkg".into()],
            allow: vec![Some(vec![])],
            default_allow: true,
            module_layer: vec![0; n],
        }),
        production: true,
    };

    let v1 = VizData::build(&res, &ctx, 0);
    let v2 = VizData::build(&res, &ctx, 0);
    assert_eq!(v1, v2, "VizData v3 must be deterministic");
    assert_eq!(v1.version, 3);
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
    let aff = v1.affected.as_ref().unwrap();
    assert_eq!(aff.git_ref.as_deref(), Some("HEAD~1"));
    assert_eq!(aff.changed, 1);
    assert_eq!(aff.affected, 1);
    // Edge names aligned with edges when symbols=true
    assert_eq!(v1.edges.names.len(), v1.edges.from.len());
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
        .replace("<\\/script", "</script")
        .replace("\\'", "'")
        .replace("\\\\", "\\");
    let back: serde_json::Value = serde_json::from_str(&unescaped).unwrap();
    assert_eq!(back["root"], data.root.as_str());
    assert_eq!(back["version"], 3);
}

#[test]
fn write_site_keeps_other_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("keep.txt"), "mine").unwrap();
    oxcruise_visualize::write_site(&dir.path().join("out"), &result()).unwrap();
    oxcruise_visualize::write_site(dir.path(), &result()).unwrap();
    for f in ["index.html", "app.js", "app.css", "data.js"] {
        assert!(dir.path().join(f).exists(), "{f}");
        assert!(dir.path().join("out").join(f).exists(), "out/{f}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
        "mine"
    );
}
