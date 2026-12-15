//! The site that `oxcruise --visualize` writes: a compact data file plus a prebuilt viewer.

mod data;
mod site;

pub use data::{
    VIZ_VERSION, VizAffected, VizContext, VizData, VizLayers, VizLayersInput, VizWorkspacePackage,
};
pub use site::{data_script, write_site, write_site_with};
