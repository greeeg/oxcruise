//! What modules export, which names their importers use, and what `package.json` declares.
//!
//! Filled only when a rule, plugin or output asks for symbols; empty otherwise.

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

use crate::{Loc, ModuleId};

bitflags! {
    /// `JSDoc` visibility/ignore tags attached to an exported declaration (1 byte).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct ExportFlags: u8 {
        const PUBLIC     = 1 << 0;
        const INTERNAL   = 1 << 1;
        const IGNORE     = 1 << 2;
        const ALPHA      = 1 << 3;
        const BETA       = 1 << 4;
        const DEPRECATED = 1 << 5;
    }
}

impl Serialize for ExportFlags {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.bits().serialize(s)
    }
}

impl<'de> Deserialize<'de> for ExportFlags {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::from_bits_truncate(u8::deserialize(d)?))
    }
}

/// The names an importer uses from the module an edge points to.
///
/// A dotted name is a member of an export: `ns.a` for a namespace import only used as `ns.a`,
/// `E.X` for an enum only used as `E.X`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsedNames {
    /// Anything (the import cannot be narrowed, or it is not a static ES import).
    #[default]
    All,
    Names(Box<[Box<str>]>),
}

impl UsedNames {
    pub fn none() -> Self {
        Self::Names(Box::default())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportKind {
    /// `export const a`, `export { a }`, `export default x`
    Local,
    /// `export { a as b } from "x"`
    Reexport,
    /// `export * from "x"`
    Star,
    /// `export * as ns from "x"`
    Namespace,
}

/// Whether an [`ExportMember`] belongs to an exported enum or a TypeScript namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberKind {
    Enum,
    Namespace,
}

/// A member of an exported enum or TypeScript namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportMember {
    pub name: String,
    pub kind: MemberKind,
    pub loc: Loc,
    /// Rules silenced for this member by a comment; `"*"` means all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Export {
    /// The name importers use (`default` for the default export, `*` for `export *`).
    pub name: String,
    pub kind: ExportKind,
    pub is_type: bool,
    /// Module a re-export reads from.
    pub from: Option<ModuleId>,
    /// Name read from `from` (`a` in `export { a as b } from "x"`).
    pub imported: Option<String>,
    pub loc: Loc,
    /// Rules silenced for this export by a comment; `"*"` means all.
    pub suppressed: Vec<String>,
    pub members: Vec<ExportMember>,
    /// The exported binding is also referenced elsewhere in its own file.
    pub used_in_file: bool,
    /// Earlier export of the same binding under another name.
    pub duplicate_of: Option<String>,
    /// Byte range to delete to remove the export from its file, when that is safe.
    #[serde(default)]
    pub fix: Option<(u32, u32)>,
    /// Built-in `JSDoc` tags (`@public`, `@internal`, `@ignore`, `@alpha`, `@beta`, `@deprecated`).
    #[serde(default)]
    pub flags: ExportFlags,
    /// Custom `JSDoc` tags (without leading `@`) matched from `ExtractOptions::custom_jsdoc_tags`.
    /// Boxed behind `Option` so projects without custom tags pay only 8 bytes per export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Box<Vec<String>>>,
}

/// A dependency section in `package.json`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum DepSection {
    Dependencies,
    DevDependencies,
    PeerDependencies,
    OptionalDependencies,
}

impl DepSection {
    pub const ALL: [Self; 4] = [
        Self::Dependencies,
        Self::DevDependencies,
        Self::PeerDependencies,
        Self::OptionalDependencies,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dependencies => "dependencies",
            Self::DevDependencies => "devDependencies",
            Self::PeerDependencies => "peerDependencies",
            Self::OptionalDependencies => "optionalDependencies",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredDep {
    pub name: String,
    pub section: DepSection,
    /// Position of the `"name": "range"` member in package.json.
    pub loc: Loc,
    /// Byte range of that member (without a trailing comma), for `--fix`.
    pub range: (u32, u32),
    /// Peer dependencies of the installed package, which count as used when it is.
    pub peers: Vec<String>,
    /// Binary command names from the installed package's `bin` field.
    #[serde(default)]
    pub bins: Vec<String>,
    /// Whether the package's `package.json` was found in `node_modules` or the workspace.
    #[serde(default)]
    pub installed: bool,
}

/// Entry points and packages discovered statically from a tool configuration file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolConfigFact {
    /// Convention name in `conventions.json` (for example `"vite"`, `"jest"`).
    pub convention: String,
    /// File paths or globs relative to the manifest's directory (no leading `./`).
    pub entries: Vec<String>,
    /// Package names referenced by the tool configuration.
    pub packages: Vec<String>,
    /// Binary command names invoked by the tool configuration (for example `vercel.json` commands).
    #[serde(default)]
    pub bins: Vec<String>,
}

/// One `package.json` that owns modules of the graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredManifest {
    /// Path of the package.json relative to the cruise root.
    pub rel_path: String,
    /// Directory of the package.json relative to the cruise root (`""` for the root).
    pub rel_dir: String,
    pub name: Option<String>,
    pub deps: Vec<DeclaredDep>,
    /// Every package name this manifest declares in any section.
    pub declared: Vec<String>,
    /// Files the manifest publishes as its public interface (`main`, `module`, scalar `browser`,
    /// `types`, `bin`, `exports`), relative to its directory without a leading `./`. May contain `*`.
    pub entry_files: Vec<String>,
    /// Local replacement paths declared in an object `"browser"` map (`{ "./a.js": "./b.js" }`),
    /// relative to the manifest's directory without a leading `./`. Kept reachable for dead-code
    /// analysis without exposing them as public package interface entries.
    #[serde(default)]
    pub browser_entries: Vec<String>,
    /// Whether a runtime entry field (`main`, `module`, scalar `browser`, or `exports` — excluding
    /// `source`, `bin`, `types`, and `typings`) points directly to a TypeScript source file.
    #[serde(default)]
    pub has_ts_runtime_entry: bool,
    /// `outDir` and `rootDir` of the `tsconfig.json` next to it, to map those files back to source.
    pub out_dir: Option<String>,
    pub root_dir: Option<String>,
    /// Binary command names invoked in this manifest's `scripts`.
    #[serde(default)]
    pub script_bins: Vec<String>,
    /// Package names loaded via script flags (for example `node -r dotenv/config`).
    #[serde(default)]
    pub script_packages: Vec<String>,
    /// Entries and packages extracted from tool config files beside this manifest.
    #[serde(default)]
    pub tool_configs: Vec<ToolConfigFact>,
}

/// Extract bare npm package name as a zero-allocation slice (`@scope/pkg/sub` -> `@scope/pkg`,
/// `pkg/sub` -> `pkg`).
pub fn bare_package_name_str(spec: &str) -> Option<&str> {
    let spec = spec.trim();
    if spec.is_empty()
        || spec.starts_with(['.', '/', '~', '$', '#', '-'])
        || spec.contains(':')
        || spec.contains('\\')
    {
        return None;
    }
    if let Some(rest) = spec.strip_prefix('@') {
        let first_slash = rest.find('/')?;
        let scope = &rest[..first_slash];
        let after = &rest[first_slash + 1..];
        let pkg_end = after.find('/').unwrap_or(after.len());
        let pkg = &after[..pkg_end];
        if scope.is_empty() || pkg.is_empty() {
            return None;
        }
        Some(&spec[..1 + first_slash + 1 + pkg_end])
    } else {
        let end = spec.find('/').unwrap_or(spec.len());
        let pkg = &spec[..end];
        (!pkg.is_empty()).then_some(pkg)
    }
}

/// Extract bare npm package name (`@scope/pkg/sub` -> `@scope/pkg`, `pkg/sub` -> `pkg`).
pub fn bare_package_name(spec: &str) -> Option<String> {
    bare_package_name_str(spec).map(str::to_string)
}
