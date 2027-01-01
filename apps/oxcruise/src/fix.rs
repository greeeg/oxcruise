//! `--fix`, `--fix-dry-run`, and `--fix-dangerously`: apply the repairs that rules attach to their violations.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oxcruise_core::{DepSection, FixKind, Violation};
use rustc_hash::{FxHashMap, FxHashSet};

static TMP_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn resolve_write_target(path: &Path) -> std::io::Result<PathBuf> {
    const MAX_SYMLINK_HOPS: usize = 40;
    let mut cur = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = std::fs::read_link(&cur)?;
                cur = if link.is_absolute() {
                    link
                } else {
                    cur.parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                };
            }
            Ok(_) => return Ok(cur),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cur),
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "too many levels of symbolic links",
    ))
}

#[derive(Clone, Default)]
struct FileMeta {
    perms: Option<std::fs::Permissions>,
    #[cfg(unix)]
    owner: Option<(u32, u32)>,
}

impl FileMeta {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            perms: Some(meta.permissions()),
            #[cfg(unix)]
            owner: {
                use std::os::unix::fs::MetadataExt as _;
                Some((meta.uid(), meta.gid()))
            },
        }
    }
}

/// Atomically write `bytes` to `path` by writing to a sibling temporary file in the same
/// directory and renaming it into place, preserving existing permissions, ownership, and symlink
/// targets. If writing or renaming fails, any temporary file is cleaned up and any existing file
/// at `path` remains intact.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    write_atomic_with_meta(path, bytes, None)
}

fn write_atomic_with_meta(
    path: &Path,
    bytes: &[u8],
    explicit_meta: Option<FileMeta>,
) -> Result<(), std::io::Error> {
    let target = resolve_write_target(path)?;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let target_meta = explicit_meta.or_else(|| {
        std::fs::metadata(&target)
            .ok()
            .map(|m| FileMeta::from_metadata(&m))
    });
    let pid = std::process::id();
    let mut last_err = None;
    let mut tmp_path = PathBuf::new();
    let mut file = None;
    for _ in 0..64 {
        let seq = TMP_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".oxcruise-tmp-{pid}-{seq}"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if target_meta.is_some() {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(f) => {
                tmp_path = candidate;
                file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    let mut file = match file {
        Some(f) => f,
        None => {
            return Err(last_err.unwrap_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "could not allocate temporary file",
                )
            }));
        }
    };
    let res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.flush()?;
        if let Some(meta) = target_meta {
            #[cfg(unix)]
            if let Some((target_uid, target_gid)) = meta.owner {
                use std::os::unix::fs::MetadataExt as _;
                let tmp_meta = file.metadata()?;
                let uid = (target_uid != tmp_meta.uid()).then_some(target_uid);
                let gid = (target_gid != tmp_meta.gid()).then_some(target_gid);
                if uid.is_some() || gid.is_some() {
                    std::os::unix::fs::fchown(&file, uid, gid)?;
                }
            }
            if let Some(perms) = meta.perms {
                #[cfg(unix)]
                file.set_permissions(perms)?;
                #[cfg(not(unix))]
                let _ = file.set_permissions(perms);
            }
        }
        drop(file);
        std::fs::rename(&tmp_path, &target)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    res
}

/// Maximum number of analyze + fix passes before stopping.
pub(crate) const MAX_FIX_PASSES: usize = 5;

/// Controls how fixes are selected and applied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FixOptions {
    /// Compute fixes in memory without modifying or deleting any files on disk.
    pub dry_run: bool,
    /// Allow `FixKind::Dangerous` fixes (such as deleting files reported by `unused-modules`).
    pub dangerous: bool,
}

/// A violation list split into what was repaired and what is left.
pub(crate) struct Applied {
    pub remaining: Vec<Violation>,
    pub fixed: Vec<Violation>,
    /// Normalized relative paths of files modified (or planned for editing in dry-run mode).
    pub modified_files: FxHashSet<String>,
    /// Normalized relative paths of files deleted (or planned for deletion in dry-run mode).
    pub deleted_files: FxHashSet<String>,
}

/// Normalize a project-relative fix target path, rejecting absolute paths, drive prefixes, and
/// `..` segments that escape the project root.
pub(crate) fn normalize_rel_target(file: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in file.split(['/', '\\']) {
        match seg {
            "" | "." => {
                if parts.is_empty() && (file.starts_with('/') || file.starts_with('\\')) {
                    return None;
                }
            }
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() || parts[0].ends_with(':') {
        return None;
    }
    Some(parts.join("/"))
}

struct StagedEdit {
    start: u32,
    end: u32,
    replacement: String,
    check_asi: bool,
}

type Edits = Vec<StagedEdit>;

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes)
}

/// Recompute non-overlapping JSON comma-removal byte ranges for a subset of `unused-packages`
/// entries in `package.json`, so `--baseline --fix` produces valid JSON even when a subset of
/// unused entries in a section is baselined.
fn recompute_package_json_edits(text: &str, details: &[&str]) -> Option<Edits> {
    let targets: FxHashSet<&str> = details.iter().copied().collect();
    let members = oxcruise_resolve::scan_dependency_members(text);
    if members.is_empty() {
        return None;
    }
    let unused: Vec<bool> = members
        .iter()
        .map(|(sec, name, _, _)| {
            let key = format!("{}:{name}", sec.as_str());
            targets.contains(key.as_str())
        })
        .collect();
    if !unused.iter().any(|&u| u) {
        return None;
    }
    let mut edits: Edits = vec![];
    for section in DepSection::ALL {
        let idxs: Vec<usize> = (0..members.len())
            .filter(|&i| members[i].0 == section)
            .collect();
        let last_kept = idxs.iter().rposition(|&i| !unused[i]);
        for (pos, &i) in idxs.iter().enumerate() {
            if !unused[i] {
                continue;
            }
            let (s, e) = match (last_kept, pos.checked_sub(1)) {
                (Some(kept), _) if pos < kept => (members[i].2, members[idxs[pos + 1]].2),
                (_, Some(prev)) => (members[idxs[prev]].3, members[i].3),
                (_, None) => (members[i].2, members[i].3),
            };
            if e > s {
                edits.push(StagedEdit {
                    start: s as u32,
                    end: e as u32,
                    replacement: String::new(),
                    check_asi: false,
                });
            }
        }
    }
    edits.sort_unstable_by_key(|e| e.start);
    Some(edits)
}

fn is_js_ts_file(file: &str) -> bool {
    matches!(
        Path::new(file).extension().and_then(|e| e.to_str()),
        Some("js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts")
    )
}

/// Last significant (non-whitespace, non-comment) byte in `slice`, scanning backwards.
/// Handles trailing whitespace, `/* ... */` block comments, and `// ...` line comments.
fn prev_significant_byte(slice: &[u8]) -> Option<u8> {
    let mut i = slice.len();
    while i > 0 {
        // Skip whitespace.
        while i > 0 && slice[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        if i == 0 {
            return None;
        }
        // Skip block comment ending at `i`. Block comments do not nest in JS, so stop if an
        // earlier `*/` appears before `/*` (e.g. a regex literal like `/foo*/` after a comment).
        if i >= 2 && slice[i - 2] == b'*' && slice[i - 1] == b'/' {
            let mut j = i - 2;
            let mut found = None;
            while j >= 2 {
                if slice[j - 2] == b'/' && slice[j - 1] == b'*' {
                    found = Some(j - 2);
                    break;
                }
                if slice[j - 2] == b'*' && slice[j - 1] == b'/' {
                    break;
                }
                j -= 1;
            }
            if let Some(open) = found {
                i = open;
                continue;
            }
        }
        // Check if `i - 1` lies inside a `//` line comment on its line.
        let line_start = slice[..i]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |nl| nl + 1);
        if let Some(comment_pos) = find_line_comment_start(&slice[line_start..i]) {
            i = line_start + comment_pos;
            continue;
        }
        return Some(slice[i - 1]);
    }
    None
}

/// Find the byte offset of an unquoted `//` on a single line slice, if any.
fn find_line_comment_start(line: &[u8]) -> Option<usize> {
    let mut i = 0;
    let mut quote: u8 = 0;
    while i < line.len() {
        let b = line[i];
        if quote != 0 {
            if b == b'\\' && i + 1 < line.len() {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' | b'`' => {
                quote = b;
                i += 1;
            }
            b'/' if line.get(i + 1) == Some(&b'/') => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// First significant (non-whitespace, non-comment) byte in the kept text starting at `from`,
/// skipping any subsequent empty-replacement edits. Also returns the number of leading entries in
/// `remaining_edits` skipped before reaching that byte (or EOF) so consecutive empty edits can
/// reuse the lookahead result in O(1) amortized time.
fn next_significant_byte_after(
    bytes: &[u8],
    from: usize,
    remaining_edits: &[StagedEdit],
) -> (Option<u8>, usize) {
    let mut pos = from;
    let mut edit_idx = 0usize;
    loop {
        while edit_idx < remaining_edits.len()
            && remaining_edits[edit_idx].replacement.is_empty()
            && (remaining_edits[edit_idx].start as usize) <= pos
        {
            pos = pos.max(remaining_edits[edit_idx].end as usize);
            edit_idx += 1;
        }
        let limit = remaining_edits
            .get(edit_idx)
            .map_or(bytes.len(), |e| (e.start as usize).min(bytes.len()));
        while pos < limit {
            let b = bytes[pos];
            if b.is_ascii_whitespace() {
                pos += 1;
                continue;
            }
            if b == b'/' && bytes.get(pos + 1) == Some(&b'/') {
                pos += 2;
                while pos < limit && bytes[pos] != b'\n' {
                    pos += 1;
                }
                continue;
            }
            if b == b'/' && bytes.get(pos + 1) == Some(&b'*') {
                pos += 2;
                while pos + 1 < limit && !(bytes[pos] == b'*' && bytes[pos + 1] == b'/') {
                    pos += 1;
                }
                pos = (pos + 2).min(limit);
                continue;
            }
            return (Some(b), edit_idx);
        }
        if edit_idx < remaining_edits.len() {
            if !remaining_edits[edit_idx].replacement.is_empty() {
                let byte = remaining_edits[edit_idx]
                    .replacement
                    .bytes()
                    .find(|b| !b.is_ascii_whitespace());
                return (byte, edit_idx);
            }
            pos = remaining_edits[edit_idx].end as usize;
            edit_idx += 1;
        } else {
            return (None, edit_idx);
        }
    }
}

fn is_asi_continuation_byte(b: u8) -> bool {
    matches!(b, b'(' | b'[' | b'`' | b'/' | b'+' | b'-')
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn needs_asi_semicolon(
    removed: &[u8],
    out_so_far: &[u8],
    bytes: &[u8],
    edit_idx: usize,
    edit_end: usize,
    edits: &[StagedEdit],
    lookahead_cache: &mut (usize, Option<u8>),
) -> bool {
    let trimmed = removed.trim_ascii_start();
    if !trimmed.starts_with(b"export")
        || trimmed.get(6).is_some_and(|&b| is_ident_byte(b))
        || (removed.len() == trimmed.len() && out_so_far.last().is_some_and(|&b| is_ident_byte(b)))
    {
        return false;
    }
    let remaining_edits = &edits[edit_idx + 1..];
    // Fast reject for keyword-only removals (e.g. `export ` before `const`/`function`/`class`)
    // where the next kept byte cannot start an ASI continuation.
    let next_limit = remaining_edits
        .first()
        .map_or(bytes.len(), |e| (e.start as usize).min(bytes.len()));
    if edit_end < next_limit {
        let b = bytes[edit_end];
        if !b.is_ascii_whitespace() && !is_asi_continuation_byte(b) {
            return false;
        }
    }
    // Check the kept predecessor before scanning ahead across remaining edits.
    let Some(prev) = prev_significant_byte(out_so_far) else {
        return false;
    };
    if matches!(prev, b';' | b'{') {
        return false;
    }
    let next = if edit_idx < lookahead_cache.0 {
        lookahead_cache.1
    } else {
        let (byte, skipped) = next_significant_byte_after(bytes, edit_end, remaining_edits);
        *lookahead_cache = (edit_idx + 1 + skipped, byte);
        byte
    };
    next.is_some_and(is_asi_continuation_byte)
}

#[cfg(test)]
fn apply_edits(bytes: &[u8], file: &str, edits: &[StagedEdit]) -> Result<Vec<u8>, String> {
    apply_edits_inner(bytes, file, edits, is_js_ts_file(file))
}

fn apply_edits_inner(
    bytes: &[u8],
    file: &str,
    edits: &[StagedEdit],
    check_asi: bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut cursor = 0usize;
    let mut lookahead_cache: (usize, Option<u8>) = (0, None);
    for (idx, edit) in edits.iter().enumerate() {
        let (s, e) = (edit.start as usize, edit.end as usize);
        if s > e {
            return Err(format!(
                "invalid fix edit on {file}: start offset {s} exceeds end offset {e}"
            ));
        }
        if s < cursor {
            return Err(format!(
                "invalid fix edit on {file}: overlapping or out-of-order range {s}..{e}"
            ));
        }
        if e > bytes.len() {
            return Err(format!("{file} changed since it was read; run again"));
        }
        out.extend_from_slice(&bytes[cursor..s]);
        if edit.check_asi
            && edit.replacement.is_empty()
            && check_asi
            && needs_asi_semicolon(
                &bytes[s..e],
                &out,
                bytes,
                idx,
                e,
                edits,
                &mut lookahead_cache,
            )
        {
            out.push(b';');
        } else {
            out.extend_from_slice(edit.replacement.as_bytes());
        }
        cursor = e;
    }
    out.extend_from_slice(&bytes[cursor..]);
    Ok(out)
}

fn write_target_identity(root: &Path, norm: &str) -> PathBuf {
    let path = root.join(norm);
    if let Ok(canon) = std::fs::canonicalize(&path) {
        return canon;
    }
    // Fall back to resolving symlinks (handling missing targets) or the joined path;
    // Phase 1 will report any read error cleanly.
    resolve_write_target(&path).unwrap_or(path)
}

fn is_deletable_file_type(ft: std::fs::FileType) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt as _;
        ft.is_file() || ft.is_symlink_file()
    }
    #[cfg(not(windows))]
    {
        ft.is_file() || ft.is_symlink()
    }
}

enum DeletedBackup {
    File {
        file: String,
        path: PathBuf,
        bytes: Vec<u8>,
        meta: Option<FileMeta>,
    },
    #[cfg(any(unix, windows))]
    Symlink {
        file: String,
        path: PathBuf,
        target: PathBuf,
    },
}

fn rollback_writes(
    staged_writes: &[(String, PathBuf, Vec<u8>, Vec<u8>)],
    written: &[usize],
    errors: &mut Vec<String>,
) {
    for &prev in written.iter().rev() {
        let (prev_file, prev_path, prev_orig, prev_new) = &staged_writes[prev];
        match std::fs::read(prev_path) {
            Ok(current) if current == *prev_new => {
                if let Err(e) = write_atomic(prev_path, prev_orig) {
                    errors.push(format!("{prev_file} ({e})"));
                }
            }
            Ok(_) => {}
            Err(e) => {
                errors.push(format!("{prev_file} (cannot verify before restore: {e})"));
            }
        }
    }
}

fn rollback_deletes(backups: &[DeletedBackup], errors: &mut Vec<String>) {
    for backup in backups.iter().rev() {
        match backup {
            DeletedBackup::File {
                file,
                path: del_path,
                bytes: orig,
                meta,
            } => match std::fs::symlink_metadata(del_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if let Err(e) = write_atomic_with_meta(del_path, orig, meta.clone()) {
                        errors.push(format!("{file} ({e})"));
                    }
                }
                Ok(_) => {}
                Err(e) => errors.push(format!("{file} ({e})")),
            },
            #[cfg(any(unix, windows))]
            DeletedBackup::Symlink {
                file,
                path: del_path,
                target,
            } => match std::fs::symlink_metadata(del_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    #[cfg(unix)]
                    let res = std::os::unix::fs::symlink(target, del_path);
                    #[cfg(windows)]
                    let res = std::os::windows::fs::symlink_file(target, del_path);
                    if let Err(e) = res {
                        errors.push(format!("{file} ({e})"));
                    }
                }
                Ok(_) => {}
                Err(e) => errors.push(format!("{file} ({e})")),
            },
        }
    }
}

fn format_batch_error(primary: String, rollback_errs: &[String]) -> String {
    if rollback_errs.is_empty() {
        primary
    } else {
        format!(
            "{primary}; rollback failed for {}",
            rollback_errs.join("; ")
        )
    }
}

/// Apply the eligible fixes of `violations`, in order. A fix is applied whole or not at all: when
/// one of its edits overlaps an edit already accepted, its violation stays and the next pass
/// repairs it. Each file is written (or deleted) at most once.
#[cfg(test)]
pub(crate) fn apply(
    root: &Path,
    violations: Vec<Violation>,
    opts: FixOptions,
) -> Result<Applied, String> {
    apply_where(root, violations, opts, |_| true)
}

struct AcceptedTarget {
    primary_file: String,
    aliases: Vec<String>,
    edits: Edits,
}

/// Like [`apply`], but only applies fixes whose target file satisfies `allow_file`.
pub(crate) fn apply_where(
    root: &Path,
    violations: Vec<Violation>,
    opts: FixOptions,
    mut allow_file: impl FnMut(&str) -> bool,
) -> Result<Applied, String> {
    // Accepted edits per canonical write target, kept sorted by start offset and non-overlapping,
    // so a symlink path and its target share one buffer and cannot overwrite each other.
    let mut accepted: FxHashMap<PathBuf, AcceptedTarget> = FxHashMap::default();
    let mut target_cache: FxHashMap<String, PathBuf> = FxHashMap::default();
    let mut planned_deletes: FxHashSet<String> = FxHashSet::default();
    let mut eligible: Vec<(usize, Violation, String)> = Vec::new();
    let (mut remaining, mut fixed) = (vec![], vec![]);
    for (idx, v) in violations.into_iter().enumerate() {
        let Some(fix) = &v.fix else {
            remaining.push((idx, v));
            continue;
        };
        if fix.kind == FixKind::Dangerous && !opts.dangerous {
            remaining.push((idx, v));
            continue;
        }
        if !fix.delete_file && fix.edits.is_empty() {
            remaining.push((idx, v));
            continue;
        }
        let Some(norm) = normalize_rel_target(&fix.file) else {
            return Err(format!(
                "refusing to fix path outside project root: {}",
                fix.file
            ));
        };
        if !allow_file(&norm) {
            remaining.push((idx, v));
            continue;
        }
        if fix.delete_file {
            planned_deletes.insert(norm.clone());
        }
        eligible.push((idx, v, norm));
    }

    // Canonical targets of non-symlink files scheduled for deletion so edits through a symlink
    // pointing to a file being deleted are also deferred.
    let mut planned_delete_targets: FxHashSet<PathBuf> = FxHashSet::default();
    for del in &planned_deletes {
        let path = root.join(del);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.file_type().is_symlink())
            && let Ok(canon) = std::fs::canonicalize(&path)
        {
            planned_delete_targets.insert(canon);
        }
    }

    let mut deleted: FxHashSet<String> = FxHashSet::default();
    for (idx, v, norm) in eligible {
        let fix = v.fix.as_ref().expect("eligible violation has a fix");
        if fix.delete_file {
            if deleted.insert(norm) {
                fixed.push((idx, v));
            } else {
                remaining.push((idx, v));
            }
            continue;
        }
        // Skip text edits to files scheduled for deletion in this pass.
        if planned_deletes.contains(&norm) {
            remaining.push((idx, v));
            continue;
        }
        let target = target_cache
            .entry(norm.clone())
            .or_insert_with(|| write_target_identity(root, &norm))
            .clone();
        if planned_delete_targets.contains(&target) {
            remaining.push((idx, v));
            continue;
        }
        let taken = accepted.get(&target).map(|a| &a.edits);
        let clashes = fix.edits.iter().enumerate().any(|(i, &(s, e, _))| {
            let overlaps_taken = taken.is_some_and(|t| {
                let pos = t.partition_point(|e2| e2.start < e);
                pos > 0 && s < t[pos - 1].end
            });
            overlaps_taken
                || fix
                    .edits
                    .iter()
                    .enumerate()
                    .any(|(j, &(s2, e2, _))| i != j && s < e2 && s2 < e)
        });
        if clashes {
            remaining.push((idx, v));
        } else {
            let check_asi = v.rule == "unused-exports";
            let entry = accepted.entry(target).or_insert_with(|| AcceptedTarget {
                primary_file: norm.clone(),
                aliases: Vec::new(),
                edits: Vec::new(),
            });
            if norm < entry.primary_file {
                entry.primary_file = norm.clone();
            }
            if !entry.aliases.iter().any(|a| a == &norm) {
                entry.aliases.push(norm);
            }
            for edit in &fix.edits {
                let pos = entry.edits.partition_point(|e2| e2.start < edit.0);
                entry.edits.insert(
                    pos,
                    StagedEdit {
                        start: edit.0,
                        end: edit.1,
                        replacement: edit.2.clone(),
                        check_asi,
                    },
                );
            }
            fixed.push((idx, v));
        }
    }

    let mut files: Vec<_> = accepted.into_iter().collect();
    files.sort_by(|a, b| a.1.primary_file.cmp(&b.1.primary_file));
    let mut modified_files: FxHashSet<String> = FxHashSet::default();
    let mut skipped_files: FxHashSet<String> = FxHashSet::default();
    // Phase 1: read and compute all modified file buffers in memory before touching disk.
    let mut staged_writes: Vec<(String, PathBuf, Vec<u8>, Vec<u8>)> =
        Vec::with_capacity(files.len());
    for (target_path, entry) in files {
        let file = entry.primary_file;
        let bytes = std::fs::read(&target_path).map_err(|e| format!("cannot read {file}: {e}"))?;
        let has_bom = bytes.starts_with(UTF8_BOM);
        let check_asi = target_path.to_str().is_some_and(is_js_ts_file)
            || entry.aliases.iter().any(|f| is_js_ts_file(f));
        let mut out = apply_edits_inner(&bytes, &file, &entry.edits, check_asi)?;
        if has_bom && !out.starts_with(UTF8_BOM) {
            let mut with_bom = Vec::with_capacity(UTF8_BOM.len() + out.len());
            with_bom.extend_from_slice(UTF8_BOM);
            with_bom.extend_from_slice(&out);
            out = with_bom;
        }
        // When `--baseline --fix` filters out a subset of `unused-packages` edits in a section
        // where every dependency was unused, applying only a subset can leave a stray/missing
        // comma. Recompute comma-removal ranges from the post-baseline violation subset.
        let is_pkg_json = target_path.file_name().is_some_and(|n| n == "package.json")
            || entry.aliases.iter().any(|f| {
                Path::new(f)
                    .file_name()
                    .is_some_and(|n| n == "package.json")
            });
        if is_pkg_json && serde_json::from_slice::<serde::de::IgnoredAny>(strip_bom(&out)).is_err()
        {
            let pkg_details: Vec<&str> = fixed
                .iter()
                .filter(|(_, v)| {
                    v.rule == "unused-packages"
                        && v.fix
                            .as_ref()
                            .and_then(|f| normalize_rel_target(&f.file))
                            .is_some_and(|n| entry.aliases.iter().any(|a| a == &n))
                })
                .filter_map(|(_, v)| v.detail.as_deref())
                .collect();
            let recomputed = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| recompute_package_json_edits(text, &pkg_details))
                .and_then(|new_edits| apply_edits_inner(&bytes, &file, &new_edits, false).ok())
                .map(|mut new_out| {
                    if has_bom && !new_out.starts_with(UTF8_BOM) {
                        let mut with_bom = Vec::with_capacity(UTF8_BOM.len() + new_out.len());
                        with_bom.extend_from_slice(UTF8_BOM);
                        with_bom.extend_from_slice(&new_out);
                        new_out = with_bom;
                    }
                    new_out
                })
                .filter(|new_out| {
                    serde_json::from_slice::<serde::de::IgnoredAny>(strip_bom(new_out)).is_ok()
                });
            if let Some(new_out) = recomputed {
                out = new_out;
            } else {
                skipped_files.extend(entry.aliases);
                continue;
            }
        }
        modified_files.extend(entry.aliases);
        if !opts.dry_run {
            staged_writes.push((file, target_path, bytes, out));
        }
    }

    // Phase 2: persist staged edits atomically and perform deletions with stateless rollback
    // if any write, backup, or deletion fails mid-batch.
    if !opts.dry_run {
        let mut written_indices: Vec<usize> = Vec::with_capacity(staged_writes.len());
        for (idx, (file, path, _, new_bytes)) in staged_writes.iter().enumerate() {
            if let Err(e) = write_atomic(path, new_bytes) {
                let mut rollback_errs = Vec::new();
                rollback_writes(&staged_writes, &written_indices, &mut rollback_errs);
                return Err(format_batch_error(
                    format!("cannot write {file}: {e}"),
                    &rollback_errs,
                ));
            }
            written_indices.push(idx);
        }
        let mut to_delete: Vec<&String> = deleted.iter().collect();
        to_delete.sort();
        let mut deleted_backups: Vec<DeletedBackup> = Vec::with_capacity(to_delete.len());
        for file in to_delete {
            let path = root.join(file);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    let mut rollback_errs = Vec::new();
                    rollback_deletes(&deleted_backups, &mut rollback_errs);
                    rollback_writes(&staged_writes, &written_indices, &mut rollback_errs);
                    return Err(format_batch_error(
                        format!("cannot remove {file}: {e}"),
                        &rollback_errs,
                    ));
                }
            };
            let file_type = meta.file_type();
            if !is_deletable_file_type(file_type) {
                let mut rollback_errs = Vec::new();
                rollback_deletes(&deleted_backups, &mut rollback_errs);
                rollback_writes(&staged_writes, &written_indices, &mut rollback_errs);
                return Err(format_batch_error(
                    format!("cannot remove {file}: not a regular file or symlink"),
                    &rollback_errs,
                ));
            }
            #[cfg(any(unix, windows))]
            let backup_res = if file_type.is_symlink() {
                std::fs::read_link(&path).map(|target| DeletedBackup::Symlink {
                    file: file.clone(),
                    path: path.clone(),
                    target,
                })
            } else {
                std::fs::read(&path).map(|bytes| DeletedBackup::File {
                    file: file.clone(),
                    path: path.clone(),
                    bytes,
                    meta: Some(FileMeta::from_metadata(&meta)),
                })
            };
            #[cfg(not(any(unix, windows)))]
            let backup_res = std::fs::read(&path).map(|bytes| DeletedBackup::File {
                file: file.clone(),
                path: path.clone(),
                bytes,
                meta: Some(FileMeta::from_metadata(&meta)),
            });
            let backup = match backup_res {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    let mut rollback_errs = Vec::new();
                    rollback_deletes(&deleted_backups, &mut rollback_errs);
                    rollback_writes(&staged_writes, &written_indices, &mut rollback_errs);
                    return Err(format_batch_error(
                        format!("cannot back up {file} before removal: {e}"),
                        &rollback_errs,
                    ));
                }
            };
            if let Err(e) = std::fs::remove_file(&path) {
                let mut rollback_errs = Vec::new();
                rollback_deletes(&deleted_backups, &mut rollback_errs);
                rollback_writes(&staged_writes, &written_indices, &mut rollback_errs);
                return Err(format_batch_error(
                    format!("cannot remove {file}: {e}"),
                    &rollback_errs,
                ));
            }
            deleted_backups.push(backup);
        }
    }
    if !skipped_files.is_empty() {
        let mut kept_fixed = Vec::with_capacity(fixed.len());
        for (idx, v) in fixed {
            if v.fix
                .as_ref()
                .and_then(|f| normalize_rel_target(&f.file))
                .is_some_and(|n| skipped_files.contains(&n))
            {
                remaining.push((idx, v));
            } else {
                kept_fixed.push((idx, v));
            }
        }
        fixed = kept_fixed;
    }
    remaining.sort_unstable_by_key(|(idx, _)| *idx);
    Ok(Applied {
        remaining: remaining.into_iter().map(|(_, v)| v).collect(),
        fixed: fixed.into_iter().map(|(_, v)| v).collect(),
        modified_files,
        deleted_files: deleted,
    })
}

#[cfg(test)]
mod tests {
    use oxcruise_core::{Fix, ModuleId, ViolationLevel};

    use super::*;

    fn violation(file: &str, edits: &[(u32, u32)]) -> Violation {
        let mut v = Violation::module("r", ViolationLevel::Error, ModuleId(0), "m".into());
        v.fix = Some(Fix::safe(
            file.into(),
            edits.iter().map(|&(s, e)| (s, e, String::new())).collect(),
        ));
        v
    }

    #[test]
    fn edits_apply_back_to_front_and_overlaps_wait_for_the_next_run() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "0123456789").unwrap();
        std::fs::write(dir.join("b.ts"), "abcdef").unwrap();
        let mut plain = Violation::module("r", ViolationLevel::Warn, ModuleId(0), "no fix".into());
        plain.fix = None;
        let applied = apply(
            &dir,
            vec![
                violation("a.ts", &[(6, 8)]),
                violation("a.ts", &[(1, 3)]),
                violation("a.ts", &[(2, 4)]), // overlaps the previous one
                violation("b.ts", &[(0, 1), (4, 6)]),
                plain,
            ],
            FixOptions::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.ts")).unwrap(), "034589");
        assert_eq!(std::fs::read_to_string(dir.join("b.ts")).unwrap(), "bcd");
        assert_eq!(applied.fixed.len(), 3);
        assert_eq!(applied.remaining.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dry_run_and_dangerous_flags_gate_writes_and_deletions() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-opts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(dir.join("dead.ts"), "export const y = 2;\n").unwrap();

        let mut del = Violation::module(
            "unused-modules",
            ViolationLevel::Warn,
            ModuleId(1),
            "unused".into(),
        );
        del.fix = Some(Fix::delete_file("dead.ts".into()));

        // Plain --fix: skips dangerous delete, applies safe edit? Test dry_run first:
        let dry = apply(
            &dir,
            vec![violation("a.ts", &[(0, 7)]), del.clone()],
            FixOptions {
                dry_run: true,
                dangerous: true,
            },
        )
        .unwrap();
        assert_eq!(dry.fixed.len(), 2);
        assert_eq!(dry.remaining.len(), 0);
        // Nothing touched on disk.
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ts")).unwrap(),
            "export const x = 1;\n"
        );
        assert!(dir.join("dead.ts").exists());

        // Safe --fix: skips dangerous delete.
        let safe = apply(&dir, vec![del.clone()], FixOptions::default()).unwrap();
        assert_eq!(safe.fixed.len(), 0);
        assert_eq!(safe.remaining.len(), 1);
        assert!(dir.join("dead.ts").exists());

        // --fix-dangerously: deletes dead.ts.
        let dang = apply(
            &dir,
            vec![del],
            FixOptions {
                dry_run: false,
                dangerous: true,
            },
        )
        .unwrap();
        assert_eq!(dang.fixed.len(), 1);
        assert!(!dir.join("dead.ts").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_non_deletion_fixes_and_disallowed_targets_stay_remaining() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-filter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(dir.join("b.ts"), "export const y = 2;\n").unwrap();

        let empty_fix = violation("a.ts", &[]);
        let mut disallowed_del = Violation::module(
            "unused-modules",
            ViolationLevel::Warn,
            ModuleId(1),
            "unused".into(),
        );
        disallowed_del.fix = Some(Fix::delete_file("b.ts".into()));

        let applied = apply_where(
            &dir,
            vec![
                empty_fix,
                violation("b.ts", &[(0, 7)]),
                disallowed_del,
                violation("a.ts", &[(0, 7)]),
            ],
            FixOptions {
                dry_run: false,
                dangerous: true,
            },
            |file| file == "a.ts",
        )
        .unwrap();

        assert_eq!(applied.fixed.len(), 1);
        assert_eq!(applied.remaining.len(), 3);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ts")).unwrap(),
            "const x = 1;\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("b.ts")).unwrap(),
            "export const y = 2;\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_paths_outside_project_root_and_prioritizes_deletes() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-safety-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dead.ts"), "export const y = 2;\n").unwrap();

        // Traversal and absolute paths are rejected for both edits and deletions.
        for bad in ["../escape.ts", "/tmp/abs-escape.ts"] {
            let err_edit = apply(&dir, vec![violation(bad, &[(0, 1)])], FixOptions::default())
                .err()
                .expect("must reject edit outside root");
            assert!(err_edit.contains("outside project root"), "{err_edit}");

            let mut bad_del =
                Violation::module("acme/del", ViolationLevel::Error, ModuleId(0), "bad".into());
            bad_del.fix = Some(Fix::delete_file(bad.into()));
            let err_del = apply(
                &dir,
                vec![bad_del],
                FixOptions {
                    dry_run: true,
                    dangerous: true,
                },
            )
            .err()
            .expect("must reject delete outside root");
            assert!(err_del.contains("outside project root"), "{err_del}");
        }

        // Delete takes priority even when an edit on the same file appears earlier.
        let mut del = Violation::module(
            "unused-modules",
            ViolationLevel::Warn,
            ModuleId(0),
            "unused".into(),
        );
        del.fix = Some(Fix::delete_file("dead.ts".into()));
        let applied = apply(
            &dir,
            vec![violation("./dead.ts", &[(0, 7)]), del],
            FixOptions {
                dry_run: true,
                dangerous: true,
            },
        )
        .unwrap();
        assert_eq!(applied.fixed.len(), 1);
        assert_eq!(applied.fixed[0].rule, "unused-modules");
        assert!(applied.deleted_files.contains("dead.ts"));

        // Inverted edit ranges (`start > end`) return an error instead of panicking.
        let inv = apply(
            &dir,
            vec![violation("dead.ts", &[(5, 2)])],
            FixOptions::default(),
        )
        .err()
        .expect("must reject inverted edit");
        assert!(inv.contains("start offset 5 exceeds end offset 2"), "{inv}");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preserves_utf8_bom_on_package_json_and_source_fixes() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-bom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pkg_text = "\u{FEFF}{\n  \"dependencies\": {\n    \"keep\": \"^1\",\n    \"dead\": \"^1\"\n  }\n}\n";
        std::fs::write(dir.join("package.json"), pkg_text).unwrap();
        let members = oxcruise_resolve::scan_dependency_members(pkg_text);
        assert_eq!(members.len(), 2);
        let keep_end = members[0].3 as u32;
        let dead_end = members[1].3 as u32;

        let mut pkg_v = Violation::module(
            "unused-packages",
            ViolationLevel::Error,
            ModuleId(0),
            "unused".into(),
        );
        pkg_v.detail = Some(std::borrow::Cow::Borrowed("dependencies:dead"));
        pkg_v.fix = Some(Fix::safe(
            "package.json".into(),
            vec![(keep_end, dead_end, String::new())],
        ));

        let ts_text = "\u{FEFF}export const x = 1;\n";
        std::fs::write(dir.join("a.ts"), ts_text).unwrap();
        let ts_v = violation("a.ts", &[(3, 10)]);

        let applied = apply(&dir, vec![pkg_v, ts_v], FixOptions::default()).unwrap();
        assert_eq!(applied.fixed.len(), 2);
        assert!(applied.remaining.is_empty());

        let pkg_after = std::fs::read(dir.join("package.json")).unwrap();
        assert!(pkg_after.starts_with(UTF8_BOM));
        let parsed: serde_json::Value =
            serde_json::from_slice(strip_bom(&pkg_after)).expect("valid JSON");
        assert!(parsed["dependencies"].get("keep").is_some());
        assert!(parsed["dependencies"].get("dead").is_none());

        let ts_after = std::fs::read(dir.join("a.ts")).unwrap();
        assert_eq!(ts_after, b"\xEF\xBB\xBFconst x = 1;\n");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn asi_semicolon_keeps_statements_separate_when_removing_export_statement() {
        let export_edit = |start: u32, end: u32| StagedEdit {
            start,
            end,
            replacement: String::new(),
            check_asi: true,
        };

        let src = "const a = 1\nconst x = foo\nexport { a }\n(bar).forEach(fn)\n";
        let start = src.find("export { a }").unwrap() as u32;
        let end = start + "export { a }".len() as u32;
        let out = apply_edits(src.as_bytes(), "a.ts", &[export_edit(start, end)]).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "const a = 1\nconst x = foo\n;\n(bar).forEach(fn)\n"
        );

        // Consecutive removed export statements emit only one `;`.
        let src2 = "const a = 1\nconst b = 2\nconst x = foo\nexport { a }\nexport { b }\n[1].forEach(fn)\n";
        let s1 = src2.find("export { a }").unwrap() as u32;
        let e1 = s1 + "export { a }".len() as u32;
        let s2 = src2.find("export { b }").unwrap() as u32;
        let e2 = s2 + "export { b }".len() as u32;
        let out2 = apply_edits(
            src2.as_bytes(),
            "a.ts",
            &[export_edit(s1, e1), export_edit(s2, e2)],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out2).unwrap(),
            "const a = 1\nconst b = 2\nconst x = foo\n;\n\n[1].forEach(fn)\n"
        );

        // Semicolon-terminated predecessor needs no extra `;`.
        let src3 = "const a = 1;\nconst x = foo;\nexport { a }\n(bar)()\n";
        let s3 = src3.find("export { a }").unwrap() as u32;
        let e3 = s3 + "export { a }".len() as u32;
        let out3 = apply_edits(src3.as_bytes(), "a.ts", &[export_edit(s3, e3)]).unwrap();
        assert_eq!(
            String::from_utf8(out3).unwrap(),
            "const a = 1;\nconst x = foo;\n\n(bar)()\n"
        );

        // Keyword-only `export ` strip never inserts `;`.
        let src4 = "const x = foo\nexport const a = 1\n";
        let s4 = src4.find("export ").unwrap() as u32;
        let e4 = s4 + "export ".len() as u32;
        let out4 = apply_edits(src4.as_bytes(), "a.ts", &[export_edit(s4, e4)]).unwrap();
        assert_eq!(
            String::from_utf8(out4).unwrap(),
            "const x = foo\nconst a = 1\n"
        );

        // Regex literal ending in `*/` (with or without an earlier block comment) is not mistaken
        // for a block-comment close, so `;` is still inserted before `(() => {})()`.
        for prefix in [
            "const a = 1;\nconst x = /foo*/\n",
            "/* header */\nconst a = 1;\nconst x = /foo*/\n",
        ] {
            let src = format!("{prefix}export {{ a }}\n(() => {{}})()\n");
            let s = src.find("export { a }").unwrap() as u32;
            let e = s + "export { a }".len() as u32;
            let out = String::from_utf8(
                apply_edits(src.as_bytes(), "a.ts", &[export_edit(s, e)]).unwrap(),
            )
            .unwrap();
            assert_eq!(out, format!("{prefix};\n(() => {{}})()\n"));
        }

        // Line comment ending with `*/` does not skip back across the preceding semicolon.
        let src5 = "const a = 1; // note */\nexport { a }\n(bar)()\n";
        let s5 = src5.find("export { a }").unwrap() as u32;
        let e5 = s5 + "export { a }".len() as u32;
        let out5 = apply_edits(src5.as_bytes(), "a.ts", &[export_edit(s5, e5)]).unwrap();
        assert_eq!(
            String::from_utf8(out5).unwrap(),
            "const a = 1; // note */\n\n(bar)()\n"
        );

        // Many consecutive removed export statements stay O(n) and preserve exact output both
        // when the predecessor ends with `;` and when it does not.
        use std::fmt::Write as _;
        for (prefix, expect_semi) in [("const a = foo;\n", false), ("const a = foo\n", true)] {
            let mut src = String::from(prefix);
            let mut edits = Vec::new();
            for i in 0..200 {
                let s = src.len() as u32;
                let _ = writeln!(src, "export {{ a as a{i} }};");
                let e = (src.len() - 1) as u32;
                edits.push(export_edit(s, e));
            }
            src.push_str("(bar)()\n");
            let out =
                String::from_utf8(apply_edits(src.as_bytes(), "a.ts", &edits).unwrap()).unwrap();
            let expected = format!(
                "{prefix}{}{}(bar)()\n",
                if expect_semi { ";" } else { "" },
                "\n".repeat(200),
            );
            assert_eq!(out, expected);
        }

        // Substring `export` inside an identifier never triggers ASI insertion even with check_asi.
        let ident_src = "reexport(value);\n";
        let out_ident = apply_edits(ident_src.as_bytes(), "a.ts", &[export_edit(2, 8)]).unwrap();
        assert_eq!(String::from_utf8(out_ident).unwrap(), "re(value);\n");
    }

    #[test]
    fn asi_semicolon_only_applies_to_unused_exports_not_plugin_edits() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plugin.ts"), "reexport(value);\n").unwrap();
        let src_export = "const a = 1\nconst x = foo\nexport { a }\n(bar)()\n";
        std::fs::write(dir.path().join("plugin_export.ts"), src_export).unwrap();
        std::fs::write(dir.path().join("builtin_export.ts"), src_export).unwrap();

        let s = src_export.find("export { a }").unwrap() as u32;
        let e = s + "export { a }".len() as u32;

        let mut plugin_ident = Violation::module(
            "acme/rename",
            ViolationLevel::Warn,
            ModuleId(0),
            "rename".into(),
        );
        plugin_ident.fix = Some(Fix::safe("plugin.ts".into(), vec![(2, 8, String::new())]));

        let mut plugin_export = Violation::module(
            "acme/custom",
            ViolationLevel::Warn,
            ModuleId(1),
            "custom".into(),
        );
        plugin_export.fix = Some(Fix::safe(
            "plugin_export.ts".into(),
            vec![(s, e, String::new())],
        ));

        let mut builtin_export = Violation::module(
            "unused-exports",
            ViolationLevel::Warn,
            ModuleId(2),
            "unused".into(),
        );
        builtin_export.fix = Some(Fix::safe(
            "builtin_export.ts".into(),
            vec![(s, e, String::new())],
        ));

        let applied = apply(
            dir.path(),
            vec![plugin_ident, plugin_export, builtin_export],
            FixOptions::default(),
        )
        .unwrap();
        assert_eq!(applied.fixed.len(), 3);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("plugin.ts")).unwrap(),
            "re(value);\n",
            "plugin identifier edit must preserve literal replacement semantics"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("plugin_export.ts")).unwrap(),
            "const a = 1\nconst x = foo\n\n(bar)()\n",
            "unrelated plugin edits must not have `;` injected"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("builtin_export.ts")).unwrap(),
            "const a = 1\nconst x = foo\n;\n(bar)()\n",
            "unused-exports removals still receive ASI semicolon protection"
        );
    }

    #[cfg(unix)]
    #[test]
    fn batch_rollback_restores_previous_files_when_a_later_write_fails() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(dir.path().join("a.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(locked.join("b.ts"), "export const b = 2;\n").unwrap();
        // Make `locked` read-only so creating the atomic temp file next to `locked/b.ts` fails
        // after `a.ts` has already been written.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        let res = apply(
            dir.path(),
            vec![
                violation("a.ts", &[(0, 7)]),
                violation("locked/b.ts", &[(0, 7)]),
            ],
            FixOptions::default(),
        );
        // Restore directory permissions before assertions/cleanup.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(res.is_err(), "expected write to read-only dir to fail");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.ts")).unwrap(),
            "export const a = 1;\n",
            "a.ts must be rolled back to its original contents"
        );
        assert_eq!(
            std::fs::read_to_string(locked.join("b.ts")).unwrap(),
            "export const b = 2;\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_preserves_symlinks_and_delete_rollback_preserves_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        // 1. Symlink destination: write_atomic updates the target and keeps the symlink intact.
        let target = dir.path().join("real-baseline.json");
        let link = dir.path().join("baseline.json");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_atomic(&link, b"new").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink must remain a symlink"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 2. Delete rollback restores file permissions and symlink type.
        let private = dir.path().join("a-private.ts");
        std::fs::write(&private, "export const secret = 1;\n").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();

        let sym_del = dir.path().join("b-link.ts");
        std::os::unix::fs::symlink("a-private.ts", &sym_del).unwrap();

        let locked = dir.path().join("z-locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("cant-del.ts"), "export const z = 1;\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        let make_del = |f: &str| {
            let mut v = Violation::module(
                "unused-modules",
                ViolationLevel::Warn,
                ModuleId(0),
                "unused".into(),
            );
            v.fix = Some(Fix::delete_file(f.into()));
            v
        };
        let res = apply(
            dir.path(),
            vec![
                make_del("a-private.ts"),
                make_del("b-link.ts"),
                make_del("z-locked/cant-del.ts"),
            ],
            FixOptions {
                dry_run: false,
                dangerous: true,
            },
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(res.is_err(), "expected delete in read-only dir to fail");
        assert_eq!(
            std::fs::read_to_string(&private).unwrap(),
            "export const secret = 1;\n"
        );
        assert_eq!(
            std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o600,
            "restored private file must keep 0600 permissions"
        );
        assert!(
            std::fs::symlink_metadata(&sym_del)
                .unwrap()
                .file_type()
                .is_symlink(),
            "restored symlink must stay a symlink"
        );
        assert_eq!(
            std::fs::read_link(&sym_del).unwrap(),
            PathBuf::from("a-private.ts")
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_delete_target_aborts_before_removal_and_rolls_back() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let edited = dir.path().join("a.ts");
        let unreadable = dir.path().join("b-unreadable.ts");
        std::fs::write(&edited, "export const a = 1;\n").unwrap();
        std::fs::write(&unreadable, "export const secret = 2;\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();

        let mut del = Violation::module(
            "unused-modules",
            ViolationLevel::Warn,
            ModuleId(1),
            "unused".into(),
        );
        del.fix = Some(Fix::delete_file("b-unreadable.ts".into()));

        let res = apply(
            dir.path(),
            vec![violation("a.ts", &[(0, 7)]), del],
            FixOptions {
                dry_run: false,
                dangerous: true,
            },
        );
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();

        let err = res
            .err()
            .expect("expected unreadable deletion target to fail backup");
        assert!(err.contains("cannot back up b-unreadable.ts"), "{err}");
        assert!(
            unreadable.exists(),
            "unreadable file must not be deleted when backup fails"
        );
        assert_eq!(
            std::fs::read_to_string(&edited).unwrap(),
            "export const a = 1;\n",
            "earlier write must be rolled back when delete backup fails"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rollback_reports_failed_restores_with_affected_paths() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let ro = dir.path().join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        let written_path = ro.join("a.ts");
        let deleted_path = ro.join("b.ts");
        let symlink_path = ro.join("c.ts");
        std::fs::write(&written_path, b"new").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();

        let staged = vec![(
            "ro/a.ts".to_string(),
            written_path,
            b"orig".to_vec(),
            b"new".to_vec(),
        )];
        let backups = vec![
            DeletedBackup::File {
                file: "ro/b.ts".to_string(),
                path: deleted_path,
                bytes: b"deleted-orig".to_vec(),
                meta: None,
            },
            DeletedBackup::Symlink {
                file: "ro/c.ts".to_string(),
                path: symlink_path,
                target: PathBuf::from("a.ts"),
            },
        ];
        let mut errs = Vec::new();
        rollback_deletes(&backups, &mut errs);
        rollback_writes(&staged, &[0], &mut errs);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();

        let msg = format_batch_error("cannot remove z.ts: boom".into(), &errs);
        assert!(msg.contains("rollback failed for"), "{msg}");
        assert!(msg.contains("ro/a.ts"), "{msg}");
        assert!(msg.contains("ro/b.ts"), "{msg}");
        assert!(msg.contains("ro/c.ts"), "{msg}");
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_delete_target_is_rejected_without_blocking_and_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let edited = dir.path().join("a.ts");
        let deleted_first = dir.path().join("b-del.ts");
        let fifo = dir.path().join("c-pipe");
        std::fs::write(&edited, "export const a = 1;\n").unwrap();
        std::fs::write(&deleted_first, "export const b = 2;\n").unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should be available on unix");
        assert!(status.success(), "mkfifo failed");

        let make_del = |f: &str| {
            let mut v = Violation::module(
                "acme/del",
                ViolationLevel::Warn,
                ModuleId(1),
                "unused".into(),
            );
            v.fix = Some(Fix::delete_file(f.into()));
            v
        };

        let res = apply(
            dir.path(),
            vec![
                violation("a.ts", &[(0, 7)]),
                make_del("b-del.ts"),
                make_del("c-pipe"),
            ],
            FixOptions {
                dry_run: false,
                dangerous: true,
            },
        );
        let err = res
            .err()
            .expect("expected FIFO deletion target to fail without blocking");
        assert!(
            err.contains("cannot remove c-pipe: not a regular file or symlink"),
            "{err}"
        );
        assert!(
            std::fs::symlink_metadata(&fifo).is_ok(),
            "FIFO must remain untouched"
        );
        assert_eq!(
            std::fs::read_to_string(&edited).unwrap(),
            "export const a = 1;\n",
            "earlier write must be rolled back"
        );
        assert_eq!(
            std::fs::read_to_string(&deleted_first).unwrap(),
            "export const b = 2;\n",
            "earlier deletion must be rolled back"
        );
    }

    #[cfg(unix)]
    #[test]
    fn aliased_symlink_edits_combine_compatible_and_defer_overlapping() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("b.ts");
        let link = dir.path().join("a.ts");
        std::fs::write(&real, "abc").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let make_replace = |file: &str, s: u32, e: u32, rep: &str| {
            let mut v =
                Violation::module("acme/edit", ViolationLevel::Warn, ModuleId(0), "m".into());
            v.fix = Some(Fix::safe(file.into(), vec![(s, e, rep.into())]));
            v
        };

        // Compatible edits across symlink and target merge into one buffer (`AbC`).
        let applied = apply(
            dir.path(),
            vec![
                make_replace("a.ts", 0, 1, "A"),
                make_replace("b.ts", 2, 3, "C"),
            ],
            FixOptions::default(),
        )
        .unwrap();
        assert_eq!(applied.fixed.len(), 2);
        assert!(applied.remaining.is_empty());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "AbC");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink must stay intact"
        );
        assert!(applied.modified_files.contains("a.ts"));
        assert!(applied.modified_files.contains("b.ts"));

        // Overlapping edits across symlink and target defer the second edit instead of losing one.
        std::fs::write(&real, "abc").unwrap();
        let applied2 = apply(
            dir.path(),
            vec![
                make_replace("a.ts", 0, 2, "AB"),
                make_replace("b.ts", 1, 3, "BC"),
            ],
            FixOptions::default(),
        )
        .unwrap();
        assert_eq!(applied2.fixed.len(), 1);
        assert_eq!(applied2.remaining.len(), 1);
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "ABc");

        // Edit through a symlink whose target is scheduled for deletion is deferred.
        std::fs::write(&real, "abc").unwrap();
        let mut del = Violation::module(
            "unused-modules",
            ViolationLevel::Warn,
            ModuleId(1),
            "unused".into(),
        );
        del.fix = Some(Fix::delete_file("b.ts".into()));
        let applied3 = apply(
            dir.path(),
            vec![make_replace("a.ts", 0, 1, "A"), del],
            FixOptions {
                dry_run: false,
                dangerous: true,
            },
        )
        .unwrap();
        assert_eq!(applied3.fixed.len(), 1);
        assert_eq!(applied3.remaining.len(), 1);
        assert!(!real.exists());
    }
}
