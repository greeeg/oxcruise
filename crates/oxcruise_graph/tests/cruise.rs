use std::path::PathBuf;

use oxcruise_core::{DepKinds, FolderId, Graph, ModuleKind};
use oxcruise_graph::{CruiseOptions, PathMatcher, cruise};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/monorepo")
        .canonicalize()
        .unwrap()
}

fn opts() -> CruiseOptions {
    CruiseOptions::new(fixture(), vec!["packages".into()])
}

fn edge_to(g: &Graph, from: &str, spec: &str) -> oxcruise_core::Edge {
    let f = g.find(from).unwrap_or_else(|| panic!("no module {from}"));
    g.out_edges(f)
        .iter()
        .find(|e| e.specifier == spec)
        .unwrap_or_else(|| panic!("no edge {spec}"))
        .clone()
}

#[test]
fn discovers_the_fixture_monorepo() {
    let out = cruise(&opts()).unwrap();
    let g = &out.graph;
    let index = "packages/app/src/index.ts";

    // every source module is found, and only through the entry walk or imports
    for m in [
        index,
        "packages/app/src/util.ts",
        "packages/app/src/helpers.ts",
        "packages/app/src/orphan.ts",
        "packages/app/src/internal/secret.ts",
        "packages/lib/src/index.ts",
        "packages/lib/src/inner.ts",
        "packages/app/src/cjs-thing.js",
    ] {
        assert!(g.find(m).is_some(), "missing {m}");
    }

    let kinds = |spec: &str| edge_to(g, index, spec).kinds;
    assert!(kinds("./util").contains(DepKinds::LOCAL | DepKinds::IMPORT));
    assert!(kinds("@app/helpers").contains(DepKinds::ALIASED_TSCONFIG_PATHS));
    assert!(kinds("vitest").contains(DepKinds::NPM_DEV));
    assert!(kinds("react").contains(DepKinds::NPM_PEER));
    assert!(kinds("node:fs").contains(DepKinds::CORE));
    assert!(kinds("./cjs-thing").contains(DepKinds::REQUIRE));
    assert!(kinds("./lazy").contains(DepKinds::DYNAMIC_IMPORT));
    assert!(kinds("./missing").contains(DepKinds::UNKNOWN));
    assert!(kinds("@acme/lib").contains(DepKinds::ALIASED_WORKSPACE));

    // package files
    let lodash = g
        .modules()
        .iter()
        .find(|m| m.path.contains("node_modules/lodash"))
        .unwrap();
    assert_eq!(lodash.kind, ModuleKind::Package);
    let missing = g.find("./missing").unwrap();
    assert_eq!(g.module(missing).kind, ModuleKind::Unresolved);
    assert_eq!(g.module(g.find("fs").unwrap()).kind, ModuleKind::Builtin);

    // type-only edge keeps its flag, with a line and column
    let helpers = "packages/app/src/helpers.ts";
    let e = edge_to(g, helpers, "./util");
    assert!(e.is_type_only());
    assert_eq!((e.loc.unwrap().line, e.loc.unwrap().col), (1, 27));

    // workspace packages are attached
    let pkg = g.module(g.find(index).unwrap()).package.unwrap();
    assert_eq!(out.workspace[pkg as usize].name, "@acme/app");

    // file-level and edge-level suppression carry through
    let sup = edge_to(g, "packages/app/src/suppressed.ts", "./nope");
    assert_eq!(sup.suppressed, vec!["unresolved-dependencies"]);
    assert!(
        edge_to(g, "packages/app/src/suppressed.ts", "./also-nope")
            .suppressed
            .is_empty()
    );
}

#[test]
fn ignore_and_do_not_follow() {
    let mut o = opts();
    o.ignore = PathMatcher::new(&["packages/app/src/internal"]).unwrap();
    let g = cruise(&o).unwrap().graph;
    assert!(g.find("packages/app/src/internal/secret.ts").is_none());

    // do-not-follow keeps the module but not its dependencies
    let mut o = CruiseOptions::new(fixture(), vec!["packages/app/src/index.ts".into()]);
    o.do_not_follow = PathMatcher::new(&["packages/lib/**"]).unwrap();
    let g = cruise(&o).unwrap().graph;
    let lib = g.find("packages/lib/src/index.ts").unwrap();
    assert!(g.module(lib).not_followed);
    assert_eq!(g.out_degree(lib), 0);
    assert!(g.find("packages/lib/src/inner.ts").is_none());

    // ... also when the module is itself an entry
    let mut o = opts();
    o.do_not_follow = PathMatcher::new(&["packages/app/src/util.ts"]).unwrap();
    let g = cruise(&o).unwrap().graph;
    let util = g.find("packages/app/src/util.ts").unwrap();
    assert!(g.module(util).not_followed);
    assert_eq!(g.out_degree(util), 0);
}

#[test]
fn max_depth_uses_the_shortest_path() {
    // index -> cycle-a (depth 1) -> cycle-b (depth 2)
    let mut o = CruiseOptions::new(fixture(), vec!["packages/app/src/index.ts".into()]);
    o.max_depth = Some(1);
    let g = cruise(&o).unwrap().graph;
    let a = g.find("packages/app/src/cycle-a.ts").unwrap();
    assert_eq!(g.out_degree(a), 0, "depth-1 modules are leaves");
    assert!(
        g.find("packages/app/src/cycle-b.ts").is_none(),
        "depth 2 must be cut"
    );

    o.max_depth = Some(2);
    let g = cruise(&o).unwrap().graph;
    assert!(g.find("packages/app/src/cycle-b.ts").is_some());
}

#[test]
fn deterministic_across_thread_counts() {
    let run = |threads| {
        let mut o = opts();
        o.threads = Some(threads);
        cruise(&o).unwrap().graph
    };
    let one = run(1);
    for n in [2, 8] {
        for _ in 0..5 {
            let many = run(n);
            assert_eq!(
                one.modules(),
                many.modules(),
                "modules differ with {n} threads"
            );
            assert_eq!(one.edges(), many.edges(), "edges differ with {n} threads");
        }
    }
}

#[test]
fn glob_entries_and_missing_entry() {
    let o = CruiseOptions::new(fixture(), vec!["packages/*/src/index.ts".into()]);
    let g = cruise(&o).unwrap().graph;
    assert!(g.find("packages/lib/src/index.ts").is_some());
    assert!(cruise(&CruiseOptions::new(fixture(), vec!["nope".into()])).is_err());
}

/// A package with one dependency, `host`, whose installed manifest has the peer `peer`.
fn peers_project() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let write = |p: &str, text: &str| {
        let path = d.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "package.json",
        r#"{ "name": "p", "dependencies": { "host": "1.0.0" } }"#,
    );
    write("src/index.ts", "export const a = 1;\n");
    write(
        "node_modules/host/package.json",
        r#"{ "name": "host", "peerDependencies": { "peer": "*" } }"#,
    );
    d
}

#[test]
fn peers_of_declared_packages_are_read_only_on_request() {
    let d = peers_project();
    let mut o = CruiseOptions::new(d.path(), vec!["src".into()]);
    o.manifests = true;
    let without = cruise(&o).unwrap();
    assert_eq!(without.manifests.len(), 1);
    assert!(without.manifests[0].deps[0].peers.is_empty());

    o.manifest_peers = true;
    let with = cruise(&o).unwrap();
    assert_eq!(with.manifests[0].deps[0].peers, ["peer"]);
}

#[test]
fn a_reexport_reads_from_the_es_resolution_of_its_specifier() {
    let d = tempfile::tempdir().unwrap();
    let write = |p: &str, text: &str| {
        let path = d.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "node_modules/dual/package.json",
        r#"{ "name": "dual", "exports": { "import": "./esm.js", "require": "./cjs.js" } }"#,
    );
    write("node_modules/dual/esm.js", "export const a = 1;\n");
    write("node_modules/dual/cjs.js", "exports.a = 1;\n");
    // the `require` comes first, and resolves to another file than the `export … from`
    write(
        "src/index.ts",
        "const legacy = require(\"dual\");\nexport { a } from \"dual\";\n",
    );
    // the resolver follows symlinks (macOS temp dirs live under the `/var` link), so the root must too
    let mut o = CruiseOptions::new(d.path().canonicalize().unwrap(), vec!["src".into()]);
    o.extract.symbols = true;
    let out = cruise(&o).unwrap();
    let g = &out.graph;
    let index = g.module(g.find("src/index.ts").unwrap());
    let from = index.exports[0].from.expect("a re-export has a source");
    assert_eq!(g.module(from).path, "node_modules/dual/esm.js");
}

#[test]
fn the_file_tree_has_every_file_below_the_entry_folders_and_only_when_asked() {
    assert!(cruise(&opts()).unwrap().file_tree.is_none());

    let mut o = opts();
    o.file_tree = true;
    let tree = cruise(&o).unwrap().file_tree.expect("asked for the tree");
    // files that are not modules are there too, and node_modules never is
    assert!(tree.has_file("packages/app/package.json"));
    assert!(tree.has_file("packages/app/src/index.ts"));
    assert!(!tree.files().iter().any(|f| f.contains("node_modules")));
    // the entry folder is `packages`: the root above it is listed, so its own files are there
    assert!(tree.has_file("package.json"));
    assert!(tree.is_listed(FolderId::ROOT));
    let app = tree.folder_id("packages/app/src").unwrap();
    assert!(
        tree.child_files(app)
            .iter()
            .any(|&i| tree.file(i) == "packages/app/src/index.ts")
    );
}

#[test]
fn the_folders_above_the_entries_are_listed_one_level_deep() {
    let d = tempfile::tempdir().unwrap();
    for (p, text) in [
        ("package.json", "{}"),
        ("README.md", ""),
        ("src/a/index.ts", ""),
        ("scripts/run.ts", ""),
        ("scripts/deep/x.ts", ""),
        ("lib/x.ts", ""),
        ("docs/guide/a.md", ""),
    ] {
        let path = d.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let mut o = CruiseOptions::new(d.path().canonicalize().unwrap(), vec!["src".into()]);
    o.file_tree = true;
    let tree = cruise(&o).unwrap().file_tree.unwrap();
    // the root is listed: its files are there, and its folders are known but not listed
    assert!(tree.has_file("package.json") && tree.has_file("README.md"));
    assert!(tree.is_listed(FolderId::ROOT));
    for unlisted in ["lib", "docs", "scripts"] {
        let id = tree
            .folder_id(unlisted)
            .unwrap_or_else(|| panic!("{unlisted}"));
        assert!(!tree.is_listed(id), "{unlisted}");
        assert!(tree.child_files(id).is_empty() && tree.child_folders(id).is_empty());
    }
    assert!(tree.folder_id("docs/guide").is_none());
    assert!(tree.is_listed(tree.folder_id("src/a").unwrap()));

    // an entry file lists its folder, and the folders in it are unlisted
    o.entries = vec!["src".into(), "scripts/run.ts".into()];
    let tree = cruise(&o).unwrap().file_tree.unwrap();
    let scripts = tree.folder_id("scripts").unwrap();
    assert!(tree.is_listed(scripts) && tree.has_file("scripts/run.ts"));
    assert!(!tree.is_listed(tree.folder_id("scripts/deep").unwrap()));
    assert!(!tree.has_file("scripts/deep/x.ts"));
}

#[test]
fn the_file_tree_walks_the_root_when_no_entry_is_a_folder() {
    let mut o = CruiseOptions::new(fixture(), vec!["packages/app/src/index.ts".into()]);
    o.file_tree = true;
    let out = cruise(&o).unwrap();
    let tree = out.file_tree.unwrap();
    assert!(
        tree.has_file("packages/lib/package.json"),
        "the whole root is walked"
    );
    // the graph still starts from the entry only
    assert!(out.graph.find("packages/app/src/orphan.ts").is_none());
}

#[test]
fn the_file_tree_respects_ignore_and_is_the_same_at_any_thread_count() {
    let run = |threads| {
        let mut o = opts();
        o.file_tree = true;
        o.threads = Some(threads);
        o.ignore = PathMatcher::new(&["**/internal/**"]).unwrap();
        cruise(&o).unwrap().file_tree.unwrap()
    };
    let one = run(1);
    assert!(!one.files().iter().any(|f| f.contains("/internal/")));
    for n in [2, 8] {
        assert_eq!(one, run(n), "{n} threads");
    }
}

#[test]
fn discovers_mdx_entries_resolves_extensionless_mdx_and_is_deterministic() {
    let d = tempfile::tempdir().unwrap();
    let files = [
        ("package.json", r#"{"name": "mdx-app"}"#),
        (
            "src/components/FeatureTable.tsx",
            "export function FeatureTable() { return null; }\n",
        ),
        (
            "docs/articles/shared/note.mdx",
            "export const Note = () => null\n\nA shared note.\n",
        ),
        (
            "docs/articles/intro/article.mdx",
            "---\ntitle: Intro\n---\n\nimport { FeatureTable } from '../../../src/components/FeatureTable'\nimport { Note } from '../shared/note'\nexport const meta = { title: 'Intro' }\n# Intro\n\n<FeatureTable />\n<Note />\n\n```ts\nimport { fake } from './does-not-exist'\n```\n",
        ),
    ];
    for (p, c) in files {
        let path = d.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, c).unwrap();
    }
    let root = d.path().canonicalize().unwrap();
    let run = |threads| {
        let mut o = CruiseOptions::new(root.clone(), vec!["docs/articles/**/article.mdx".into()]);
        o.threads = Some(threads);
        o.extract.symbols = true;
        cruise(&o).unwrap().graph
    };

    let g = run(1);
    assert!(g.find("docs/articles/intro/article.mdx").is_some());
    assert!(g.find("docs/articles/shared/note.mdx").is_some());
    assert!(g.find("src/components/FeatureTable.tsx").is_some());
    assert!(g.find("./does-not-exist").is_none());

    for m in g.modules() {
        assert_eq!(m.parse_error, None, "parse error in {}", m.path);
    }

    let note_edge = edge_to(&g, "docs/articles/intro/article.mdx", "../shared/note");
    assert_eq!(g.module(note_edge.to).path, "docs/articles/shared/note.mdx");

    let serialize = |graph: &Graph| -> Vec<(String, Vec<(String, String)>)> {
        graph
            .modules()
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let id = oxcruise_core::ModuleId(i as u32);
                let out = graph
                    .out_edges(id)
                    .iter()
                    .map(|e| (e.specifier.clone(), graph.module(e.to).path.clone()))
                    .collect();
                (m.path.clone(), out)
            })
            .collect()
    };
    let expected = serialize(&g);
    for n in [2, 8] {
        assert_eq!(expected, serialize(&run(n)), "{n} threads");
    }
}

#[test]
fn parent_gitignore_is_honoured_when_walking_subdirectory() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join(".gitignore"), "ignored.ts\ngenerated/\n").unwrap();
    std::fs::create_dir_all(root.join("apps/web/src/generated")).unwrap();
    std::fs::write(root.join("apps/web/src/index.ts"), "export const ok = 1;\n").unwrap();
    std::fs::write(
        root.join("apps/web/src/ignored.ts"),
        "export const no = 1;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("apps/web/src/generated/out.ts"),
        "export const no = 2;\n",
    )
    .unwrap();

    // Walking subdirectory entry from repo root
    let o1 = CruiseOptions::new(root.clone(), vec!["apps/web/src".into()]);
    let g1 = cruise(&o1).unwrap().graph;
    assert!(g1.find("apps/web/src/index.ts").is_some());
    assert!(g1.find("apps/web/src/ignored.ts").is_none());
    assert!(g1.find("apps/web/src/generated/out.ts").is_none());

    // Running with root = apps/web (like --cwd apps/web)
    let o2 = CruiseOptions::new(root.join("apps/web"), vec!["src".into()]);
    let g2 = cruise(&o2).unwrap().graph;
    assert!(g2.find("src/index.ts").is_some());
    assert!(g2.find("src/ignored.ts").is_none());
    assert!(g2.find("src/generated/out.ts").is_none());
}

#[test]
fn non_source_local_assets_are_not_parsed_and_include_only_filters_graph() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    std::fs::write(
        root.join("src/index.ts"),
        "import './logo.webp';\nimport './style.css';\nimport '../other/a';\n",
    )
    .unwrap();
    // Invalid UTF-8 bytes in a binary asset: must never be read/parsed as source.
    std::fs::write(root.join("src/logo.webp"), [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
    std::fs::write(root.join("src/style.css"), "body { color: red; }\n").unwrap();
    std::fs::write(root.join("other/a.ts"), "export const a = 1;\n").unwrap();

    let o = CruiseOptions::new(root.clone(), vec!["src".into()]);
    let g = cruise(&o).unwrap().graph;
    let webp = g.module(g.find("src/logo.webp").unwrap());
    assert!(webp.not_followed);
    assert_eq!(webp.parse_error, None);
    let css = g.module(g.find("src/style.css").unwrap());
    assert!(css.not_followed);
    assert_eq!(css.parse_error, None);
    assert!(g.find("other/a.ts").is_some());

    // include_only keeps only matching modules (both walked and followed).
    let mut o_inc = CruiseOptions::new(root, vec![".".into()]);
    o_inc.include_only = oxcruise_graph::PathMatcher::new(&["src/**"]).unwrap();
    let g_inc = cruise(&o_inc).unwrap().graph;
    assert!(g_inc.find("src/index.ts").is_some());
    assert!(g_inc.find("src/logo.webp").is_some());
    assert!(g_inc.find("other/a.ts").is_none());
}
