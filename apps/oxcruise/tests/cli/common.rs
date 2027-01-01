use std::path::{Path, PathBuf};
use std::process::Command;

use oxcruise::{CliRunResult, CliRunner};

pub(crate) fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/monorepo")
        .canonicalize()
        .unwrap()
}

pub(crate) fn unused_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unused")
}

pub(crate) fn folder_structure_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/folder-structure")
}

pub(crate) struct Out {
    pub result: CliRunResult,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) fn run_in(cwd: &Path, args: &[&str]) -> Out {
    let (mut out, mut err) = (vec![], vec![]);
    let result = CliRunner::new(args.iter().map(std::string::ToString::to_string).collect())
        .with_cwd(cwd.to_path_buf())
        .run(&mut out, &mut err);
    // Replace the canonical path first: on macOS the raw temp dir (`/var/...`) is a
    // suffix of the canonical one (`/private/var/...`), and output may use either.
    let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let scrub = |b: Vec<u8>| {
        String::from_utf8(b)
            .unwrap()
            .replace(canonical.to_str().unwrap(), "<cwd>")
            .replace(cwd.to_str().unwrap(), "<cwd>")
            // Windows joins with `\`; snapshots are recorded with `/`.
            .replace("<cwd>\\", "<cwd>/")
            .lines()
            .filter(|l| !l.starts_with("finished in"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    Out {
        result,
        stdout: scrub(out),
        stderr: scrub(err),
    }
}

pub(crate) fn run(args: &[&str]) -> Out {
    run_in(&fixture(), args)
}

/// Snapshot name derived from the arguments, e.g. `packages_-f_github`.
pub(crate) fn name(args: &[&str]) -> String {
    args.join("_").replace(['/', '*', ' '], "-")
}

/// Asserts an insta snapshot stored in `apps/oxcruise/tests/snapshots/cli__<name>.snap`.
pub(crate) fn assert_cli_snapshot(snap_name: &str, value: impl AsRef<str>) {
    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path("../snapshots");
    settings.set_prepend_module_to_snapshot(false);
    settings.set_snapshot_suffix("");
    settings.bind(|| {
        insta::assert_snapshot!(format!("cli__{snap_name}"), value.as_ref());
    });
}

pub(crate) fn snap(args: &[&str]) -> Out {
    let o = run(args);
    assert_cli_snapshot(
        &name(args),
        format!(
            "exit: {}\n--- stdout\n{}\n--- stderr\n{}",
            o.result.code(),
            o.stdout,
            o.stderr
        ),
    );
    o
}

pub(crate) fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    for (p, c) in files {
        let path = d.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, c).unwrap();
    }
    d
}

pub(crate) fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

pub(crate) fn report(o: &Out) -> String {
    format!(
        "exit: {}\n--- stdout\n{}\n--- stderr\n{}",
        o.result.code(),
        o.stdout,
        o.stderr
    )
}

pub(crate) fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

pub(crate) fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    git(dir, &["branch", "-M", "main"]);
}

pub(crate) fn extract_viz_data(html: &str) -> serde_json::Value {
    let prefix = "globalThis.OXCRUISE_DATA = JSON.parse('";
    let start = html.find(prefix).expect("inline OXCRUISE_DATA") + prefix.len();
    let end = html[start..]
        .find("');</script>")
        .expect("end of OXCRUISE_DATA");
    let raw = &html[start..start + end];
    let unescaped = raw
        .replace("\\u2028", "\u{2028}")
        .replace("\\u2029", "\u{2029}")
        .replace("\\u003c", "<")
        .replace("\\'", "'")
        .replace("\\\\", "\\");
    serde_json::from_str(&unescaped).expect("valid VizData JSON")
}
