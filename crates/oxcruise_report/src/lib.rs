//! Output formats. Every reporter renders one owned [`CruiseResult`] or streams directly
//! from a [`Graph`](oxcruise_core::Graph) via [`render_graph`].

mod format;
mod model;
mod reporters;

pub use format::{OutputFormat, ParseFormatError};
pub use model::{
    CruiseResult, CycleHop, DepOut, EdgeAnnotations, ExportOut, ExportUsed, GraphReport,
    MetricsOut, ModuleOut, NamesOut, RESULT_VERSION, RuleRef, Summary, Totals, ViolationKind,
    ViolationOut, edge_annotations, violation_outs,
};
pub use reporters::{
    ExternalReporters, ReporterOptions, render, render_graph, render_graph_in_pool,
};
