//! Standalone binary. With the `napi` feature this crate is built as a Node addon instead
//! (see `run.rs`), and the binary is only a stub: it must not reference the library, because
//! napi symbols only exist inside a running Node process.

#[cfg(not(feature = "napi"))]
fn main() {
    use std::io::Write;

    let result = oxcruise::CliRunner::new(std::env::args().skip(1).collect())
        .with_fast_exit(true)
        .run_stdio();
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(i32::from(result.code()));
}

#[cfg(feature = "napi")]
fn main() {
    eprintln!(
        "this oxcruise was built as a Node addon (feature `napi`); install the npm package or build without that feature"
    );
    std::process::exit(2);
}
