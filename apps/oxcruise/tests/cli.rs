#![expect(clippy::unwrap_used)]

mod cli {
    mod affected;
    mod baseline;
    pub(crate) mod common;
    mod config_and_modes;
    mod diff;
    mod fix;
    mod formats;
    mod rules_e2e;
    mod visualize;
    mod workspace;
}
