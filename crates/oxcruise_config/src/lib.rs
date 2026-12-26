//! The oxcruise configuration model and everything needed to get one from disk.

mod config;
mod loader;
mod merge;

pub use config::*;
pub use loader::{
    ConfigError, ConfigLoader, JsConfigLoader, LoadedConfig, NodeSubprocessLoader, discover,
};
pub use oxcruise_core::strip_jsonc;
