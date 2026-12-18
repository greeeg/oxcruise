//! The self-contained HTML report that `oxcruise --visualize` writes.

mod data;
mod site;

pub use data::{
    VIZ_VERSION, VizContext, VizData, VizDiff, VizDiffInput, VizLayers, VizLayersInput,
    VizPackageChange, VizPackageRequirement, VizRemovedEdge, VizRemovedModule,
    VizResolvedViolation, VizWorkspacePackage,
};
pub use site::{
    data_script, render_html, write_html, write_html_from_graph, write_html_from_result,
};
