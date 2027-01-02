use std::fmt::Write as _;
use std::hint::black_box;
use std::path::Path;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use oxc_allocator::Allocator;
use oxcruise_extract::{ExtractOptions, extract};

/// A TypeScript module with `n` imports of various shapes plus the usual body.
fn module(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        match i % 5 {
            0 => {
                let _ = writeln!(s, "import {{ a{i}, b{i} }} from \"./dep{i}\";");
            }
            1 => {
                let _ = writeln!(s, "import type {{ T{i} }} from \"./types{i}\";");
            }
            2 => {
                let _ = writeln!(s, "export {{ x{i} }} from \"./re{i}\";");
            }
            3 => {
                let _ = writeln!(s, "const l{i} = () => import(\"./lazy{i}\");");
            }
            _ => {
                let _ = writeln!(s, "const r{i} = require(\"./cjs{i}\");");
            }
        }
    }
    for i in 0..n * 4 {
        let _ = writeln!(
            s,
            "export function f{i}(a: number, b: string): Promise<{{ ok: boolean }}> {{\n  // comment {i}\n  return fetch(`/api/${{a}}/${{b}}`).then((r) => ({{ ok: r.ok }}));\n}}"
        );
    }
    s
}

fn bench(c: &mut Criterion) {
    let opts = ExtractOptions::default();
    let mut group = c.benchmark_group("extract");
    for n in [10, 100, 400] {
        let src = module(n);
        group.throughput(Throughput::Bytes(src.len() as u64));
        let mut alloc = Allocator::default();
        group.bench_function(format!("ts-{n}-imports"), |b| {
            b.iter(|| {
                alloc.reset();
                black_box(extract(Path::new("a.ts"), black_box(&src), &opts, &alloc))
            })
        });
    }
    for (name, mdx_src) in [
        ("mdx-20-imports", mdx_doc(20)),
        ("mdx-prose-only", mdx_prose(20)),
        ("mdx-mixed", mdx_mixed(20)),
    ] {
        group.throughput(Throughput::Bytes(mdx_src.len() as u64));
        let mut alloc = Allocator::default();
        group.bench_function(name, |b| {
            b.iter(|| {
                alloc.reset();
                black_box(extract(
                    Path::new("doc.mdx"),
                    black_box(&mdx_src),
                    &opts,
                    &alloc,
                ))
            })
        });
    }
    group.finish();
}

/// An MDX document with frontmatter, `n` imports, prose, and fenced code blocks.
fn mdx_doc(n: usize) -> String {
    let mut s = String::from("---\ntitle: Benchmark\ndescription: MDX extraction\n---\n\n");
    for i in 0..n {
        let _ = writeln!(s, "import {{ C{i} }} from \"./components/C{i}\"");
    }
    s.push_str("\n# Heading\n\n");
    for i in 0..n {
        let _ = write!(
            s,
            "Paragraph {i} explaining <C{i} />.\n\n```ts\nimport {{ fake{i} }} from \"./fake{i}\"\nexport const x{i} = {i}\n```\n\n"
        );
    }
    s
}

/// A pure-Markdown MDX document with frontmatter, prose, and fenced code blocks (0 parser calls).
fn mdx_prose(n: usize) -> String {
    let mut s = String::from("---\ntitle: Guide\ndescription: Prose only\n---\n\n# Guide\n\n");
    for i in 0..n {
        let _ = write!(
            s,
            "Paragraph {i} describing a feature in plain Markdown.\n\n```ts\nimport {{ fake{i} }} from \"./fake{i}\"\nexport const x{i} = {i}\n```\n\n"
        );
    }
    s
}

/// An MDX document exercising no-blank-line JSX/Markdown boundaries and blank-line-spanning exports.
fn mdx_mixed(n: usize) -> String {
    let mut s = String::from("---\ntitle: Mixed\n---\n\n");
    for i in 0..n {
        let _ = writeln!(s, "import {{ C{i} }} from \"./components/C{i}\"");
    }
    s.push_str("# Heading without blank line\n\n");
    s.push_str("export const meta = {\n  title: 'Mixed',\n\n  sections: [\n\n    'a',\n\n    'b',\n  ],\n}\n<C0 />\n\n");
    for i in 0..n {
        let _ = write!(
            s,
            "Paragraph {i} explaining <C{i} />.\n\n```ts\nimport {{ fake{i} }} from \"./fake{i}\"\n```\n\n"
        );
    }
    s
}

criterion_group!(benches, bench);
criterion_main!(benches);
