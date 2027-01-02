//! What `ExtractOptions::symbols` collects: exports with locations, and how imports are used.

use std::path::Path;

use oxc_allocator::Allocator;
use oxcruise_core::MemberKind;
use oxcruise_extract::{ExportFact, ExportKind, ExtractOptions, FileFacts, UsedRefs, extract};

fn facts(file: &str, source: &str) -> FileFacts {
    let opts = ExtractOptions {
        symbols: true,
        ..Default::default()
    };
    extract(Path::new(file), source, &opts, &Allocator::default())
}

fn export<'a>(f: &'a FileFacts, name: &str) -> &'a ExportFact {
    f.exports
        .iter()
        .find(|e| e.name == name)
        .unwrap_or_else(|| panic!("no export `{name}` in {:?}", f.exports))
}

fn refs(f: &FileFacts, local: &str) -> UsedRefs {
    f.imports
        .iter()
        .find(|i| i.local_name() == local)
        .unwrap_or_else(|| panic!("no import `{local}`"))
        .refs
        .clone()
}

fn members(list: &[&str]) -> UsedRefs {
    UsedRefs::Members(list.iter().map(std::string::ToString::to_string).collect())
}

#[test]
fn symbols_are_off_by_default() {
    let src = "import * as ns from './a'; export const x = ns.a;";
    let f = extract(
        Path::new("a.ts"),
        src,
        &ExtractOptions::default(),
        &Allocator::default(),
    );
    assert_eq!(f.exports[0].loc, None);
    assert_eq!(f.imports[0].refs, UsedRefs::Opaque);
}

#[test]
fn reexports_keep_the_name_they_read() {
    let f = facts(
        "a.ts",
        "export { a as b, c } from './x';\nexport * from './y';\nexport * as ns from './z';\nexport { default } from './d';\nexport { default as e } from './d';",
    );
    let b = export(&f, "b");
    assert_eq!(
        (b.kind, b.imported.as_deref()),
        (ExportKind::Reexport, Some("a"))
    );
    assert_eq!(export(&f, "c").imported.as_deref(), Some("c"));
    assert_eq!(export(&f, "default").imported.as_deref(), Some("default"));
    assert_eq!(export(&f, "e").imported.as_deref(), Some("default"));
    assert_eq!(export(&f, "*").kind, ExportKind::Star);
    assert_eq!(export(&f, "ns").kind, ExportKind::Namespace);
    assert_eq!(export(&f, "b").loc.unwrap().line, 1);
    assert_eq!(export(&f, "ns").loc.unwrap().line, 3);
}

#[test]
fn an_imported_binding_that_is_exported_is_a_reexport() {
    let f = facts(
        "a.ts",
        "import { a } from './x';\nimport d from './d';\nexport { a, d as e };\n",
    );
    let a = export(&f, "a");
    assert_eq!(
        (a.kind, a.from.as_deref(), a.imported.as_deref()),
        (ExportKind::Reexport, Some("./x"), Some("a"))
    );
    let e = export(&f, "e");
    assert_eq!(
        (e.from.as_deref(), e.imported.as_deref()),
        (Some("./d"), Some("default"))
    );
}

#[test]
fn member_reads_narrow_an_import() {
    let f = facts(
        "a.ts",
        "import * as ns from './x';\nimport { E } from './e';\nimport * as all from './y';\nimport * as unused from './z';\nconsole.log(ns.a, ns.b.c, E.X);\nuse(all);\ntype T = ns.Ty;",
    );
    assert_eq!(refs(&f, "ns"), members(&["Ty", "a", "b"]));
    assert_eq!(refs(&f, "E"), members(&["X"]));
    assert_eq!(refs(&f, "all"), UsedRefs::Opaque);
    assert_eq!(refs(&f, "unused"), members(&[]));
}

#[test]
fn any_other_use_makes_the_import_opaque() {
    let f = facts(
        "a.ts",
        "import * as ns from './x';\nimport { E } from './e';\nconst { a } = ns;\nconsole.log(E.X, Object.values(E));",
    );
    assert_eq!(refs(&f, "ns"), UsedRefs::Opaque);
    assert_eq!(refs(&f, "E"), UsedRefs::Opaque);
}

#[test]
fn a_reexported_namespace_import_is_opaque() {
    let f = facts("a.ts", "import * as ns from './x';\nexport { ns };");
    assert_eq!(refs(&f, "ns"), UsedRefs::Opaque);
}

#[test]
fn single_file_components_are_never_narrowed() {
    let f = facts(
        "c.vue",
        "<script setup lang=\"ts\">\nimport * as ns from './x';\nconst a = ns.a;\n</script>\n<template>{{ ns.b }}</template>",
    );
    assert_eq!(refs(&f, "ns"), UsedRefs::Opaque);
}

#[test]
fn exports_know_if_the_file_uses_them() {
    let f = facts(
        "a.ts",
        "export const used = 1;\nexport const alone = 2;\nexport function f() { return used; }\nexport { f as g };",
    );
    assert!(export(&f, "used").used_in_file);
    assert!(!export(&f, "alone").used_in_file);
    // a name in the export list is not a use
    assert!(!export(&f, "g").used_in_file);
}

#[test]
fn enum_and_namespace_members_are_listed() {
    let f = facts(
        "a.ts",
        "export enum E { A, B = 2, 'c-d' = 3 }\nenum Local { X }\nexport { Local };\nexport namespace N { export const a = 1; export function f() {} const hidden = 1; }\nexport declare const C: number;",
    );
    let members_of = |n: &str| -> Vec<(String, MemberKind)> {
        export(&f, n)
            .members
            .iter()
            .map(|m| (m.name.clone(), m.kind))
            .collect()
    };
    assert_eq!(
        members_of("E"),
        [
            ("A".to_string(), MemberKind::Enum),
            ("B".to_string(), MemberKind::Enum),
            ("c-d".to_string(), MemberKind::Enum),
        ]
    );
    assert_eq!(members_of("Local"), [("X".to_string(), MemberKind::Enum)]);
    assert_eq!(
        members_of("N"),
        [
            ("a".to_string(), MemberKind::Namespace),
            ("f".to_string(), MemberKind::Namespace),
        ]
    );
    assert!(members_of("C").is_empty());
    assert_eq!(export(&f, "E").members[1].loc.line, 1);
}

#[test]
fn merged_enum_and_namespace_keep_both_member_kinds() {
    let f = facts(
        "a.ts",
        "export enum Color { Red, Green }\nexport namespace Color { export function parse(s: string) { return s; } }",
    );
    let members: Vec<(&str, MemberKind)> = export(&f, "Color")
        .members
        .iter()
        .map(|m| (m.name.as_str(), m.kind))
        .collect();
    assert_eq!(
        members,
        [
            ("Red", MemberKind::Enum),
            ("Green", MemberKind::Enum),
            ("parse", MemberKind::Namespace),
        ]
    );
}

#[test]
fn exports_can_be_suppressed_one_by_one() {
    let f = facts(
        "a.ts",
        "// oxcruise-ignore-next-line unused-exports\nexport const a = 1;\nexport const b = 2; // oxcruise-ignore-line\nexport const c = 3;\nexport {\n  // oxcruise-ignore-next-line unused-exports -- why\n  d,\n  e,\n};\nconst d = 1, e = 2;",
    );
    assert_eq!(export(&f, "a").suppressed, ["unused-exports"]);
    assert_eq!(export(&f, "b").suppressed, ["*"]);
    assert!(export(&f, "c").suppressed.is_empty());
    assert_eq!(export(&f, "d").suppressed, ["unused-exports"]);
    assert!(export(&f, "e").suppressed.is_empty());
}

#[test]
fn one_binding_under_two_names_is_a_duplicate() {
    let f = facts(
        "a.ts",
        "const Foo = 1;\nexport default Foo;\nexport { Foo };\nexport { Foo as Bar };",
    );
    assert_eq!(export(&f, "default").duplicate_of, None);
    assert_eq!(export(&f, "Foo").duplicate_of.as_deref(), Some("default"));
    assert_eq!(export(&f, "Bar").duplicate_of.as_deref(), Some("Foo"));
}

#[test]
fn reexport_duplicates_are_tracked() {
    let f = facts("a.ts", "export { a, a as b } from './x';");
    assert_eq!(export(&f, "a").duplicate_of, None);
    assert_eq!(export(&f, "b").duplicate_of.as_deref(), Some("a"));

    let f = facts("a.ts", "export { default, default as Foo } from './x';");
    assert_eq!(export(&f, "default").duplicate_of, None);
    assert_eq!(export(&f, "Foo").duplicate_of.as_deref(), Some("default"));

    let f = facts(
        "a.ts",
        "export { default as Foo, default as Bar } from './x';",
    );
    assert_eq!(export(&f, "Foo").duplicate_of, None);
    assert_eq!(export(&f, "Bar").duplicate_of.as_deref(), Some("Foo"));

    let f = facts("a.ts", "import { a } from './x';\nexport { a, a as b };");
    assert_eq!(export(&f, "a").duplicate_of, None);
    assert_eq!(export(&f, "b").duplicate_of.as_deref(), Some("a"));
}

#[test]
fn value_and_type_merge_with_same_name_is_not_a_duplicate() {
    let f = facts("a.ts", "export const Foo = 1;\nexport type Foo = number;");
    assert!(f.exports.iter().all(|e| e.duplicate_of.is_none()));
}

#[test]
fn types_are_marked() {
    let f = facts(
        "a.ts",
        "export type T = 1;\nexport interface I {}\nexport const v = 1;",
    );
    assert!(export(&f, "T").is_type);
    assert!(export(&f, "I").is_type);
    assert!(!export(&f, "v").is_type);
}

/// Apply the fix of every export named in `names` to `src`.
fn fixed(src: &str, names: &[&str]) -> String {
    let f = facts("a.ts", src);
    let mut edits: Vec<(u32, u32)> = names.iter().filter_map(|n| export(&f, n).fix).collect();
    edits.sort();
    let mut out = src.to_string();
    for (s, e) in edits.into_iter().rev() {
        out.replace_range(s as usize..e as usize, "");
    }
    out
}

#[test]
fn removing_an_export_keeps_the_declaration() {
    assert_eq!(fixed("export const a = 1;\n", &["a"]), "const a = 1;\n");
    assert_eq!(
        fixed("export function f() {}\n", &["f"]),
        "function f() {}\n"
    );
    assert_eq!(fixed("export type T = 1;\n", &["T"]), "type T = 1;\n");
    assert_eq!(fixed("export enum E { A }\n", &["E"]), "enum E { A }\n");
    // one statement exporting two names cannot lose its keyword for one of them
    assert_eq!(
        fixed("export const a = 1, b = 2;\n", &["a", "b"]),
        "export const a = 1, b = 2;\n"
    );
}

#[test]
fn removing_a_listed_export_takes_its_comma() {
    let src = "const a = 1, b = 2, c = 3;\nexport { a, b as bee, c };\n";
    assert_eq!(
        fixed(src, &["a"]),
        "const a = 1, b = 2, c = 3;\nexport { b as bee, c };\n"
    );
    assert_eq!(
        fixed(src, &["bee"]),
        "const a = 1, b = 2, c = 3;\nexport { a, c };\n"
    );
    assert_eq!(
        fixed(src, &["c"]),
        "const a = 1, b = 2, c = 3;\nexport { a, b as bee };\n"
    );
    assert_eq!(
        fixed("const a = 1;\nexport { a };\n", &["a"]),
        "const a = 1;\n\n"
    );
    assert_eq!(
        fixed("export { x, y as z } from './m';\n", &["z"]),
        "export { x } from './m';\n"
    );
    assert_eq!(fixed("export * as ns from './m';\n", &["ns"]), "\n");
}

/// Apply every fix of the file `file` to `src`, returning the removed texts.
fn removed_texts(file: &str, src: &str) -> Vec<(String, String)> {
    let f = facts(file, src);
    f.exports
        .iter()
        .map(|e| {
            let (s, end) = e
                .fix
                .unwrap_or_else(|| panic!("no fix for `{}` in {file}", e.name));
            (e.name.clone(), src[s as usize..end as usize].to_string())
        })
        .collect()
}

#[test]
fn a_svelte_file_with_two_scripts_keeps_the_fixes_of_both() {
    let src = "<script context=\"module\">export const a = 1; export function b() {}</script>\n<script>let x = 1;</script>\n";
    let texts = removed_texts("C.svelte", src);
    assert_eq!(
        texts,
        [
            ("a".to_string(), "export ".to_string()),
            ("b".to_string(), "export ".to_string()),
        ]
    );
}

#[test]
fn a_vue_file_with_two_scripts_keeps_the_fixes_of_both() {
    let src = "<script lang=\"ts\">export interface P {}</script>\n<script setup lang=\"ts\">export const x = 1;</script>\n";
    let f = facts("C.vue", src);
    assert!(!f.exports.is_empty());
    let texts = removed_texts("C.vue", src);
    assert!(texts.iter().all(|(_, t)| t == "export "), "{texts:?}");
}

#[test]
fn imports_of_a_second_script_block_do_not_borrow_from_the_first() {
    let src = "<script context=\"module\">import { a } from './a'; export const m = a;</script>\n<script>import { b } from './b'; b.go();</script>\n";
    let f = facts("C.svelte", src);
    assert_eq!(f.imports.len(), 2);
    assert!(f.exports.iter().all(|e| e.fix.is_some()));
}

#[test]
fn mdx_keeps_imports_opaque_and_omits_local_export_fixes() {
    let src = "\
---
title: Demo
---

import { FeatureTable, Badge } from './components'
import * as Icons from './icons'
import { Status } from './status'

{/* oxcruise-ignore-next-line unused-exports */}
export const meta = { title: 'Demo' }
export { a, b as c } from './re'
export * as ns from './ns'

# Demo

<FeatureTable icon={Icons.Star} status={Status.Ready} />
";
    let f = facts("doc.mdx", src);
    assert_eq!(f.parse_error, None);

    // Named imports record exact imported names, and every import stays opaque.
    let imported: Vec<(&str, &str)> = f
        .imports
        .iter()
        .map(|i| (i.specifier.as_str(), i.imported.as_str()))
        .collect();
    assert_eq!(
        imported,
        [
            ("./components", "FeatureTable"),
            ("./components", "Badge"),
            ("./icons", "*"),
            ("./status", "Status"),
        ]
    );
    assert_eq!(refs(&f, "Icons"), UsedRefs::Opaque);
    assert_eq!(refs(&f, "Status"), UsedRefs::Opaque);
    assert_eq!(refs(&f, "FeatureTable"), UsedRefs::Opaque);

    // Local exports are used_in_file and have no fix; suppression attaches via MDX comment.
    let meta = export(&f, "meta");
    assert_eq!(meta.kind, ExportKind::Local);
    assert!(meta.used_in_file);
    assert_eq!(meta.fix, None);
    assert_eq!(meta.suppressed, ["unused-exports"]);

    // Re-exports keep valid byte-offset fix ranges pointing into the original MDX file.
    let (s, e) = export(&f, "c").fix.expect("re-export fix");
    assert_eq!(&src[s as usize..e as usize], ", b as c");
    let (s, e) = export(&f, "ns").fix.expect("namespace re-export fix");
    assert_eq!(&src[s as usize..e as usize], "export * as ns from './ns'");
}

#[test]
fn reexported_import_marks_used_in_file_only_when_referenced_locally() {
    let used = facts(
        "a.ts",
        "import { X, Y } from './mod';\nimport * as ns from './ns';\nconsole.log(X, ns.a);\nexport { X, Y, ns };\n",
    );
    assert!(export(&used, "X").used_in_file);
    assert!(!export(&used, "Y").used_in_file);
    assert!(export(&used, "ns").used_in_file);

    let pure_reexport = facts(
        "b.ts",
        "import { X } from './mod';\nimport * as ns from './ns';\nexport { X, ns };\n",
    );
    assert!(!export(&pure_reexport, "X").used_in_file);
    assert!(!export(&pure_reexport, "ns").used_in_file);
}

#[test]
fn type_and_value_reexports_of_same_binding_are_not_duplicates() {
    let f = facts(
        "a.ts",
        "export type { Foo as FooType } from './mod';\nexport { Foo } from './mod';\n",
    );
    assert_eq!(export(&f, "FooType").duplicate_of, None);
    assert_eq!(export(&f, "Foo").duplicate_of, None);

    // Two value re-exports of the same binding under different names are still duplicates.
    let dup = facts(
        "b.ts",
        "export { Foo } from './mod';\nexport { Foo as Bar } from './mod';\n",
    );
    assert_eq!(export(&dup, "Foo").duplicate_of, None);
    assert_eq!(export(&dup, "Bar").duplicate_of.as_deref(), Some("Foo"));
}

#[test]
fn merged_declarations_suppress_unsafe_keyword_fix() {
    let class_iface = facts(
        "a.ts",
        "export class Foo {}\nexport interface Foo { bar: string }\nexport const safe = 1;\n",
    );
    for e in class_iface.exports.iter().filter(|e| e.name == "Foo") {
        assert_eq!(e.fix, None, "merged class+interface must not have a fix");
    }
    assert!(export(&class_iface, "safe").fix.is_some());

    let fn_ns = facts(
        "b.ts",
        "export function f() {}\nexport namespace f { export const x = 1; }\n",
    );
    for e in fn_ns.exports.iter().filter(|e| e.name == "f") {
        assert_eq!(e.fix, None, "merged function+namespace must not have a fix");
    }

    let overloads = facts(
        "c.ts",
        "export function g(x: number): number;\nexport function g(x: string): string;\nexport function g(x: number | string) { return x; }\n",
    );
    for e in overloads.exports.iter().filter(|e| e.name == "g") {
        assert_eq!(e.fix, None, "overloaded function must not have a fix");
    }
}

#[test]
fn enum_initializer_sibling_references_are_not_flagged_as_unused_members() {
    let f = facts(
        "e.ts",
        "export enum E { A = 1, B = A + 1, C = E.B * 2, D = 10 }\n",
    );
    let names: Vec<&str> = export(&f, "E")
        .members
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    assert_eq!(names, ["C", "D"]);
}

#[test]
fn ts_import_equals_tracks_qualified_member_reads() {
    let f = facts(
        "a.ts",
        "import * as ns from './ns';\nimport { E } from './e';\nimport T = ns.T;\nimport A = E.A;\nexport type UseT = T;\nexport const useA = A;\n",
    );
    assert_eq!(refs(&f, "ns"), members(&["T"]));
    assert_eq!(refs(&f, "E"), members(&["A"]));
}

#[test]
fn unaliased_import_and_export_facts_omit_duplicate_local_allocations() {
    let f = facts(
        "a.ts",
        "import { foo, bar as baz } from './x';\nexport const alpha = foo;\nconst inner = baz;\nexport { inner as beta };\nexport default inner;\n",
    );
    let foo = f.imports.iter().find(|i| i.imported == "foo").unwrap();
    assert_eq!(foo.local, None);
    assert_eq!(foo.local_name(), "foo");

    let bar = f.imports.iter().find(|i| i.imported == "bar").unwrap();
    assert_eq!(bar.local.as_deref(), Some("baz"));
    assert_eq!(bar.local_name(), "baz");

    let alpha = export(&f, "alpha");
    assert_eq!(alpha.local, None);
    assert_eq!(alpha.local_name(), Some("alpha"));
    let serialized = serde_json::to_value(alpha).unwrap();
    assert_eq!(serialized["local"], "alpha");

    let beta = export(&f, "beta");
    assert_eq!(beta.local.as_deref(), Some("inner"));
    assert_eq!(beta.local_name(), Some("inner"));

    let def = export(&f, "default");
    assert_eq!(def.local.as_deref(), Some("inner"));
    assert_eq!(def.local_name(), Some("inner"));

    // Anonymous default export has no local binding in JSON either.
    let f_anon = facts("b.ts", "export default 42;\n");
    let anon_json = serde_json::to_value(export(&f_anon, "default")).unwrap();
    assert!(anon_json.get("local").is_none());
}

#[test]
fn namespace_local_export_does_not_suppress_module_level_fix() {
    let f = facts(
        "ns.ts",
        "export const x = 1;\nexport namespace N { export const x = 2; }\n",
    );
    let x = export(&f, "x");
    assert!(
        x.fix.is_some(),
        "module-level `export const x` should stay fixable when a nested namespace also exports `x`"
    );
}

#[test]
fn ts_import_type_and_inline_create_require_credit_exports_and_deps() {
    let f = facts(
        "a.ts",
        r#"
type A = import("./a").Foo;
type B = import("./b").Ns.Bar;
type C = (typeof import("./c"))["v3"];
type Dotted = (typeof import("./dotted"))["a.b"];
let d: typeof import("./d");
import { createRequire } from "node:module";
const pkg = createRequire(import.meta.url)("my-pkg");
const resolved = createRequire(import.meta.url).resolve("./local-cjs");
const foreign = createRequire(new URL("../package.json", import.meta.url)).resolve("./config.cjs");
export { pkg, resolved, foreign, d };
"#,
    );
    let imp_a = f.imports.iter().find(|i| i.specifier == "./a").unwrap();
    assert_eq!(imp_a.imported, "Foo");
    assert!(imp_a.is_type);
    assert_eq!(imp_a.refs, UsedRefs::Opaque);

    let imp_b = f.imports.iter().find(|i| i.specifier == "./b").unwrap();
    assert_eq!(imp_b.imported, "Ns");
    assert_eq!(imp_b.refs, members(&["Bar"]));

    let imp_c = f.imports.iter().find(|i| i.specifier == "./c").unwrap();
    assert_eq!(imp_c.imported, "v3");
    assert_eq!(imp_c.refs, UsedRefs::Opaque);

    let imp_dotted = f
        .imports
        .iter()
        .find(|i| i.specifier == "./dotted")
        .unwrap();
    assert_eq!(imp_dotted.imported, "*");
    assert_eq!(imp_dotted.refs, UsedRefs::Opaque);

    let imp_d = f.imports.iter().find(|i| i.specifier == "./d").unwrap();
    assert_eq!(imp_d.imported, "*");
    assert_eq!(imp_d.refs, UsedRefs::Opaque);

    let dep_specs: Vec<&str> = f.deps.iter().map(|d| d.specifier.as_str()).collect();
    assert!(dep_specs.contains(&"my-pkg"), "{dep_specs:?}");
    assert!(dep_specs.contains(&"./local-cjs"), "{dep_specs:?}");
    assert!(
        !dep_specs.contains(&"./config.cjs"),
        "foreign createRequire base must not resolve against host module: {dep_specs:?}"
    );

    // Also verify fast-path (symbols: false) does not skip inline createRequire() even without
    // `import.meta` (which exercises `FIND_CREATE_REQUIRE` directly).
    let fast = extract(
        Path::new("a.ts"),
        "import { createRequire } from 'node:module';\nexport const x = createRequire(__filename)('my-pkg');\n",
        &ExtractOptions {
            symbols: false,
            skip_bindings: true,
            ..Default::default()
        },
        &Allocator::default(),
    );
    assert!(
        fast.deps.iter().any(|d| d.specifier == "my-pkg"),
        "fast path must extract inline createRequire: {:?}",
        fast.deps
    );
}

#[test]
fn dynamic_import_query_busting_new_url_worker_and_import_meta_resolve() {
    use oxcruise_core::DepKinds;

    let src = r#"
export const a = () => import(`./lazy.js?t=${Date.now()}`);
export const b = () => import('./concat.mjs?v=' + version);
export const c = () => import('../hash.ts#frag=' + id);
export const fragAfterQuery = () => import('./frag-after-query.js?v=1#' + id + '&raw');
export const fragAfterQueryTpl = () => import(`./frag-after-query-tpl.js?v=1#${id}&raw`);
export const lazyRawness = () => import('./lazy-rawness.js?v=' + version + '&raw' + 'ness=1');
export const lazyHeadRawness = () => import('./lazy-head-rawness.js?raw' + 'ness=' + version);
export const lazyDynSep = () => import('./lazy-dyn-sep.js?v=' + version + '&' + other + 'raw');
export const ignoredNoExt = () => import(`./noext?t=${Date.now()}`);
export const ignoredRaw = () => import(`./asset.txt?raw&t=${Date.now()}`);
export const ignoredRawLater = () => import(`./asset-later.txt?v=1&raw&t=${Date.now()}`);
export const ignoredRawTrailing = () => import(`./asset-trail.txt?v=${Date.now()}&raw`);
export const ignoredSplitRaw = () => import('./asset-split.txt?v=' + version + '&' + 'raw');
export const ignoredHeadSplitRaw = () => import('./asset-head-split.txt?' + 'raw' + '&v=' + version);
export const ignoredParenSplitRaw = () => import('./asset-paren-split.txt?v=' + version + ('&' + 'raw'));
export const ignoredWorkerRaw = new Worker('./worker-raw.js?v=1&raw&t=' + buildHash);
export const ignoredWorkerTrail = new Worker('./worker-trail.js?v=' + buildHash + '&raw');
export const ignoredSlash = () => import(`./dir.js?p=${x}/more`);
export const ignoredBare = () => import(`pkg/file.js?t=${Date.now()}`);
export const u1 = () => import(new URL('./url-direct.js', import.meta.url));
export const u2 = () => import(new URL('./url-href.js', import.meta.url).href);
export const u3 = () => import(new URL('./url-path.js', import.meta.url).pathname);
export const u4 = () => import(new URL('./url-str.js', import.meta.url).toString());
export const u5 = () => import(String(new URL('./url-fn.js', import.meta.url)));
export const w1 = new Worker('./worker-static.js');
export const w2 = new SharedWorker('./worker-query.js?v=' + buildHash);
export const w3 = new Worker(new URL('./worker-url.js', import.meta.url));
export const w4 = new Worker('./worker-frag-after-query.js?v=1#' + id + '&raw');
export const r1 = import.meta.resolve('resolved-pkg/sub');
export const r2 = import.meta.resolve('./local-resolved.js');
"#;
    for symbols in [true, false] {
        let f = extract(
            Path::new("mod.ts"),
            src,
            &ExtractOptions {
                symbols,
                skip_bindings: !symbols,
                ..Default::default()
            },
            &Allocator::default(),
        );
        let deps: Vec<(&str, DepKinds)> = f
            .deps
            .iter()
            .map(|d| (d.specifier.as_str(), d.kinds))
            .collect();
        for spec in [
            "./lazy.js",
            "./concat.mjs",
            "../hash.ts",
            "./frag-after-query.js",
            "./frag-after-query-tpl.js",
            "./lazy-rawness.js",
            "./lazy-head-rawness.js",
            "./lazy-dyn-sep.js",
        ] {
            assert!(
                deps.contains(&(spec, DepKinds::DYNAMIC_IMPORT)),
                "symbols={symbols}: missing {spec} in {deps:?}"
            );
        }
        assert!(
            !deps.iter().any(|(s, _)| matches!(
                *s,
                "./noext"
                    | "./asset.txt"
                    | "./asset-later.txt"
                    | "./asset-trail.txt"
                    | "./asset-split.txt"
                    | "./asset-head-split.txt"
                    | "./asset-paren-split.txt"
                    | "./worker-raw.js"
                    | "./worker-trail.js"
                    | "./dir.js"
                    | "pkg/file.js"
            )),
            "symbols={symbols}: unexpected query extraction in {deps:?}"
        );
        for spec in [
            "./url-direct.js",
            "./url-href.js",
            "./url-path.js",
            "./url-str.js",
            "./url-fn.js",
        ] {
            let matching: Vec<_> = deps.iter().filter(|(s, _)| *s == spec).collect();
            assert_eq!(
                matching.len(),
                1,
                "symbols={symbols}: expected single DYNAMIC_IMPORT|URL edge for {spec}, got {matching:?}"
            );
            assert!(
                matching[0]
                    .1
                    .contains(DepKinds::DYNAMIC_IMPORT | DepKinds::URL),
                "symbols={symbols}: wrong kinds for {spec}: {:?}",
                matching[0].1
            );
        }
        assert!(
            deps.contains(&("./worker-static.js", DepKinds::WORKER)),
            "symbols={symbols}: {deps:?}"
        );
        assert!(
            deps.contains(&("./worker-query.js", DepKinds::WORKER)),
            "symbols={symbols}: {deps:?}"
        );
        assert!(
            deps.contains(&("./worker-url.js", DepKinds::URL | DepKinds::WORKER)),
            "symbols={symbols}: {deps:?}"
        );
        assert!(
            deps.contains(&("./worker-frag-after-query.js", DepKinds::WORKER)),
            "symbols={symbols}: {deps:?}"
        );
        assert!(
            deps.contains(&("resolved-pkg/sub", DepKinds::CALL)),
            "symbols={symbols}: {deps:?}"
        );
        assert!(
            deps.contains(&("./local-resolved.js", DepKinds::CALL)),
            "symbols={symbols}: {deps:?}"
        );
    }

    // Verify fast-path (symbols: false, no import.meta) still finds `new Worker("./w.js")`.
    let worker_only = extract(
        Path::new("w.js"),
        "export const w = new Worker('./w-only.js');\n",
        &ExtractOptions {
            symbols: false,
            skip_bindings: true,
            ..Default::default()
        },
        &Allocator::default(),
    );
    assert!(
        worker_only
            .deps
            .iter()
            .any(|d| d.specifier == "./w-only.js" && d.kinds.contains(DepKinds::WORKER)),
        "fast path must extract string-arg Worker: {:?}",
        worker_only.deps
    );

    // Split static query prefix (`'./split.js' + '?v=' + Date.now()`) is extracted, and deeply
    // nested `+` chains terminate cleanly without overflowing the stack.
    let split_q = extract(
        Path::new("q.js"),
        "export const f = () => import('./split.js' + '?v=' + Date.now());\n",
        &ExtractOptions {
            symbols: false,
            skip_bindings: true,
            ..Default::default()
        },
        &Allocator::default(),
    );
    assert!(
        split_q
            .deps
            .iter()
            .any(|d| d.specifier == "./split.js" && d.kinds.contains(DepKinds::DYNAMIC_IMPORT)),
        "split query prefix must be extracted: {:?}",
        split_q.deps
    );
}

#[test]
fn enum_whole_local_read_vs_member_and_type_refs() {
    let f = facts(
        "enums.ts",
        r#"
        export enum WholeUsed { A, B }
        export const all = Object.values(WholeUsed);

        export enum MemberOnly { X, Y }
        export const one = MemberOnly.X;

        export enum TypeOnly { P, Q }
        export function accept(v: TypeOnly) { return v; }
        "#,
    );
    let members_of = |name: &str| -> Vec<&str> {
        f.exports
            .iter()
            .find(|e| e.name == name)
            .unwrap()
            .members
            .iter()
            .map(|m| m.name.as_str())
            .collect()
    };
    assert!(
        members_of("WholeUsed").is_empty(),
        "whole-enum local read marks all members used"
    );
    assert_eq!(members_of("MemberOnly"), vec!["X", "Y"]);
    assert_eq!(members_of("TypeOnly"), vec!["P", "Q"]);
}

#[test]
fn require_bindings_jsx_members_url_consts_resolve_helpers_and_pragmas() {
    let alloc = Allocator::default();
    let opts = ExtractOptions {
        symbols: true,
        ..Default::default()
    };

    // `@jsxImportSource` at start of comment line (and NOT mid-sentence prose).
    let jsx_src = "// Mentioning @jsxImportSource fake-pkg in prose must not match\n/**\n * @jsxImportSource preact\n */\nimport * as Icons from './icons';\nimport * as Passed from './passed';\nexport const App = () => <><Icons.Home /><Widget ns={Passed} /></>;\n";
    let jsx = extract(Path::new("a.tsx"), jsx_src, &opts, &alloc);
    assert!(
        jsx.deps.iter().any(|d| d.specifier == "preact/jsx-runtime"
            && d.kinds.contains(oxcruise_core::DepKinds::IMPORT)
            && !d.kinds.contains(oxcruise_core::DepKinds::TYPE_ONLY)
            && !d.kinds.contains(oxcruise_core::DepKinds::JSDOC)),
        "{:?}",
        jsx.deps
    );
    assert!(
        !jsx.deps.iter().any(|d| d.specifier == "fake-pkg"),
        "{:?}",
        jsx.deps
    );
    let icons_imp = jsx
        .imports
        .iter()
        .find(|i| i.specifier == "./icons")
        .unwrap();
    assert_eq!(icons_imp.refs, UsedRefs::Members(vec!["Home".to_string()]));
    let passed_imp = jsx
        .imports
        .iter()
        .find(|i| i.specifier == "./passed")
        .unwrap();
    assert_eq!(passed_imp.refs, UsedRefs::Opaque);

    // `require()` member narrowing vs unbound `require()`, `vi.importActual`, `jest.requireActual`,
    // `const url = new URL(...)`, and local `import.meta.resolve` / `require.resolve` wrappers.
    let src = r#"
        const { a, b: localB } = require('./destructured');
        const mod = require('./member');
        mod.readOnly();
        const usedDirect = require('./inline').picked;
        require('./side-effect');
        const actual1 = vi.importActual('./vitest-mod');
        const actual2 = jest.requireActual('./jest-mod');
        const targetUrl = new URL('./lazy.js', import.meta.url);
        const loadLazy = () => import(targetUrl.href);
        const resolveEsm = (p) => import.meta.resolve(p);
        function resolveCjs(p) { return require.resolve(p); }
        resolveEsm('pkg-esm');
        resolveCjs('pkg-cjs');
    "#;
    let f = extract(Path::new("b.js"), src, &opts, &alloc);
    let dep_specs: Vec<&str> = f.deps.iter().map(|d| d.specifier.as_str()).collect();
    for expected in [
        "./destructured",
        "./member",
        "./inline",
        "./side-effect",
        "./vitest-mod",
        "./jest-mod",
        "./lazy.js",
        "pkg-esm",
        "pkg-cjs",
    ] {
        assert!(
            dep_specs.contains(&expected),
            "missing dep {expected} in {dep_specs:?}"
        );
    }
    assert!(f.deps.iter().any(|d| {
        d.specifier == "./lazy.js" && d.kinds.contains(oxcruise_core::DepKinds::DYNAMIC_IMPORT)
    }));
    let member_imp = f
        .imports
        .iter()
        .find(|i| i.specifier == "./member")
        .unwrap();
    assert_eq!(
        member_imp.refs,
        UsedRefs::Members(vec!["readOnly".to_string()])
    );
    let destr: Vec<&str> = f
        .imports
        .iter()
        .filter(|i| i.specifier == "./destructured")
        .map(|i| i.imported.as_str())
        .collect();
    assert_eq!(destr, vec!["a", "b"]);
    let inline_imp: Vec<&str> = f
        .imports
        .iter()
        .filter(|i| i.specifier == "./inline")
        .map(|i| i.imported.as_str())
        .collect();
    assert_eq!(inline_imp, vec!["picked"]);
    let side_imp: Vec<&str> = f
        .imports
        .iter()
        .filter(|i| i.specifier == "./side-effect")
        .map(|i| i.imported.as_str())
        .collect();
    assert_eq!(side_imp, vec!["*"]);

    // Dotted destructured require keys stay opaque, and shadowed local helpers/URLs are ignored.
    let scoped_src = r#"
        const { "a.b": dottedVal } = require('./dotted.mjs');
        const { "plain": plainVal } = require('./plain.cjs');
        const resolveLocal = p => import.meta.resolve(p);
        const urlConst = new URL('./real-url.js', import.meta.url);

        function shadowedParam(resolveLocal, urlConst) {
            resolveLocal('./shadowed-param');
            return import(urlConst);
        }
        {
            const resolveLocal = x => x;
            const urlConst = './not-a-url';
            resolveLocal('./shadowed-block');
            import(urlConst);
        }
        const arrowShadow = (resolveLocal) => resolveLocal('./shadowed-arrow');
        function hoistedVarShadow() {
            resolveLocal('./shadowed-hoisted-var');
            if (Math.random() > 0.5) {
                var resolveLocal = x => x;
            }
        }
        resolveLocal('./real-helper');
        import(urlConst);
    "#;
    for symbols in [false, true] {
        let f_scoped = extract(
            Path::new("scoped.js"),
            scoped_src,
            &ExtractOptions {
                symbols,
                ..Default::default()
            },
            &alloc,
        );
        let specs: Vec<&str> = f_scoped.deps.iter().map(|d| d.specifier.as_str()).collect();
        assert!(specs.contains(&"./real-helper"), "{specs:?}");
        assert!(specs.contains(&"./real-url.js"), "{specs:?}");
        for forbidden in [
            "./shadowed-param",
            "./shadowed-block",
            "./shadowed-arrow",
            "./shadowed-hoisted-var",
        ] {
            assert!(
                !specs.contains(&forbidden),
                "shadowed binding must not emit dep {forbidden} (symbols={symbols}): {specs:?}"
            );
        }
        if symbols {
            let dotted_imp: Vec<&str> = f_scoped
                .imports
                .iter()
                .filter(|i| i.specifier == "./dotted.mjs")
                .map(|i| i.imported.as_str())
                .collect();
            assert_eq!(dotted_imp, vec!["*"]);
            let plain_imp: Vec<&str> = f_scoped
                .imports
                .iter()
                .filter(|i| i.specifier == "./plain.cjs")
                .map(|i| i.imported.as_str())
                .collect();
            assert_eq!(plain_imp, vec!["plain"]);
        }
    }
}
