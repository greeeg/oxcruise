//! Direct pretty JSON serializer for [`GraphReport`].
//!
//! Produces output byte-for-byte identical to `serde_json::to_writer_pretty(&StreamedResult)` +
//! `"\n"`, while avoiding intermediate `ViolationOut` allocations and serializing large module and
//! violation arrays in bounded-memory parallel windows.

use std::io::{self, Write};

use oxcruise_core::{
    DepKinds, EdgeId, Export, ExportKind, Graph, ModuleId, ModuleKind, ModuleSystem, Subject,
    UsedNames, Violation, ViolationLevel,
};
use oxcruise_graph::analyses::Scc;
use rayon::prelude::*;

use crate::model::{
    EdgeAnnotations, ExportUsed, GraphReport, RESULT_VERSION, ViolationKind, edge_annotations,
};

const PARALLEL_THRESHOLD: usize = 256;
const CHUNK_SIZE: usize = 128;
const FLUSH_AT: usize = 64 * 1024;

pub(crate) fn render_graph_pretty(
    report: &GraphReport<'_>,
    scc: &Scc,
    pool: Option<&rayon::ThreadPool>,
    out: &mut dyn Write,
) -> io::Result<()> {
    let graph = report.graph;
    let ann = edge_annotations(graph, report.violations);
    let mut module_ids: Vec<ModuleId> = Vec::with_capacity(graph.module_count());
    let mut any_path_needs_escape = false;
    for (i, m) in graph.modules().iter().enumerate() {
        if !any_path_needs_escape && needs_json_escape(m.path.as_bytes()) {
            any_path_needs_escape = true;
        }
        if m.kind != ModuleKind::Unresolved {
            module_ids.push(ModuleId(i as u32));
        }
    }
    let num_threads = pool.map_or_else(
        rayon::current_num_threads,
        rayon::ThreadPool::current_num_threads,
    );

    let mut buf = Vec::with_capacity(FLUSH_AT + 4096);
    buf.extend_from_slice(b"{\n  \"version\": ");
    write_u32(&mut buf, RESULT_VERSION);
    buf.extend_from_slice(b",\n  \"modules\": ");

    if module_ids.is_empty() {
        buf.extend_from_slice(b"[]");
    } else {
        buf.extend_from_slice(b"[\n");
        if module_ids.len() < PARALLEL_THRESHOLD || num_threads <= 1 {
            for (i, &m) in module_ids.iter().enumerate() {
                if i > 0 {
                    buf.extend_from_slice(b",\n");
                }
                write_module(&mut buf, m, report, scc, &ann, any_path_needs_escape);
                if buf.len() >= FLUSH_AT {
                    out.write_all(&buf)?;
                    buf.clear();
                }
            }
        } else {
            out.write_all(&buf)?;
            buf.clear();
            write_parallel_windows(&module_ids, num_threads, pool, out, |base, chunk, cbuf| {
                let chunk_edges: usize = chunk.iter().map(|&m| graph.out_degree(m)).sum();
                let est = chunk.len() * 200 + chunk_edges * 280;
                if cbuf.capacity() < est {
                    cbuf.reserve(est);
                }
                for (j, &m) in chunk.iter().enumerate() {
                    if base + j > 0 {
                        cbuf.extend_from_slice(b",\n");
                    }
                    write_module(cbuf, m, report, scc, &ann, any_path_needs_escape);
                }
            })?;
        }
        buf.extend_from_slice(b"\n  ]");
    }

    buf.extend_from_slice(b",\n  \"violations\": ");
    if report.violations.is_empty() {
        buf.extend_from_slice(b"[]");
    } else {
        buf.extend_from_slice(b"[\n");
        if report.violations.len() < PARALLEL_THRESHOLD || num_threads <= 1 {
            for (i, v) in report.violations.iter().enumerate() {
                if i > 0 {
                    buf.extend_from_slice(b",\n");
                }
                write_violation(&mut buf, graph, v, any_path_needs_escape);
                if buf.len() >= FLUSH_AT {
                    out.write_all(&buf)?;
                    buf.clear();
                }
            }
        } else {
            out.write_all(&buf)?;
            buf.clear();
            write_parallel_windows(
                report.violations,
                num_threads,
                pool,
                out,
                |base, chunk, cbuf| {
                    let est = chunk.len() * 256;
                    if cbuf.capacity() < est {
                        cbuf.reserve(est);
                    }
                    for (j, v) in chunk.iter().enumerate() {
                        if base + j > 0 {
                            cbuf.extend_from_slice(b",\n");
                        }
                        write_violation(cbuf, graph, v, any_path_needs_escape);
                    }
                },
            )?;
        }
        buf.extend_from_slice(b"\n  ]");
    }

    buf.extend_from_slice(b",\n  \"summary\": {\n    \"error\": ");
    write_usize(&mut buf, report.totals.error);
    buf.extend_from_slice(b",\n    \"warn\": ");
    write_usize(&mut buf, report.totals.warn);
    buf.extend_from_slice(b",\n    \"suppressed\": ");
    write_usize(&mut buf, report.totals.suppressed);
    buf.extend_from_slice(b",\n    \"baselined\": ");
    write_usize(&mut buf, report.totals.baselined);
    buf.extend_from_slice(b",\n    \"totalModules\": ");
    write_usize(&mut buf, module_ids.len());
    buf.extend_from_slice(b",\n    \"totalDependencies\": ");
    write_usize(&mut buf, graph.edge_count());
    buf.extend_from_slice(b"\n  },\n  \"warnings\": ");
    write_string_array(&mut buf, report.warnings, b"    ", b"  ");

    if !report.stale_baseline.is_empty() {
        buf.extend_from_slice(b",\n  \"staleBaseline\": ");
        write_string_array(&mut buf, report.stale_baseline, b"    ", b"  ");
    }

    buf.extend_from_slice(b"\n}\n");
    out.write_all(&buf)
}

/// Format `items` in bounded-memory parallel windows while overlapping window `k + 1` formatting
/// on `pool` with window `k` writing on the calling thread, reusing two buffer banks to avoid
/// per-window allocation and drop churn.
fn write_parallel_windows<T: Sync>(
    items: &[T],
    num_threads: usize,
    pool: Option<&rayon::ThreadPool>,
    out: &mut dyn Write,
    format_chunk: impl Fn(usize, &[T], &mut Vec<u8>) + Sync,
) -> io::Result<()> {
    let chunks_per_window = (num_threads * 2).max(4);
    let window_len = chunks_per_window * CHUNK_SIZE;
    let mut windows = items.chunks(window_len).enumerate();
    let Some((first_idx, first_window)) = windows.next() else {
        return Ok(());
    };

    let mut front_bufs: Vec<Vec<u8>> = (0..chunks_per_window).map(|_| Vec::new()).collect();
    let mut back_bufs: Vec<Vec<u8>> = (0..chunks_per_window).map(|_| Vec::new()).collect();

    let format_window = |win_start: usize, window: &[T], bufs: &mut [Vec<u8>]| {
        let num_chunks = window.len().div_ceil(CHUNK_SIZE);
        bufs[..num_chunks]
            .par_iter_mut()
            .enumerate()
            .for_each(|(chunk_idx, cbuf)| {
                let start = chunk_idx * CHUNK_SIZE;
                let end = (start + CHUNK_SIZE).min(window.len());
                cbuf.clear();
                format_chunk(win_start + start, &window[start..end], cbuf);
            });
    };

    let mut front_count = first_window.len().div_ceil(CHUNK_SIZE);
    let first_start = first_idx * window_len;
    match pool {
        Some(p) => p.install(|| format_window(first_start, first_window, &mut front_bufs)),
        None => format_window(first_start, first_window, &mut front_bufs),
    }

    for (win_idx, next_window) in windows {
        let next_start = win_idx * window_len;
        let next_count = next_window.len().div_ceil(CHUNK_SIZE);
        let mut write_res: io::Result<()> = Ok(());
        let front_slice = &front_bufs[..front_count];
        let back_slice = &mut back_bufs[..next_count];
        let format_ref = &format_window;
        if let Some(p) = pool {
            p.in_place_scope(|s| {
                s.spawn(move |_| format_ref(next_start, next_window, back_slice));
                for cbuf in front_slice {
                    if let Err(e) = out.write_all(cbuf) {
                        write_res = Err(e);
                        break;
                    }
                }
            });
        } else {
            rayon::in_place_scope(|s| {
                s.spawn(move |_| format_ref(next_start, next_window, back_slice));
                for cbuf in front_slice {
                    if let Err(e) = out.write_all(cbuf) {
                        write_res = Err(e);
                        break;
                    }
                }
            });
        }
        write_res?;
        std::mem::swap(&mut front_bufs, &mut back_bufs);
        front_count = next_count;
    }

    for cbuf in &front_bufs[..front_count] {
        out.write_all(cbuf)?;
    }
    Ok(())
}

fn write_module(
    buf: &mut Vec<u8>,
    m: ModuleId,
    report: &GraphReport<'_>,
    scc: &Scc,
    ann: &EdgeAnnotations,
    any_path_needs_escape: bool,
) {
    let g = report.graph;
    let module = g.module(m);
    let package = module
        .package
        .and_then(|i| report.workspace.get(i as usize))
        .map(|p| p.name.as_str());
    let orphan = module.kind == ModuleKind::Local && g.in_degree(m) == 0 && g.out_degree(m) == 0;

    buf.extend_from_slice(b"    {\n      \"path\": ");
    write_path_str(buf, &module.path, any_path_needs_escape);
    buf.extend_from_slice(match module.kind {
        ModuleKind::Local => b",\n      \"kind\": \"local\"",
        ModuleKind::Package => b",\n      \"kind\": \"package\"",
        ModuleKind::Builtin => b",\n      \"kind\": \"builtin\"",
        ModuleKind::Unresolved => b",\n      \"kind\": \"unresolved\"",
    });
    if let Some(pkg) = package {
        buf.extend_from_slice(b",\n      \"package\": ");
        write_json_str(buf, pkg);
    }
    buf.extend_from_slice(match (module.not_followed, orphan) {
        (false, false) => {
            b",\n      \"notFollowed\": false,\n      \"orphan\": false,\n      \"dependencies\": "
        }
        (false, true) => {
            b",\n      \"notFollowed\": false,\n      \"orphan\": true,\n      \"dependencies\": "
        }
        (true, false) => {
            b",\n      \"notFollowed\": true,\n      \"orphan\": false,\n      \"dependencies\": "
        }
        (true, true) => {
            b",\n      \"notFollowed\": true,\n      \"orphan\": true,\n      \"dependencies\": "
        }
    });
    let out_ids = g.out_edge_ids(m);
    if out_ids.len() == 0 {
        buf.extend_from_slice(b"[]");
    } else {
        buf.extend_from_slice(b"[\n");
        for (i, id) in out_ids.enumerate() {
            if i > 0 {
                buf.extend_from_slice(b",\n");
            }
            write_dep(buf, id, report, scc, ann, any_path_needs_escape);
        }
        buf.extend_from_slice(b"\n      ]");
    }

    buf.extend_from_slice(b",\n      \"dependents\": ");
    let mut any_dep = false;
    let mut last_from: Option<ModuleId> = None;
    for &from in g.in_sources(m) {
        if from != m && last_from != Some(from) {
            last_from = Some(from);
            if !any_dep {
                buf.extend_from_slice(b"[\n        ");
                any_dep = true;
            } else {
                buf.extend_from_slice(b",\n        ");
            }
            write_path_str(buf, &g.module(from).path, any_path_needs_escape);
        }
    }
    if any_dep {
        buf.extend_from_slice(b"\n      ]");
    } else {
        buf.extend_from_slice(b"[]");
    }

    if let Some(err) = &module.parse_error {
        buf.extend_from_slice(b",\n      \"parseError\": ");
        write_json_str(buf, err);
    }

    if let Some(used) = report.symbols
        && !module.exports.is_empty()
    {
        buf.extend_from_slice(b",\n      \"exports\": [\n");
        for (i, x) in module.exports.iter().enumerate() {
            if i > 0 {
                buf.extend_from_slice(b",\n");
            }
            write_export(buf, g, m, i, x, used, any_path_needs_escape);
        }
        buf.extend_from_slice(b"\n      ]");
    }

    if let Some(metrics) = report.metrics.and_then(|ms| ms.get(m.idx())) {
        buf.extend_from_slice(b",\n      \"metrics\": {\n        \"ca\": ");
        write_u32(buf, metrics.ca);
        buf.extend_from_slice(b",\n        \"ce\": ");
        write_u32(buf, metrics.ce);
        buf.extend_from_slice(b",\n        \"instability\": ");
        serde_json::to_writer(&mut *buf, &metrics.instability)
            .expect("writing finite f64 to Vec<u8> cannot fail");
        buf.extend_from_slice(b"\n      }");
    }

    buf.extend_from_slice(b"\n    }");
}

fn write_dep(
    buf: &mut Vec<u8>,
    id: EdgeId,
    report: &GraphReport<'_>,
    scc: &Scc,
    ann: &EdgeAnnotations,
    any_path_needs_escape: bool,
) {
    let g = report.graph;
    let e = g.edge(id);
    let to = g.module(e.to);

    buf.extend_from_slice(b"        {\n          \"to\": ");
    write_path_str(buf, &to.path, any_path_needs_escape);
    buf.extend_from_slice(match to.kind {
        ModuleKind::Local => b",\n          \"toKind\": \"local\",\n          \"specifier\": ",
        ModuleKind::Package => b",\n          \"toKind\": \"package\",\n          \"specifier\": ",
        ModuleKind::Builtin => b",\n          \"toKind\": \"builtin\",\n          \"specifier\": ",
        ModuleKind::Unresolved => {
            b",\n          \"toKind\": \"unresolved\",\n          \"specifier\": "
        }
    });
    write_json_str(buf, &e.specifier);
    buf.extend_from_slice(b",\n          \"kinds\": ");
    write_dep_kinds_10(buf, e.kinds);
    buf.extend_from_slice(match e.module_system {
        ModuleSystem::Esm => b",\n          \"moduleSystem\": \"esm\"",
        ModuleSystem::Cjs => b",\n          \"moduleSystem\": \"cjs\"",
        ModuleSystem::Amd => b",\n          \"moduleSystem\": \"amd\"",
        ModuleSystem::Tsd => b",\n          \"moduleSystem\": \"tsd\"",
    });
    if let Some(l) = e.loc {
        buf.extend_from_slice(b",\n          \"line\": ");
        write_u32(buf, l.line);
        buf.extend_from_slice(b",\n          \"col\": ");
        write_u32(buf, l.col);
    }
    buf.extend_from_slice(if scc.is_cyclic_pair(e.from, e.to) {
        b",\n          \"circular\": true"
    } else {
        b",\n          \"circular\": false"
    });

    if !ann.cycles.is_empty()
        && let Some(cycle) = ann.cycles.get(&id.0)
        && !cycle.is_empty()
    {
        buf.extend_from_slice(b",\n          \"cycle\": [\n");
        for (i, hop) in cycle.iter().enumerate() {
            if i > 0 {
                buf.extend_from_slice(b",\n");
            }
            write_cycle_hop(
                buf,
                &hop.module,
                hop.kinds,
                b"            ",
                b"              ",
                b"                ",
            );
        }
        buf.extend_from_slice(b"\n          ]");
    }

    if !ann.rules.is_empty()
        && let Some(rules) = ann.rules.get(&id.0)
        && !rules.is_empty()
    {
        buf.extend_from_slice(b",\n          \"rules\": [\n");
        for (i, r) in rules.iter().enumerate() {
            if i > 0 {
                buf.extend_from_slice(b",\n");
            }
            buf.extend_from_slice(b"            {\n              \"name\": ");
            write_json_str(buf, &r.name);
            buf.extend_from_slice(b",\n              \"level\": ");
            buf.extend_from_slice(violation_level_json(r.level));
            buf.extend_from_slice(b"\n            }");
        }
        buf.extend_from_slice(b"\n          ]");
    }

    if report.symbols.is_some() {
        buf.extend_from_slice(b",\n          \"names\": ");
        match &e.used {
            UsedNames::All => buf.extend_from_slice(b"\"*\""),
            UsedNames::Names(names) => {
                if names.is_empty() {
                    buf.extend_from_slice(b"[]");
                } else {
                    buf.extend_from_slice(b"[\n");
                    for (i, name) in names.iter().enumerate() {
                        if i > 0 {
                            buf.extend_from_slice(b",\n");
                        }
                        buf.extend_from_slice(b"            ");
                        write_json_str(buf, name);
                    }
                    buf.extend_from_slice(b"\n          ]");
                }
            }
        }
    }

    buf.extend_from_slice(b"\n        }");
}

fn write_export(
    buf: &mut Vec<u8>,
    g: &Graph,
    m: ModuleId,
    export_idx: usize,
    x: &Export,
    used: &ExportUsed<'_>,
    any_path_needs_escape: bool,
) {
    buf.extend_from_slice(b"        {\n          \"name\": ");
    write_json_str(buf, &x.name);
    buf.extend_from_slice(match x.kind {
        ExportKind::Local => b",\n          \"kind\": \"local\"",
        ExportKind::Reexport => b",\n          \"kind\": \"reexport\"",
        ExportKind::Star => b",\n          \"kind\": \"star\"",
        ExportKind::Namespace => b",\n          \"kind\": \"namespace\"",
    });
    if x.is_type {
        buf.extend_from_slice(b",\n          \"isType\": true");
    }
    if x.loc.line != 0 {
        buf.extend_from_slice(b",\n          \"line\": ");
        write_u32(buf, x.loc.line);
        buf.extend_from_slice(b",\n          \"col\": ");
        write_u32(buf, x.loc.col);
    }
    if let Some(from) = x.from {
        buf.extend_from_slice(b",\n          \"from\": ");
        write_path_str(buf, &g.module(from).path, any_path_needs_escape);
    }
    if let Some(imp) = &x.imported {
        buf.extend_from_slice(b",\n          \"imported\": ");
        write_json_str(buf, imp);
    }
    buf.extend_from_slice(if used(m, export_idx) {
        b",\n          \"used\": true\n        }"
    } else {
        b",\n          \"used\": false\n        }"
    });
}

fn write_violation(buf: &mut Vec<u8>, graph: &Graph, v: &Violation, any_path_needs_escape: bool) {
    let kind = match (&v.subject, v.edge, v.path.len()) {
        (Subject::Export(_), ..) => ViolationKind::Export,
        (Subject::File(_) | Subject::Path(_), ..) => ViolationKind::File,
        (_, Some(_), n) if n > 0 => ViolationKind::Cycle,
        (_, Some(_), _) => ViolationKind::Dependency,
        (_, None, n) if n > 0 => ViolationKind::Reachability,
        (_, None, _) => ViolationKind::Module,
    };

    buf.extend_from_slice(b"    {\n      \"rule\": ");
    write_json_str(buf, &v.rule);
    buf.extend_from_slice(match v.level {
        ViolationLevel::Error => b",\n      \"level\": \"error\",\n      \"kind\": ",
        ViolationLevel::Warn => b",\n      \"level\": \"warn\",\n      \"kind\": ",
    });
    buf.extend_from_slice(violation_kind_json(kind));
    buf.extend_from_slice(b",\n      \"from\": ");
    match &v.subject {
        Subject::File(f) | Subject::Path(f) => write_json_str(buf, f),
        _ => write_path_str(buf, &graph.module(v.from).path, any_path_needs_escape),
    }
    if let Some(to) = v.to {
        buf.extend_from_slice(b",\n      \"to\": ");
        write_path_str(buf, &graph.module(to).path, any_path_needs_escape);
    }
    if let Some(l) = v.loc {
        buf.extend_from_slice(b",\n      \"line\": ");
        write_u32(buf, l.line);
        buf.extend_from_slice(b",\n      \"col\": ");
        write_u32(buf, l.col);
        buf.extend_from_slice(b",\n      \"endLine\": ");
        write_u32(buf, l.line);
        if let Some(e) = v.edge {
            buf.extend_from_slice(b",\n      \"endCol\": ");
            write_u32(
                buf,
                l.col
                    .saturating_add(graph.edge(e).specifier.chars().count() as u32)
                    .saturating_add(2),
            );
        }
    }
    buf.extend_from_slice(b",\n      \"message\": ");
    write_json_str(buf, &v.message);
    if (kind == ViolationKind::Cycle || kind == ViolationKind::Reachability) && !v.path.is_empty() {
        buf.extend_from_slice(b",\n      \"path\": [\n");
        for (i, step) in v.path.iter().enumerate() {
            if i > 0 {
                buf.extend_from_slice(b",\n");
            }
            let kinds = step.edge.map_or(DepKinds::empty(), |e| graph.edge(e).kinds);
            write_cycle_hop(
                buf,
                &graph.module(step.module).path,
                kinds,
                b"        ",
                b"          ",
                b"            ",
            );
        }
        buf.extend_from_slice(b"\n      ]");
    }
    buf.extend_from_slice(b"\n    }");
}

#[inline]
fn write_cycle_hop(
    buf: &mut Vec<u8>,
    module_path: &str,
    kinds: DepKinds,
    obj_indent: &[u8],
    field_indent: &[u8],
    kinds_elem_indent: &[u8],
) {
    buf.extend_from_slice(obj_indent);
    buf.extend_from_slice(b"{\n");
    buf.extend_from_slice(field_indent);
    buf.extend_from_slice(b"\"module\": ");
    write_json_str(buf, module_path);
    buf.extend_from_slice(b",\n");
    buf.extend_from_slice(field_indent);
    buf.extend_from_slice(b"\"kinds\": ");
    write_dep_kinds(buf, kinds, kinds_elem_indent, field_indent);
    buf.push(b'\n');
    buf.extend_from_slice(obj_indent);
    buf.push(b'}');
}

const DEP_LOCAL_IMPORT: DepKinds = DepKinds::LOCAL.union(DepKinds::IMPORT);
const DEP_LOCAL_TYPE_IMPORT: DepKinds = DepKinds::LOCAL
    .union(DepKinds::TYPE_ONLY)
    .union(DepKinds::IMPORT);
const DEP_LOCAL_DYNAMIC_IMPORT: DepKinds = DepKinds::LOCAL.union(DepKinds::DYNAMIC_IMPORT);
const DEP_LOCAL_EXPORT: DepKinds = DepKinds::LOCAL.union(DepKinds::EXPORT);
const DEP_LOCAL_TYPE_EXPORT: DepKinds = DepKinds::LOCAL
    .union(DepKinds::TYPE_ONLY)
    .union(DepKinds::EXPORT);
const DEP_LOCAL_REQUIRE: DepKinds = DepKinds::LOCAL.union(DepKinds::REQUIRE);
const DEP_LOCAL_TSPATHS_IMPORT: DepKinds = DepKinds::LOCAL
    .union(DepKinds::ALIASED)
    .union(DepKinds::ALIASED_TSCONFIG)
    .union(DepKinds::ALIASED_TSCONFIG_PATHS)
    .union(DepKinds::IMPORT);
const DEP_LOCAL_TSPATHS_TYPE_IMPORT: DepKinds = DEP_LOCAL_TSPATHS_IMPORT.union(DepKinds::TYPE_ONLY);
const DEP_LOCAL_TSPATHS_EXPORT: DepKinds = DepKinds::LOCAL
    .union(DepKinds::ALIASED)
    .union(DepKinds::ALIASED_TSCONFIG)
    .union(DepKinds::ALIASED_TSCONFIG_PATHS)
    .union(DepKinds::EXPORT);
const DEP_LOCAL_WORKSPACE_IMPORT: DepKinds = DepKinds::LOCAL
    .union(DepKinds::ALIASED)
    .union(DepKinds::ALIASED_WORKSPACE)
    .union(DepKinds::IMPORT);
const DEP_LOCAL_WORKSPACE_TYPE_IMPORT: DepKinds =
    DEP_LOCAL_WORKSPACE_IMPORT.union(DepKinds::TYPE_ONLY);
const DEP_CORE_IMPORT: DepKinds = DepKinds::CORE.union(DepKinds::IMPORT);
const DEP_NPM_IMPORT: DepKinds = DepKinds::NPM.union(DepKinds::IMPORT);
const DEP_NPM_TYPE_IMPORT: DepKinds = DepKinds::NPM
    .union(DepKinds::TYPE_ONLY)
    .union(DepKinds::IMPORT);
const DEP_NPM_DEV_IMPORT: DepKinds = DepKinds::NPM
    .union(DepKinds::NPM_DEV)
    .union(DepKinds::IMPORT);
const DEP_NPM_DEV_TYPE_IMPORT: DepKinds = DEP_NPM_DEV_IMPORT.union(DepKinds::TYPE_ONLY);
const DEP_NPM_PEER_IMPORT: DepKinds = DepKinds::NPM
    .union(DepKinds::NPM_PEER)
    .union(DepKinds::IMPORT);
const DEP_NPM_UNKNOWN_IMPORT: DepKinds = DepKinds::NPM
    .union(DepKinds::NPM_UNKNOWN)
    .union(DepKinds::IMPORT);
const DEP_NPM_NO_PKG_IMPORT: DepKinds = DepKinds::NPM
    .union(DepKinds::NPM_NO_PKG)
    .union(DepKinds::IMPORT);

#[inline]
fn write_dep_kinds_10(buf: &mut Vec<u8>, kinds: DepKinds) {
    let static_bytes: Option<&'static [u8]> = match kinds {
        DEP_LOCAL_IMPORT => Some(b"[\n            \"local\",\n            \"import\"\n          ]"),
        DEP_LOCAL_TYPE_IMPORT => Some(
            b"[\n            \"local\",\n            \"type-only\",\n            \"import\"\n          ]",
        ),
        DEP_LOCAL_DYNAMIC_IMPORT => {
            Some(b"[\n            \"local\",\n            \"dynamic-import\"\n          ]")
        }
        DEP_LOCAL_EXPORT => Some(b"[\n            \"local\",\n            \"export\"\n          ]"),
        DEP_LOCAL_TYPE_EXPORT => Some(
            b"[\n            \"local\",\n            \"type-only\",\n            \"export\"\n          ]",
        ),
        DEP_LOCAL_REQUIRE => {
            Some(b"[\n            \"local\",\n            \"require\"\n          ]")
        }
        DEP_LOCAL_TSPATHS_IMPORT => Some(
            b"[\n            \"local\",\n            \"aliased\",\n            \"aliased-tsconfig\",\n            \"aliased-tsconfig-paths\",\n            \"import\"\n          ]",
        ),
        DEP_LOCAL_TSPATHS_TYPE_IMPORT => Some(
            b"[\n            \"local\",\n            \"aliased\",\n            \"aliased-tsconfig\",\n            \"aliased-tsconfig-paths\",\n            \"type-only\",\n            \"import\"\n          ]",
        ),
        DEP_LOCAL_TSPATHS_EXPORT => Some(
            b"[\n            \"local\",\n            \"aliased\",\n            \"aliased-tsconfig\",\n            \"aliased-tsconfig-paths\",\n            \"export\"\n          ]",
        ),
        DEP_LOCAL_WORKSPACE_IMPORT => Some(
            b"[\n            \"local\",\n            \"aliased\",\n            \"aliased-workspace\",\n            \"import\"\n          ]",
        ),
        DEP_LOCAL_WORKSPACE_TYPE_IMPORT => Some(
            b"[\n            \"local\",\n            \"aliased\",\n            \"aliased-workspace\",\n            \"type-only\",\n            \"import\"\n          ]",
        ),
        DEP_CORE_IMPORT => Some(b"[\n            \"core\",\n            \"import\"\n          ]"),
        DEP_NPM_IMPORT => Some(b"[\n            \"npm\",\n            \"import\"\n          ]"),
        DEP_NPM_TYPE_IMPORT => Some(
            b"[\n            \"npm\",\n            \"type-only\",\n            \"import\"\n          ]",
        ),
        DEP_NPM_DEV_IMPORT => Some(
            b"[\n            \"npm\",\n            \"npm-dev\",\n            \"import\"\n          ]",
        ),
        DEP_NPM_DEV_TYPE_IMPORT => Some(
            b"[\n            \"npm\",\n            \"npm-dev\",\n            \"type-only\",\n            \"import\"\n          ]",
        ),
        DEP_NPM_PEER_IMPORT => Some(
            b"[\n            \"npm\",\n            \"npm-peer\",\n            \"import\"\n          ]",
        ),
        DEP_NPM_UNKNOWN_IMPORT => Some(
            b"[\n            \"npm\",\n            \"npm-unknown\",\n            \"import\"\n          ]",
        ),
        DEP_NPM_NO_PKG_IMPORT => Some(
            b"[\n            \"npm\",\n            \"npm-no-pkg\",\n            \"import\"\n          ]",
        ),
        _ => None,
    };
    if let Some(bytes) = static_bytes {
        buf.extend_from_slice(bytes);
    } else {
        write_dep_kinds(buf, kinds, b"            ", b"          ");
    }
}

#[inline]
fn write_dep_kinds(buf: &mut Vec<u8>, kinds: DepKinds, elem_indent: &[u8], close_indent: &[u8]) {
    if kinds.is_empty() {
        buf.extend_from_slice(b"[]");
        return;
    }
    buf.extend_from_slice(b"[\n");
    let mut first = true;
    for name in kinds.names() {
        if !first {
            buf.extend_from_slice(b",\n");
        }
        first = false;
        buf.extend_from_slice(elem_indent);
        buf.push(b'"');
        buf.extend_from_slice(name.as_bytes());
        buf.push(b'"');
    }
    buf.push(b'\n');
    buf.extend_from_slice(close_indent);
    buf.push(b']');
}

#[inline]
fn write_string_array(
    buf: &mut Vec<u8>,
    items: &[String],
    elem_indent: &[u8],
    close_indent: &[u8],
) {
    if items.is_empty() {
        buf.extend_from_slice(b"[]");
        return;
    }
    buf.extend_from_slice(b"[\n");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            buf.extend_from_slice(b",\n");
        }
        buf.extend_from_slice(elem_indent);
        write_json_str(buf, item);
    }
    buf.push(b'\n');
    buf.extend_from_slice(close_indent);
    buf.push(b']');
}

const JSON_ESCAPE_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 0x20 {
        t[i] = 1;
        i += 1;
    }
    t[b'"' as usize] = 1;
    t[b'\\' as usize] = 1;
    t
};

#[inline]
fn needs_json_escape(bytes: &[u8]) -> bool {
    let (chunks, rem) = bytes.as_chunks::<4>();
    for c in chunks {
        if (JSON_ESCAPE_LUT[c[0] as usize]
            | JSON_ESCAPE_LUT[c[1] as usize]
            | JSON_ESCAPE_LUT[c[2] as usize]
            | JSON_ESCAPE_LUT[c[3] as usize])
            != 0
        {
            return true;
        }
    }
    rem.iter().any(|&b| JSON_ESCAPE_LUT[b as usize] != 0)
}

#[inline]
fn write_path_str(buf: &mut Vec<u8>, s: &str, any_path_needs_escape: bool) {
    if !any_path_needs_escape {
        let bytes = s.as_bytes();
        buf.reserve(bytes.len() + 2);
        buf.push(b'"');
        buf.extend_from_slice(bytes);
        buf.push(b'"');
    } else {
        write_json_str(buf, s);
    }
}

#[inline]
fn write_json_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    if !needs_json_escape(bytes) {
        buf.reserve(bytes.len() + 2);
        buf.push(b'"');
        buf.extend_from_slice(bytes);
        buf.push(b'"');
    } else {
        serde_json::to_writer(&mut *buf, s).expect("Vec write is infallible");
    }
}

const DEC_DIGITS_LUT: &[u8; 200] = b"\
    0001020304050607080910111213141516171819\
    2021222324252627282930313233343536373839\
    4041424344454647484950515253545556575859\
    6061626364656667686970717273747576777879\
    8081828384858687888990919293949596979899";

#[inline]
fn write_u32(buf: &mut Vec<u8>, mut n: u32) {
    if n < 10 {
        buf.push(b'0' + n as u8);
        return;
    }
    if n < 100 {
        let d = (n as usize) * 2;
        buf.extend_from_slice(&DEC_DIGITS_LUT[d..d + 2]);
        return;
    }
    let mut tmp = [0u8; 10];
    let mut i = tmp.len();
    while n >= 100 {
        let d = ((n % 100) as usize) * 2;
        n /= 100;
        i -= 2;
        tmp[i] = DEC_DIGITS_LUT[d];
        tmp[i + 1] = DEC_DIGITS_LUT[d + 1];
    }
    if n < 10 {
        i -= 1;
        tmp[i] = b'0' + n as u8;
    } else {
        let d = (n as usize) * 2;
        i -= 2;
        tmp[i] = DEC_DIGITS_LUT[d];
        tmp[i + 1] = DEC_DIGITS_LUT[d + 1];
    }
    buf.extend_from_slice(&tmp[i..]);
}

#[inline]
fn write_usize(buf: &mut Vec<u8>, mut n: usize) {
    if n < 10 {
        buf.push(b'0' + n as u8);
        return;
    }
    if n < 100 {
        let d = n * 2;
        buf.extend_from_slice(&DEC_DIGITS_LUT[d..d + 2]);
        return;
    }
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    while n >= 100 {
        let d = (n % 100) * 2;
        n /= 100;
        i -= 2;
        tmp[i] = DEC_DIGITS_LUT[d];
        tmp[i + 1] = DEC_DIGITS_LUT[d + 1];
    }
    if n < 10 {
        i -= 1;
        tmp[i] = b'0' + n as u8;
    } else {
        let d = n * 2;
        i -= 2;
        tmp[i] = DEC_DIGITS_LUT[d];
        tmp[i + 1] = DEC_DIGITS_LUT[d + 1];
    }
    buf.extend_from_slice(&tmp[i..]);
}

#[inline]
fn violation_level_json(level: ViolationLevel) -> &'static [u8] {
    match level {
        ViolationLevel::Error => b"\"error\"",
        ViolationLevel::Warn => b"\"warn\"",
    }
}

#[inline]
fn violation_kind_json(kind: ViolationKind) -> &'static [u8] {
    match kind {
        ViolationKind::Dependency => b"\"dependency\"",
        ViolationKind::Module => b"\"module\"",
        ViolationKind::Cycle => b"\"cycle\"",
        ViolationKind::Reachability => b"\"reachability\"",
        ViolationKind::Export => b"\"export\"",
        ViolationKind::File => b"\"file\"",
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use oxcruise_core::{
        CycleStep, DepKinds, Edge, EdgeId, Export, ExportFlags, ExportKind, Graph, Loc, Module,
        ModuleId, ModuleKind, ModuleSystem, Subject, UsedNames, Violation, ViolationLevel,
    };
    use oxcruise_graph::analyses::strongly_connected_all;
    use oxcruise_resolve::WorkspacePackage;

    use super::*;
    use crate::model::{StreamedResult, Totals};

    fn assert_matches_streamed_in_pool(report: &GraphReport<'_>, pool: Option<&rayon::ThreadPool>) {
        let scc = strongly_connected_all(report.graph);
        let streamed = StreamedResult::new(report, &scc);
        let mut expected = serde_json::to_vec_pretty(&streamed).unwrap();
        expected.push(b'\n');

        let mut actual = Vec::new();
        render_graph_pretty(report, &scc, pool, &mut actual).unwrap();

        if actual != expected {
            let exp_s = String::from_utf8_lossy(&expected);
            let act_s = String::from_utf8_lossy(&actual);
            for (line_no, (e, a)) in exp_s.lines().zip(act_s.lines()).enumerate() {
                assert_eq!(a, e, "first mismatch at line {}", line_no + 1);
            }
            assert_eq!(act_s, exp_s);
        }
    }

    fn assert_matches_streamed(report: &GraphReport<'_>) {
        assert_matches_streamed_in_pool(report, None);
    }

    #[test]
    fn empty_graph_matches_streamed() {
        let graph = Graph::build(vec![], vec![]);
        let report = GraphReport {
            graph: &graph,
            workspace: &[],
            root: Path::new("/tmp"),
            violations: &[],
            totals: Totals::default(),
            warnings: &[],
            stale_baseline: &[],
            scc_all: None,
            metrics: None,
            symbols: None,
        };
        assert_matches_streamed(&report);
    }

    #[test]
    fn rich_graph_all_fields_and_escaping_matches_streamed() {
        let workspace = vec![WorkspacePackage {
            name: "@acme/core\"pkg\\1".into(),
            dir: PathBuf::from("/tmp/packages/core"),
            rel_dir: "packages/core".into(),
        }];

        let mut m0 = Module::new("src/a.ts", ModuleKind::Local);
        m0.package = Some(0);
        m0.exports = vec![
            Export {
                name: "default".into(),
                kind: ExportKind::Local,
                is_type: false,
                from: None,
                imported: None,
                loc: Loc { line: 1, col: 0 },
                suppressed: vec![],
                members: vec![],
                used_in_file: false,
                duplicate_of: None,
                fix: None,
                flags: ExportFlags::empty(),
                tags: None,
            },
            Export {
                name: "MyType".into(),
                kind: ExportKind::Reexport,
                is_type: true,
                from: Some(ModuleId(1)),
                imported: Some("OrigType".into()),
                loc: Loc { line: 0, col: 0 },
                suppressed: vec![],
                members: vec![],
                used_in_file: false,
                duplicate_of: None,
                fix: None,
                flags: ExportFlags::empty(),
                tags: None,
            },
            Export {
                name: "*".into(),
                kind: ExportKind::Star,
                is_type: false,
                from: Some(ModuleId(1)),
                imported: None,
                loc: Loc { line: 5, col: 12 },
                suppressed: vec![],
                members: vec![],
                used_in_file: false,
                duplicate_of: None,
                fix: None,
                flags: ExportFlags::empty(),
                tags: None,
            },
            Export {
                name: "ns\"\\\n".into(),
                kind: ExportKind::Namespace,
                is_type: false,
                from: Some(ModuleId(2)),
                imported: Some("orig\t\r\x0b".into()),
                loc: Loc { line: 9, col: 4 },
                suppressed: vec![],
                members: vec![],
                used_in_file: false,
                duplicate_of: None,
                fix: None,
                flags: ExportFlags::empty(),
                tags: None,
            },
        ];

        let mut m1 = Module::new("src/b.ts", ModuleKind::Local);
        m1.parse_error = Some("unexpected token \"\\ \n\t\r\x0b café 🚀".into());

        let mut m2 = Module::new("src/orphan.ts", ModuleKind::Local);
        m2.not_followed = true;

        let m3 = Module::new("node:fs", ModuleKind::Builtin);
        let m4 = Module::new("lodash", ModuleKind::Package);
        let m5 = Module::new("missing-mod", ModuleKind::Unresolved);

        // Paths will be sorted by Graph::build:
        // 0: lodash
        // 1: missing-mod
        // 2: node:fs
        // 3: src/a.ts
        // 4: src/b.ts
        // 5: src/orphan.ts
        let edges = vec![
            // Self-edge on m0 (src/a.ts)
            Edge {
                from: ModuleId(0),
                to: ModuleId(0),
                specifier: "./a".into(),
                kinds: DepKinds::LOCAL | DepKinds::IMPORT,
                module_system: ModuleSystem::Esm,
                loc: Some(Loc { line: 1, col: 2 }),
                suppressed: vec![],
                used: UsedNames::All,
            },
            // Duplicate edges from m0 to m1 (different specifiers)
            Edge {
                from: ModuleId(0),
                to: ModuleId(1),
                specifier: "./b".into(),
                kinds: DepKinds::LOCAL | DepKinds::IMPORT | DepKinds::TYPE_ONLY,
                module_system: ModuleSystem::Esm,
                loc: Some(Loc { line: 2, col: 10 }),
                suppressed: vec![],
                used: UsedNames::Names(Box::from([Box::from("foo"), Box::from("bar\"baz")])),
            },
            Edge {
                from: ModuleId(0),
                to: ModuleId(1),
                specifier: "./b.ts".into(),
                kinds: DepKinds::empty(),
                module_system: ModuleSystem::Cjs,
                loc: None,
                suppressed: vec![],
                used: UsedNames::none(),
            },
            // Cycle edge back from m1 to m0
            Edge {
                from: ModuleId(1),
                to: ModuleId(0),
                specifier: "./a".into(),
                kinds: DepKinds::LOCAL | DepKinds::REQUIRE,
                module_system: ModuleSystem::Amd,
                loc: Some(Loc { line: 3, col: 0 }),
                suppressed: vec![],
                used: UsedNames::All,
            },
            // Builtin, package, unresolved
            Edge {
                from: ModuleId(0),
                to: ModuleId(3),
                specifier: "node:fs".into(),
                kinds: DepKinds::CORE | DepKinds::IMPORT,
                module_system: ModuleSystem::Tsd,
                loc: None,
                suppressed: vec![],
                used: UsedNames::All,
            },
            Edge {
                from: ModuleId(0),
                to: ModuleId(4),
                specifier: "lodash".into(),
                kinds: DepKinds::NPM | DepKinds::IMPORT,
                module_system: ModuleSystem::Esm,
                loc: None,
                suppressed: vec![],
                used: UsedNames::All,
            },
            Edge {
                from: ModuleId(0),
                to: ModuleId(5),
                specifier: "missing-mod".into(),
                kinds: DepKinds::UNKNOWN,
                module_system: ModuleSystem::Esm,
                loc: None,
                suppressed: vec![],
                used: UsedNames::All,
            },
        ];

        let graph = Graph::build(vec![m0, m1, m2, m3, m4, m5], edges);
        let a_id = graph
            .module_ids()
            .find(|&m| graph.module(m).path == "src/a.ts")
            .unwrap();
        let b_id = graph
            .module_ids()
            .find(|&m| graph.module(m).path == "src/b.ts")
            .unwrap();
        let ab_edge = graph
            .out_edge_ids(a_id)
            .find(|&e| graph.edge(e).to == b_id)
            .unwrap();
        let ba_edge = graph
            .out_edge_ids(b_id)
            .find(|&e| graph.edge(e).to == a_id)
            .unwrap();

        let violations = vec![
            // Cycle violation
            Violation {
                rule: "circular-dependencies".into(),
                level: ViolationLevel::Error,
                from: a_id,
                to: Some(b_id),
                edge: Some(ab_edge),
                message: "cycle \"a\" -> \"b\"\nline2".into(),
                loc: Some(Loc { line: 2, col: 10 }),
                path: vec![
                    CycleStep {
                        module: a_id,
                        edge: Some(ab_edge),
                    },
                    CycleStep {
                        module: b_id,
                        edge: Some(ba_edge),
                    },
                    CycleStep {
                        module: a_id,
                        edge: None,
                    },
                ],
                subject: Subject::Module,
                detail: None,
                fix: None,
            },
            // Dependency violation (no path)
            Violation {
                rule: "no-forbidden".into(),
                level: ViolationLevel::Warn,
                from: a_id,
                to: Some(b_id),
                edge: Some(ab_edge),
                message: "forbidden dep".into(),
                loc: None,
                path: vec![],
                subject: Subject::Module,
                detail: None,
                fix: None,
            },
            // Reachability violation (no edge, has path)
            Violation {
                rule: "no-reach".into(),
                level: ViolationLevel::Error,
                from: a_id,
                to: Some(b_id),
                edge: None,
                message: "reachable".into(),
                loc: Some(Loc { line: 7, col: 1 }),
                path: vec![
                    CycleStep {
                        module: a_id,
                        edge: Some(ab_edge),
                    },
                    CycleStep {
                        module: b_id,
                        edge: None,
                    },
                ],
                subject: Subject::Module,
                detail: None,
                fix: None,
            },
            // Module violation
            Violation::module("no-orphans", ViolationLevel::Warn, b_id, "orphan".into()),
            // Export violation
            Violation {
                rule: "unused-exports".into(),
                level: ViolationLevel::Warn,
                from: a_id,
                to: None,
                edge: None,
                message: "unused export".into(),
                loc: Some(Loc { line: 1, col: 0 }),
                path: vec![],
                subject: Subject::Export(0),
                detail: None,
                fix: None,
            },
            // File violation
            Violation {
                rule: "unused-dependencies".into(),
                level: ViolationLevel::Error,
                from: a_id,
                to: None,
                edge: None,
                message: "unused dep".into(),
                loc: None,
                path: vec![],
                subject: Subject::File("package.json".into()),
                detail: None,
                fix: None,
            },
            // Path violation (also maps to ViolationKind::File)
            Violation {
                rule: "folder-structure".into(),
                level: ViolationLevel::Error,
                from: a_id,
                to: None,
                edge: None,
                message: "bad path".into(),
                loc: None,
                path: vec![],
                subject: Subject::Path("src/bad\\dir".into()),
                detail: None,
                fix: None,
            },
        ];

        let warnings = vec![
            "warn 1".into(),
            "warn \"quoted\" \\ \t\n\r\x0b unicode: 日本語".into(),
        ];
        let stale = vec!["rule:a.ts".into(), "rule:b\"c.ts".into()];
        let used_fn = |m: ModuleId, idx: usize| graph.module(m).exports[idx].name == "default";

        // With symbols, metrics & staleBaseline
        let metrics: Vec<_> = graph
            .module_ids()
            .map(|m| oxcruise_graph::analyses::module_metrics(&graph, m))
            .collect();
        let report_with = GraphReport {
            graph: &graph,
            workspace: &workspace,
            root: Path::new("/tmp"),
            violations: &violations,
            totals: Totals {
                error: 4,
                warn: 3,
                suppressed: 2,
                baselined: 1,
            },
            warnings: &warnings,
            stale_baseline: &stale,
            scc_all: None,
            metrics: Some(&metrics),
            symbols: Some(&used_fn),
        };
        assert_matches_streamed(&report_with);

        // Without symbols, without metrics, without staleBaseline, without warnings
        let report_without = GraphReport {
            graph: &graph,
            workspace: &workspace,
            root: Path::new("/tmp"),
            violations: &violations,
            totals: Totals {
                error: 4,
                warn: 3,
                suppressed: 0,
                baselined: 0,
            },
            warnings: &[],
            stale_baseline: &[],
            scc_all: None,
            metrics: None,
            symbols: None,
        };
        assert_matches_streamed(&report_without);
    }

    #[test]
    fn large_graph_windowed_parallel_matches_streamed() {
        let count = 700usize;
        let mut modules = Vec::with_capacity(count);
        for i in 0..count {
            let mut m = Module::new(format!("src/mod_{i:04}.ts"), ModuleKind::Local);
            m.exports.push(Export {
                name: format!("fn_{i}"),
                kind: ExportKind::Local,
                is_type: i % 5 == 0,
                from: None,
                imported: None,
                loc: Loc {
                    line: (i as u32) + 1,
                    col: 0,
                },
                suppressed: vec![],
                members: vec![],
                used_in_file: false,
                duplicate_of: None,
                fix: None,
                flags: ExportFlags::empty(),
                tags: None,
            });
            modules.push(m);
        }
        let mut edges = Vec::with_capacity(count);
        for i in 0..count {
            let to = (i + 1) % count;
            edges.push(Edge {
                from: ModuleId(i as u32),
                to: ModuleId(to as u32),
                specifier: format!("./mod_{to:04}"),
                kinds: DepKinds::LOCAL | DepKinds::IMPORT,
                module_system: ModuleSystem::Esm,
                loc: Some(Loc { line: 1, col: 0 }),
                suppressed: vec![],
                used: UsedNames::Names(Box::from([Box::from(format!("fn_{to}"))])),
            });
        }
        let graph = Graph::build(modules, edges);

        let mut violations = Vec::with_capacity(count);
        for i in 0..count {
            let m = ModuleId(i as u32);
            let e = EdgeId(i as u32);
            let to = graph.edge(e).to;
            violations.push(Violation {
                rule: "test-rule".into(),
                level: if i % 2 == 0 {
                    ViolationLevel::Error
                } else {
                    ViolationLevel::Warn
                },
                from: m,
                to: Some(to),
                edge: Some(e),
                message: format!("violation {i}"),
                loc: Some(Loc { line: 1, col: 0 }),
                path: vec![],
                subject: Subject::Module,
                detail: None,
                fix: None,
            });
        }

        let used_fn = |m: ModuleId, _idx: usize| m.0.is_multiple_of(2);
        let report = GraphReport {
            graph: &graph,
            workspace: &[],
            root: Path::new("/tmp"),
            violations: &violations,
            totals: Totals::of(&violations, 0),
            warnings: &[],
            stale_baseline: &[],
            scc_all: None,
            metrics: None,
            symbols: Some(&used_fn),
        };

        // Test across 1, 2, and 4 threads to verify both sequential and windowed-parallel paths.
        for threads in [1, 2, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            assert_matches_streamed_in_pool(&report, Some(&pool));
        }
    }

    #[test]
    fn multi_window_pipeline_and_static_dep_kinds_match_streamed() {
        let count = 1200;
        let kind_variants = [
            DEP_LOCAL_IMPORT,
            DEP_LOCAL_TYPE_IMPORT,
            DEP_LOCAL_DYNAMIC_IMPORT,
            DEP_LOCAL_EXPORT,
            DEP_LOCAL_TYPE_EXPORT,
            DEP_LOCAL_REQUIRE,
            DEP_CORE_IMPORT,
            DEP_NPM_IMPORT,
            DepKinds::LOCAL | DepKinds::IMPORT | DepKinds::ALIASED,
        ];
        let mut modules = Vec::with_capacity(count);
        for i in 0..count {
            modules.push(Module::new(format!("src/m_{i:04}.ts"), ModuleKind::Local));
        }
        let mut edges = Vec::with_capacity(count);
        for i in 0..count {
            let to = (i + 1) % count;
            edges.push(Edge {
                from: ModuleId(i as u32),
                to: ModuleId(to as u32),
                specifier: format!("./m_{to:04}"),
                kinds: kind_variants[i % kind_variants.len()],
                module_system: ModuleSystem::Esm,
                loc: Some(Loc {
                    line: (i as u32) + 1,
                    col: (i % 120) as u32,
                }),
                suppressed: vec![],
                used: UsedNames::All,
            });
        }
        let graph = Graph::build(modules, edges);
        let violations: Vec<Violation> = (0..count)
            .map(|i| Violation {
                rule: "test-rule".into(),
                level: ViolationLevel::Error,
                from: ModuleId(i as u32),
                to: Some(ModuleId(((i + 1) % count) as u32)),
                edge: Some(EdgeId(i as u32)),
                message: format!("violation {i}"),
                loc: Some(Loc {
                    line: (i as u32) + 1,
                    col: 0,
                }),
                path: vec![],
                subject: Subject::Module,
                detail: None,
                fix: None,
            })
            .collect();
        let report = GraphReport {
            graph: &graph,
            workspace: &[],
            root: Path::new("/tmp"),
            violations: &violations,
            totals: Totals::of(&violations, 0),
            warnings: &[],
            stale_baseline: &[],
            scc_all: None,
            metrics: None,
            symbols: None,
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        assert_matches_streamed_in_pool(&report, Some(&pool));
    }

    #[test]
    fn write_u32_and_write_usize_match_display() {
        for n in [
            0u32,
            1,
            9,
            10,
            42,
            99,
            100,
            101,
            999,
            1000,
            12345,
            999_999,
            u32::MAX,
        ] {
            let mut buf = Vec::new();
            write_u32(&mut buf, n);
            assert_eq!(String::from_utf8(buf).unwrap(), n.to_string());
        }
        for n in [
            0usize,
            1,
            9,
            10,
            42,
            99,
            100,
            999,
            1000,
            12345,
            999_999,
            usize::MAX,
        ] {
            let mut buf = Vec::new();
            write_usize(&mut buf, n);
            assert_eq!(String::from_utf8(buf).unwrap(), n.to_string());
        }
    }
}
