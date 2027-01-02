//! Data model shared by every oxcruise crate. No I/O lives here.

mod file_tree;
mod graph;
mod jsonc;
mod kinds;
mod loc;
mod symbols;
mod violation;

pub use file_tree::{FileTree, FolderId, base_name, parent_path};
pub use graph::{EDGE_FLAG_TYPE_ONLY, Edge, EdgeId, Graph, Module, ModuleId, ModuleKind};
pub use jsonc::strip_jsonc;
pub use kinds::{DepKinds, KIND_NAMES, ModuleSystem, kinds_typescript};
pub use loc::{LineIndex, Loc, Span, utf8_col};
pub use symbols::{
    DeclaredDep, DeclaredManifest, DepSection, Export, ExportFlags, ExportKind, ExportMember,
    MemberKind, ToolConfigFact, UsedNames, bare_package_name, bare_package_name_str,
};
pub use violation::{CycleStep, Fix, FixKind, Subject, Violation, ViolationLevel};
