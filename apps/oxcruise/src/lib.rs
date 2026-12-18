//! The oxcruise command line, as a library so the napi build can reuse the same runner.

#[cfg(feature = "allocator")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod affected;
mod args;
mod baseline;
mod config_io;
mod fix;
mod git_diff;
mod init;
pub mod js_plugins;
mod migrate;
mod options;
mod result;
mod rules_list;
#[cfg(all(feature = "napi", target_pointer_width = "64"))]
mod run;
mod runner;

pub use args::Cli;
pub use result::CliRunResult;
pub use runner::{Analysis, CliRunner};
