use std::io::{self, Write};

use oxcruise_core::{DepKinds, Graph, ModuleKind};

use crate::CruiseResult;

/// One `from -> to` line per dependency, with the kinds that are not obvious.
pub(super) fn render(result: &CruiseResult, out: &mut dyn Write) -> io::Result<()> {
    for m in result
        .modules
        .iter()
        .filter(|m| m.kind == ModuleKind::Local)
    {
        for d in &m.dependencies {
            write_line(&m.path, &d.to, d.kinds, out)?;
        }
    }
    Ok(())
}

pub(super) fn render_graph(graph: &Graph, out: &mut dyn Write) -> io::Result<()> {
    for m in graph.module_ids() {
        let module = graph.module(m);
        if module.kind != ModuleKind::Local {
            continue;
        }
        for e in graph.out_edges(m) {
            write_line(&module.path, &graph.module(e.to).path, e.kinds, out)?;
        }
    }
    Ok(())
}

fn write_line(from: &str, to: &str, kinds: DepKinds, out: &mut dyn Write) -> io::Result<()> {
    let type_only = kinds.contains(DepKinds::TYPE_ONLY);
    let dynamic = kinds.contains(DepKinds::DYNAMIC_IMPORT);
    match (type_only, dynamic) {
        (false, false) => writeln!(out, "{from} -> {to}"),
        (true, false) => writeln!(out, "{from} -> {to} [type-only]"),
        (false, true) => writeln!(out, "{from} -> {to} [dynamic-import]"),
        (true, true) => writeln!(out, "{from} -> {to} [type-only dynamic-import]"),
    }
}
