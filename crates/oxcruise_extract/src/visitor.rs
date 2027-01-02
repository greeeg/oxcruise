use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_span::GetSpan;
use oxc_syntax::module_record::{
    ExportExportName, ExportImportName, ExportLocalName, ImportImportName, ModuleRecord,
};
use oxc_syntax::scope::ScopeFlags;
use oxcruise_core::{DepKinds, ExportMember, MemberKind, ModuleSystem};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::facts::{ExportFact, ExportKind, FactsBuilder, ImportFact, UsedRefs};
use crate::shift;

/// ES module imports and exports, taken from oxc's `ModuleRecord`.
pub(crate) fn collect_module_record(
    record: &ModuleRecord<'_>,
    offset: u32,
    b: &mut FactsBuilder<'_>,
) {
    b.has_module_syntax |= record.has_module_syntax;

    // statement start -> (entries, type-only entries). A statement whose every
    // specifier is `type` (`import { type A, type B } from "x"`) is type-only
    // even though the statement itself has no `type` keyword.
    let has_non_type_occ = record
        .requested_modules
        .values()
        .any(|occs| occs.iter().any(|occ| !occ.is_type));
    let any_type = has_non_type_occ
        && (record.import_entries.iter().any(|e| e.is_type)
            || record
                .indirect_export_entries
                .iter()
                .chain(record.star_export_entries.iter())
                .any(|e| e.is_type && e.module_request.is_some()));
    let total_entries = record.import_entries.len()
        + record.indirect_export_entries.len()
        + record.star_export_entries.len();
    let stmt_entries: FxHashMap<u32, (u32, u32)> = if any_type && total_entries > 16 {
        let mut map: FxHashMap<u32, (u32, u32)> =
            FxHashMap::with_capacity_and_hasher(record.requested_modules.len(), Default::default());
        for e in &record.import_entries {
            let c = map.entry(e.statement_span.start).or_default();
            c.0 += 1;
            c.1 += u32::from(e.is_type);
        }
        for e in record
            .indirect_export_entries
            .iter()
            .chain(record.star_export_entries.iter())
        {
            if e.module_request.is_some() {
                let c = map.entry(e.statement_span.start).or_default();
                c.0 += 1;
                c.1 += u32::from(e.is_type);
            }
        }
        map
    } else {
        FxHashMap::default()
    };

    if !record.requested_modules.is_empty() {
        b.deps.reserve(record.requested_modules.len());
    }
    for (specifier, occurrences) in &record.requested_modules {
        for occ in occurrences.iter() {
            let all_specifiers_type = !occ.is_type
                && any_type
                && if total_entries > 16 {
                    stmt_entries
                        .get(&occ.statement_span.start)
                        .is_some_and(|&(n, t)| n > 0 && n == t)
                } else {
                    all_stmt_entries_type(record, occ.statement_span.start)
                };
            let mut kinds = if occ.is_import {
                DepKinds::IMPORT
            } else {
                DepKinds::EXPORT
            };
            if occ.is_type || all_specifiers_type {
                kinds |= DepKinds::TYPE_ONLY;
            }
            b.push_dep(
                specifier.as_str(),
                kinds,
                ModuleSystem::Esm,
                shift(occ.span, offset),
                occ.statement_span.start + offset,
            );
        }
    }

    if b.opts.skip_bindings && !b.opts.symbols {
        return;
    }

    if !record.import_entries.is_empty() {
        b.imports.reserve(record.import_entries.len());
    }
    for e in &record.import_entries {
        let imported = match &e.import_name {
            ImportImportName::Name(n) => n.name.to_string(),
            ImportImportName::NamespaceObject => "*".to_string(),
            ImportImportName::Default(_) => "default".to_string(),
            // `import source x from "mod"` imports the module source itself, not an export binding
            ImportImportName::Source(_) => continue,
        };
        let local_str = e.local_name.name.as_str();
        let local = (local_str != imported.as_str()).then(|| local_str.to_string());
        b.imports.push(ImportFact {
            specifier: e.module_request.name.to_string(),
            imported,
            local,
            is_type: e.is_type,
            module_system: ModuleSystem::Esm,
            // the AST walk narrows this when it runs
            refs: if b.opts.symbols {
                UsedRefs::Members(vec![])
            } else {
                UsedRefs::Opaque
            },
        });
    }

    type Entry<'x> = oxc_syntax::module_record::ExportEntry<'x>;
    let export_name = |e: &Entry<'_>| match &e.export_name {
        ExportExportName::Name(n) => n.name.to_string(),
        ExportExportName::Default(_) => "default".to_string(),
        ExportExportName::Null => "*".to_string(),
    };
    let symbols = b.opts.symbols;
    // `import d from "x"; export { d }` names the local binding where the imported name belongs
    let default_imports: FxHashSet<(u32, &str)> =
        if symbols && !record.indirect_export_entries.is_empty() {
            record
                .import_entries
                .iter()
                .filter(|e| matches!(e.import_name, ImportImportName::Default(_)))
                .map(|e| (e.statement_span.start, e.local_name.name.as_str()))
                .collect()
        } else {
            FxHashSet::default()
        };
    let push = |b: &mut FactsBuilder<'_>, mut f: ExportFact, e: &Entry<'_>| {
        if symbols {
            let at = match &e.export_name {
                ExportExportName::Name(n) => n.span,
                ExportExportName::Default(span) => *span,
                ExportExportName::Null => e.span,
            };
            let spec = e.span.start.min(at.start);
            f.is_type |= e.is_type;
            b.export_pos.push((
                at.start + offset,
                spec + offset,
                e.statement_span.start + offset,
            ));
        }
        b.exports.push(f);
    };
    let total_exports = record.local_export_entries.len()
        + record.indirect_export_entries.len()
        + record.star_export_entries.len();
    if total_exports > 0 {
        b.exports.reserve(total_exports);
        if symbols {
            b.export_pos.reserve(total_exports);
        }
    }
    for e in &record.local_export_entries {
        let mut f = ExportFact::new(export_name(e), ExportKind::Local, None, e.is_type);
        if symbols {
            f.local = match &e.local_name {
                ExportLocalName::Name(n) | ExportLocalName::Default(n) => {
                    let s = n.name.as_str();
                    (s != f.name.as_str() || f.name == "default").then(|| s.to_string())
                }
                ExportLocalName::Null => None,
            };
        }
        push(b, f, e);
    }
    for e in &record.indirect_export_entries {
        let kind = match e.import_name {
            ExportImportName::All | ExportImportName::AllButDefault => ExportKind::Namespace,
            _ => ExportKind::Reexport,
        };
        let from = e.module_request.as_ref().map(|m| m.name.to_string());
        let mut f = ExportFact::new(export_name(e), kind, from, e.is_type);
        if symbols && let ExportImportName::Name(n) = &e.import_name {
            f.imported = Some(
                if default_imports.contains(&(e.statement_span.start, n.name.as_str())) {
                    "default".to_string()
                } else {
                    n.name.to_string()
                },
            );
        }
        push(b, f, e);
    }
    for e in &record.star_export_entries {
        let from = e.module_request.as_ref().map(|m| m.name.to_string());
        push(
            b,
            ExportFact::new("*".to_string(), ExportKind::Star, from, e.is_type),
            e,
        );
    }
}

fn all_stmt_entries_type(record: &ModuleRecord<'_>, stmt_start: u32) -> bool {
    let mut count = 0u32;
    for e in &record.import_entries {
        if e.statement_span.start == stmt_start {
            if !e.is_type {
                return false;
            }
            count += 1;
        }
    }
    for e in record
        .indirect_export_entries
        .iter()
        .chain(record.star_export_entries.iter())
    {
        if e.module_request.is_some() && e.statement_span.start == stmt_start {
            if !e.is_type {
                return false;
            }
            count += 1;
        }
    }
    count > 0
}

/// Everything that is not a static import/export: dynamic `import()`,
/// `require`, `import x = require()`, `import("x")` types, AMD, URLs, configured calls.
pub(crate) fn collect_ast<'a>(
    program: &Program<'a>,
    record: &'a ModuleRecord<'a>,
    offset: u32,
    first: BlockStart,
    b: &mut FactsBuilder<'_>,
) {
    collect_ast_stmts(&program.body, record, offset, first, b);
}

pub(crate) fn collect_ast_stmts<'a>(
    stmts: &[Statement<'a>],
    record: &'a ModuleRecord<'a>,
    offset: u32,
    first: BlockStart,
    b: &mut FactsBuilder<'_>,
) {
    let locals = collect_top_level_locals(stmts);
    if !b.opts.symbols {
        let mut v = DepsVisitor {
            b,
            offset,
            stmt_start: None,
            skip_url_new: None,
            locals: &locals,
            shadows: ShadowScopes::default(),
        };
        for st in stmts {
            v.visit_statement(st);
        }
        return;
    }
    let mut symbols = Symbols::new(first, record);
    collect_top_level_requires(stmts, first, b, &mut symbols);
    let mut v = AstVisitor {
        b,
        offset,
        stmt_start: None,
        skip_url_new: None,
        locals: &locals,
        shadows: ShadowScopes::default(),
        symbols,
    };
    for st in stmts {
        v.visit_statement(st);
    }
    v.symbols.apply(stmts, offset, b);
}

/// Top-level local bindings relevant to dependency extraction (`const url = new URL(...)` and
/// local `import.meta.resolve` / `require.resolve` helper wrappers). Uses small `Vec`s so files
/// without these patterns perform zero heap allocations.
#[derive(Default)]
struct LocalBindings<'a> {
    url_consts: Vec<(&'a str, &'a str)>,
    resolve_helpers: Vec<(&'a str, bool)>,
}

impl<'a> LocalBindings<'a> {
    #[inline]
    fn is_empty(&self) -> bool {
        self.url_consts.is_empty() && self.resolve_helpers.is_empty()
    }

    #[inline]
    fn contains_name(&self, name: &str) -> bool {
        self.url_consts.iter().any(|&(k, _)| k == name)
            || self.resolve_helpers.iter().any(|&(k, _)| k == name)
    }

    fn url_target(&self, name: &str) -> Option<&'a str> {
        self.url_consts
            .iter()
            .rev()
            .find_map(|&(k, target)| (k == name).then_some(target))
    }

    fn resolve_helper_is_cjs(&self, name: &str) -> Option<bool> {
        self.resolve_helpers
            .iter()
            .rev()
            .find_map(|&(k, is_cjs)| (k == name).then_some(is_cjs))
    }
}

/// Tracks names from [`LocalBindings`] that are shadowed by an inner lexical or function scope.
/// Stays completely empty (zero allocations) when `LocalBindings` is empty or unshadowed.
#[derive(Default)]
struct ShadowScopes<'a> {
    names: Vec<&'a str>,
}

impl<'a> ShadowScopes<'a> {
    #[inline]
    fn mark(&self) -> usize {
        self.names.len()
    }

    #[inline]
    fn restore(&mut self, mark: usize) {
        self.names.truncate(mark);
    }

    #[inline]
    fn is_shadowed(&self, name: &str) -> bool {
        self.names.contains(&name)
    }

    #[inline]
    fn push_if_tracked(&mut self, name: &'a str, locals: &LocalBindings<'a>) {
        if locals.contains_name(name) {
            self.names.push(name);
        }
    }

    fn push_pattern(&mut self, pat: &BindingPattern<'a>, locals: &LocalBindings<'a>) {
        for id in pat.get_binding_identifiers() {
            self.push_if_tracked(id.name.as_str(), locals);
        }
    }

    fn push_params(&mut self, params: &FormalParameters<'a>, locals: &LocalBindings<'a>) {
        for item in &params.items {
            self.push_pattern(&item.pattern, locals);
        }
        if let Some(rest) = &params.rest {
            self.push_pattern(&rest.rest.argument, locals);
        }
    }

    fn push_block_decls(&mut self, stmts: &[Statement<'a>], locals: &LocalBindings<'a>) {
        for st in stmts {
            match st {
                Statement::VariableDeclaration(v) => {
                    for d in &v.declarations {
                        self.push_pattern(&d.id, locals);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.push_if_tracked(id.name.as_str(), locals);
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.push_if_tracked(id.name.as_str(), locals);
                    }
                }
                _ => {}
            }
        }
    }

    /// Collect `var` bindings hoisted to the enclosing function body from nested statements.
    fn push_hoisted_vars(&mut self, stmts: &[Statement<'a>], locals: &LocalBindings<'a>) {
        for st in stmts {
            self.push_hoisted_vars_stmt(st, locals);
        }
    }

    fn push_hoisted_vars_stmt(&mut self, st: &Statement<'a>, locals: &LocalBindings<'a>) {
        match st {
            Statement::VariableDeclaration(v) if v.kind == VariableDeclarationKind::Var => {
                for d in &v.declarations {
                    self.push_pattern(&d.id, locals);
                }
            }
            Statement::BlockStatement(b) => self.push_hoisted_vars(&b.body, locals),
            Statement::IfStatement(i) => {
                self.push_hoisted_vars_stmt(&i.consequent, locals);
                if let Some(alt) = &i.alternate {
                    self.push_hoisted_vars_stmt(alt, locals);
                }
            }
            Statement::ForStatement(f) => {
                if let Some(ForStatementInit::VariableDeclaration(v)) = &f.init
                    && v.kind == VariableDeclarationKind::Var
                {
                    for d in &v.declarations {
                        self.push_pattern(&d.id, locals);
                    }
                }
                self.push_hoisted_vars_stmt(&f.body, locals);
            }
            Statement::ForInStatement(f) => {
                if let ForStatementLeft::VariableDeclaration(v) = &f.left
                    && v.kind == VariableDeclarationKind::Var
                {
                    for d in &v.declarations {
                        self.push_pattern(&d.id, locals);
                    }
                }
                self.push_hoisted_vars_stmt(&f.body, locals);
            }
            Statement::ForOfStatement(f) => {
                if let ForStatementLeft::VariableDeclaration(v) = &f.left
                    && v.kind == VariableDeclarationKind::Var
                {
                    for d in &v.declarations {
                        self.push_pattern(&d.id, locals);
                    }
                }
                self.push_hoisted_vars_stmt(&f.body, locals);
            }
            Statement::WhileStatement(w) => self.push_hoisted_vars_stmt(&w.body, locals),
            Statement::DoWhileStatement(w) => self.push_hoisted_vars_stmt(&w.body, locals),
            Statement::LabeledStatement(l) => self.push_hoisted_vars_stmt(&l.body, locals),
            Statement::WithStatement(w) => self.push_hoisted_vars_stmt(&w.body, locals),
            Statement::TryStatement(t) => {
                self.push_hoisted_vars(&t.block.body, locals);
                if let Some(h) = &t.handler {
                    self.push_hoisted_vars(&h.body.body, locals);
                }
                if let Some(fin) = &t.finalizer {
                    self.push_hoisted_vars(&fin.body, locals);
                }
            }
            Statement::SwitchStatement(s) => {
                for case in &s.cases {
                    self.push_hoisted_vars(&case.consequent, locals);
                }
            }
            _ => {}
        }
    }
}

fn collect_top_level_locals<'a>(stmts: &'a [Statement<'a>]) -> LocalBindings<'a> {
    let mut out = LocalBindings::default();
    for st in stmts {
        let decl = match st {
            Statement::ExportDeclaration(x) => Some(&x.declaration),
            _ => st.as_declaration(),
        };
        match decl {
            Some(Declaration::VariableDeclaration(var)) => {
                let is_const = var.kind == VariableDeclarationKind::Const;
                for d in &var.declarations {
                    let Some(init) = d.init.as_ref().map(Expression::without_parentheses) else {
                        continue;
                    };
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let name = id.name.as_str();
                    if is_const
                        && let Expression::NewExpression(ne) = init
                        && let Some(target) = url_target(ne)
                    {
                        out.url_consts.push((name, target));
                    } else if let Some(is_cjs) = resolve_wrapper_expr(init) {
                        out.resolve_helpers.push((name, is_cjs));
                    }
                }
            }
            Some(Declaration::FunctionDeclaration(func)) => {
                if let Some(id) = &func.id
                    && let Some(is_cjs) = resolve_wrapper_fn(&func.params, func.body.as_deref())
                {
                    out.resolve_helpers.push((id.name.as_str(), is_cjs));
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether `expr` is an arrow/function expression whose single parameter is forwarded directly to
/// `import.meta.resolve(p)` (`Some(false)`) or `require.resolve(p)` (`Some(true)`).
fn resolve_wrapper_expr(expr: &Expression<'_>) -> Option<bool> {
    match expr.without_parentheses() {
        Expression::ArrowFunctionExpression(arrow) => match &arrow.body {
            ArrowFunctionBody::FunctionBody(b) => resolve_wrapper_fn(&arrow.params, Some(b)),
            other => {
                let param = single_ident_param(&arrow.params)?;
                call_resolves_param(other.as_expression()?, param)
            }
        },
        Expression::FunctionExpression(func) => {
            resolve_wrapper_fn(&func.params, func.body.as_deref())
        }
        _ => None,
    }
}

fn resolve_wrapper_fn(
    params: &FormalParameters<'_>,
    body: Option<&FunctionBody<'_>>,
) -> Option<bool> {
    let param = single_ident_param(params)?;
    let body = body?;
    if body.statements.len() != 1 {
        return None;
    }
    let Statement::ReturnStatement(ret) = &body.statements[0] else {
        return None;
    };
    call_resolves_param(ret.argument.as_ref()?, param)
}

fn single_ident_param<'a>(params: &'a FormalParameters<'a>) -> Option<&'a str> {
    if params.rest.is_some() || params.items.len() != 1 {
        return None;
    }
    match &params.items[0].pattern {
        BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
        _ => None,
    }
}

fn call_resolves_param(expr: &Expression<'_>, param: &str) -> Option<bool> {
    let Expression::CallExpression(call) = expr.without_parentheses() else {
        return None;
    };
    let first = call
        .arguments
        .first()?
        .as_expression()?
        .without_parentheses();
    if !matches!(first, Expression::Identifier(id) if id.name == param) {
        return None;
    }
    let Expression::StaticMemberExpression(m) = call.callee.without_parentheses() else {
        return None;
    };
    if m.property.name != "resolve" {
        return None;
    }
    match m.object.without_parentheses() {
        Expression::ImportMeta(_) => Some(false),
        Expression::Identifier(id) if id.name == "require" => Some(true),
        _ => None,
    }
}

/// Pre-register top-level `const m = require("./x")` and `const { a } = require("./x")` bindings
/// so `AstVisitor` can narrow member usage on CJS requires just like ESM imports.
fn collect_top_level_requires<'a>(
    stmts: &'a [Statement<'a>],
    first: BlockStart,
    b: &mut FactsBuilder<'_>,
    symbols: &mut Symbols<'a>,
) {
    for st in stmts {
        // Exported bindings (`export const m = require("./x")`) escape the file, so never narrow.
        let Statement::VariableDeclaration(var) = st else {
            continue;
        };
        for d in &var.declarations {
            let Some(init) = d.init.as_ref().map(Expression::without_parentheses) else {
                continue;
            };
            let Expression::CallExpression(call) = init else {
                continue;
            };
            let Some(lit) = call.common_js_require() else {
                continue;
            };
            let Some(spec) = lit.value.as_str() else {
                continue;
            };
            match &d.id {
                BindingPattern::BindingIdentifier(id) => {
                    let name = id.name.as_str();
                    if symbols.slots.contains_key(name) {
                        continue;
                    }
                    let rel = (b.imports.len() - first.imports) as u32;
                    b.imports.push(ImportFact {
                        specifier: spec.to_string(),
                        imported: "*".to_string(),
                        local: Some(name.to_string()),
                        is_type: false,
                        module_system: ModuleSystem::Cjs,
                        refs: UsedRefs::Members(vec![]),
                    });
                    symbols.slots.insert(
                        name,
                        SymbolSlot {
                            import: rel,
                            export_local: u32::MAX,
                        },
                    );
                    symbols.bound_requires.push(call.span.start);
                }
                BindingPattern::ObjectPattern(obj)
                    if obj.rest.is_none() && !obj.properties.is_empty() =>
                {
                    let mut names: Vec<&'a str> = Vec::with_capacity(obj.properties.len());
                    let mut all_static = true;
                    for prop in &obj.properties {
                        match &prop.key {
                            PropertyKey::StaticIdentifier(id) => names.push(id.name.as_str()),
                            PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => {
                                // Dotted keys (`"a.b"`) collide with `exports.rs`'s `export.member`
                                // encoding, so leave the require unbound to keep it opaque.
                                if let Some(v) = s.value.as_str()
                                    && !v.contains('.')
                                {
                                    names.push(v);
                                } else {
                                    all_static = false;
                                    break;
                                }
                            }
                            _ => {
                                all_static = false;
                                break;
                            }
                        }
                    }
                    if all_static {
                        for k in names {
                            symbols.extra_imports.push(ImportFact {
                                specifier: spec.to_string(),
                                imported: k.to_string(),
                                local: None,
                                is_type: false,
                                module_system: ModuleSystem::Cjs,
                                refs: UsedRefs::Opaque,
                            });
                        }
                        symbols.bound_requires.push(call.span.start);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Where the imports and exports of the block being parsed begin in the builder: single-file
/// components have several blocks, and what earlier blocks collected must stay untouched.
#[derive(Clone, Copy)]
pub(crate) struct BlockStart {
    pub imports: usize,
    pub exports: usize,
}

/// Compact inline bitset: zero heap allocations for <= 64 bits.
#[derive(Default)]
struct SmallBitSet {
    lo: u64,
    extra: Vec<u64>,
}

impl SmallBitSet {
    #[inline]
    fn insert(&mut self, bit: usize) {
        if bit < 64 {
            self.lo |= 1u64 << bit;
        } else {
            let word = (bit - 64) / 64;
            if word >= self.extra.len() {
                self.extra.resize(word + 1, 0);
            }
            self.extra[word] |= 1u64 << ((bit - 64) % 64);
        }
    }

    #[inline]
    fn contains(&self, bit: usize) -> bool {
        if bit < 64 {
            (self.lo & (1u64 << bit)) != 0
        } else {
            let word = (bit - 64) / 64;
            self.extra
                .get(word)
                .is_some_and(|&w| (w & (1u64 << ((bit - 64) % 64))) != 0)
        }
    }
}

#[derive(Clone, Copy)]
struct SymbolSlot {
    /// Relative index into `b.imports[first.imports..]`, or `u32::MAX` if not an import.
    import: u32,
    /// Relative index into `export_locals`, or `u32::MAX` if not an exported local.
    export_local: u32,
}

/// What the AST walk learns about bindings, for `ExtractOptions::symbols`. There is no scope
/// analysis: a shadowing local can only make a binding look more used, never less.
struct Symbols<'a> {
    first: BlockStart,
    /// Single table mapping binding name -> import and/or export-local slot indices.
    slots: FxHashMap<&'a str, SymbolSlot>,
    /// Imports read as `binding.member` only: the members seen (keyed by relative import index).
    members: FxHashMap<u32, Vec<&'a str>>,
    /// Imports used in any other way (indexed by relative import index).
    opaque: SmallBitSet,
    /// `(exported_name, abs_import_idx)` for `export { local [as exported] }` where `local` is an import.
    reexported_imports: Vec<(&'a str, usize)>,
    /// Exported local names referenced somewhere in the file (indexed by `export_local` slot).
    referenced: SmallBitSet,
    /// Exported local names referenced as a whole value (not `E.Member` or a type annotation) in
    /// the file, e.g. `Object.values(MyEnum)` or `fn(MyEnum)`.
    referenced_opaque: SmallBitSet,
    /// `export ` keyword of `export <declaration>`, sorted by statement start.
    keyword_fixes: Vec<(u32, (u32, u32))>,
    /// Specifier or statement of a listed export, by exported name; `None` when two exports
    /// of the file share the name, which makes the match unsafe.
    listed_fixes: FxHashMap<&'a str, Option<(u32, u32)>>,
    /// Synthetic `ImportFact`s collected during AST traversal (e.g. `TSImportType` qualifiers),
    /// appended after `ModuleRecord` import slots are finalized.
    extra_imports: Vec<ImportFact>,
    /// Start byte offsets of `require("...")` calls whose binding or member read is narrowed.
    bound_requires: Vec<u32>,
}

impl<'a> Symbols<'a> {
    fn new(first: BlockStart, record: &'a ModuleRecord<'a>) -> Self {
        let cap = record.import_entries.len() + record.local_export_entries.len();
        let mut slots: FxHashMap<&'a str, SymbolSlot> =
            FxHashMap::with_capacity_and_hasher(cap, Default::default());
        let mut rel = 0u32;
        for e in &record.import_entries {
            if matches!(e.import_name, ImportImportName::Source(_)) {
                continue;
            }
            slots.insert(
                e.local_name.name.as_str(),
                SymbolSlot {
                    import: rel,
                    export_local: u32::MAX,
                },
            );
            rel += 1;
        }
        let mut next_exp = 0u32;
        for e in &record.local_export_entries {
            let local = match &e.local_name {
                ExportLocalName::Name(n) | ExportLocalName::Default(n) => n.name.as_str(),
                ExportLocalName::Null => continue,
            };
            slots
                .entry(local)
                .and_modify(|s| {
                    if s.export_local == u32::MAX {
                        s.export_local = next_exp;
                        next_exp += 1;
                    }
                })
                .or_insert_with(|| {
                    let slot = SymbolSlot {
                        import: u32::MAX,
                        export_local: next_exp,
                    };
                    next_exp += 1;
                    slot
                });
        }
        Self {
            first,
            slots,
            members: FxHashMap::default(),
            opaque: SmallBitSet::default(),
            reexported_imports: vec![],
            referenced: SmallBitSet::default(),
            referenced_opaque: SmallBitSet::default(),
            keyword_fixes: vec![],
            listed_fixes: FxHashMap::default(),
            extra_imports: vec![],
            bound_requires: vec![],
        }
    }

    /// Write what was learned into the facts.
    fn apply(mut self, stmts: &[Statement<'_>], offset: u32, b: &mut FactsBuilder<'_>) {
        let BlockStart { imports, exports } = self.first;
        // Check local usage of re-exported imports before marking re-exported namespaces opaque.
        for (exported, i) in self.reexported_imports {
            let rel = (i - imports) as u32;
            let imp = &b.imports[i];
            if self.opaque.contains(rel as usize) || self.members.contains_key(&rel) {
                for e in &mut b.exports[exports..] {
                    if e.kind != ExportKind::Local
                        && e.name == exported
                        && e.from.as_deref() == Some(imp.specifier.as_str())
                        && ((imp.imported == "*" && e.kind == ExportKind::Namespace)
                            || (e.kind == ExportKind::Reexport
                                && e.imported.as_deref() == Some(imp.imported.as_str())))
                    {
                        e.used_in_file = true;
                    }
                }
            }
            if imp.imported == "*" {
                self.opaque.insert(rel as usize);
            }
        }
        for (rel, f) in b.imports[imports..].iter_mut().enumerate() {
            if self.opaque.contains(rel) {
                f.refs = UsedRefs::Opaque;
            } else if let Some(m) = self.members.get_mut(&(rel as u32))
                && let UsedRefs::Members(list) = &mut f.refs
            {
                m.sort_unstable();
                m.dedup();
                list.extend(m.iter().map(|s| (*s).to_string()));
            }
        }
        if !self.extra_imports.is_empty() {
            b.imports.extend(self.extra_imports);
        }
        let export_pos = &b.export_pos[exports..];
        let per_statement: Option<FxHashMap<u32, usize>> =
            if export_pos.len() > 32 && !self.keyword_fixes.is_empty() {
                let mut map: FxHashMap<u32, usize> =
                    FxHashMap::with_capacity_and_hasher(export_pos.len(), Default::default());
                for &(_, _, stmt) in export_pos {
                    *map.entry(stmt).or_default() += 1;
                }
                Some(map)
            } else {
                None
            };
        // Count top-level `export <declaration>` bindings only (namespace-local `export`
        // declarations do not merge with module-scope bindings). When there is at most one
        // `export <declaration>` statement, no two declarations can merge, so skip allocating
        // the map entirely.
        let mut decl_export_counts: FxHashMap<&str, u32> = FxHashMap::default();
        if self.keyword_fixes.len() > 1 && !b.exports[exports..].is_empty() {
            decl_export_counts.reserve(self.keyword_fixes.len());
            for stmt in stmts {
                if let Statement::ExportDeclaration(x) = stmt {
                    for_each_declaration_name(&x.declaration, |name, _| {
                        *decl_export_counts.entry(name).or_default() += 1;
                    });
                }
            }
        }
        for (idx, (e, &(_, _, stmt))) in b.exports[exports..].iter_mut().zip(export_pos).enumerate()
        {
            let kw = (e.kind == ExportKind::Local && !self.keyword_fixes.is_empty())
                .then(|| {
                    self.keyword_fixes
                        .binary_search_by_key(&(stmt - offset), |&(k, _)| k)
                        .ok()
                        .map(|i| self.keyword_fixes[i].1)
                })
                .flatten();
            // removing `export` from a statement that exports several names would hide the others
            let single_export_stmt = kw.is_some()
                && match &per_statement {
                    Some(map) => map[&stmt] == 1,
                    None => !export_pos
                        .iter()
                        .enumerate()
                        .any(|(j, &(_, _, s))| j != idx && s == stmt),
                };
            let merged_decl = e.local_name().is_some_and(|local| {
                decl_export_counts
                    .get(local)
                    .is_some_and(|&count| count > 1)
            });
            e.fix = match kw {
                Some((s, end)) if single_export_stmt && !merged_decl => {
                    Some((s + offset, end + offset))
                }
                _ if merged_decl => None,
                _ => self
                    .listed_fixes
                    .get(e.name.as_str())
                    .copied()
                    .flatten()
                    .map(|(s, end)| (s + offset, end + offset)),
            };
        }
        let has_local_exports = b.exports[exports..]
            .iter()
            .any(|e| e.local_name().is_some());
        if !has_local_exports {
            return;
        }
        let mut members = declared_members(stmts, offset, &self.slots, b);
        for e in &mut b.exports[exports..] {
            if let Some(local) = e.local_name() {
                let slot = self.slots.get(local);
                let referenced = slot.is_some_and(|slot| {
                    slot.export_local != u32::MAX
                        && self.referenced.contains(slot.export_local as usize)
                });
                let opaque_local = slot.is_some_and(|slot| {
                    slot.export_local != u32::MAX
                        && self.referenced_opaque.contains(slot.export_local as usize)
                });
                let found_members = (!members.is_empty())
                    .then(|| members.remove(local))
                    .flatten();
                if referenced {
                    e.used_in_file = true;
                }
                if let Some(m) = found_members
                    && !opaque_local
                {
                    e.members = m;
                }
            }
        }
    }
}

/// Members of top-level enums and namespaces by the name they are declared with.
fn declared_members(
    stmts: &[Statement<'_>],
    offset: u32,
    slots: &FxHashMap<&str, SymbolSlot>,
    b: &FactsBuilder<'_>,
) -> FxHashMap<String, Vec<ExportMember>> {
    let is_export_local = |name: &str| slots.get(name).is_some_and(|s| s.export_local != u32::MAX);
    let mut out: FxHashMap<String, Vec<ExportMember>> = FxHashMap::default();
    let mut li: Option<&oxcruise_core::LineIndex<'_>> = None;
    for st in stmts {
        let decl = match st {
            Statement::ExportDeclaration(x) => Some(&x.declaration),
            _ => st.as_declaration(),
        };
        match decl {
            Some(Declaration::TSEnumDeclaration(e)) if is_export_local(e.id.name.as_str()) => {
                let li = *li.get_or_insert_with(|| b.line_index());
                let sibling_used = enum_initializer_sibling_refs(e);
                let list = e.body.members.iter().filter_map(|m| {
                    let name = match &m.id {
                        TSEnumMemberName::Identifier(i) => i.name.as_str(),
                        TSEnumMemberName::String(s) | TSEnumMemberName::ComputedString(s) => {
                            s.value.as_str()?
                        }
                        TSEnumMemberName::ComputedTemplateString(_) => return None,
                    };
                    if sibling_used.contains(name) {
                        return None;
                    }
                    Some(ExportMember {
                        name: name.to_string(),
                        kind: MemberKind::Enum,
                        loc: li.loc(m.span.start + offset),
                        suppressed: vec![],
                    })
                });
                out.entry(e.id.name.to_string()).or_default().extend(list);
            }
            Some(Declaration::TSNamespaceDeclaration(n)) if is_export_local(n.id.name.as_str()) => {
                let TSNamespaceDeclarationBody::TSModuleBlock(block) = &n.body else {
                    continue;
                };
                let li = *li.get_or_insert_with(|| b.line_index());
                let entry = out.entry(n.id.name.to_string()).or_default();
                for inner in &block.body {
                    if let Statement::ExportDeclaration(x) = inner {
                        for_each_declaration_name(&x.declaration, |name, start| {
                            entry.push(ExportMember {
                                name: name.to_string(),
                                kind: MemberKind::Namespace,
                                loc: li.loc(start + offset),
                                suppressed: vec![],
                            });
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Member names of `e` referenced inside another member's initializer (e.g.
/// `enum E { A = 1, B = A + 1 }` or `B = E.A + 1`), so they are internally used and must not
/// be reported as unused enum members.
fn enum_initializer_sibling_refs<'a>(e: &TSEnumDeclaration<'a>) -> FxHashSet<&'a str> {
    let mut member_names: FxHashSet<&'a str> = FxHashSet::default();
    let mut has_init = false;
    for m in &e.body.members {
        if m.initializer.is_some() {
            has_init = true;
        }
        match &m.id {
            TSEnumMemberName::Identifier(i) => {
                member_names.insert(i.name.as_str());
            }
            TSEnumMemberName::String(s) | TSEnumMemberName::ComputedString(s) => {
                if let Some(v) = s.value.as_str() {
                    member_names.insert(v);
                }
            }
            TSEnumMemberName::ComputedTemplateString(_) => {}
        }
    }
    if !has_init || member_names.len() <= 1 {
        return FxHashSet::default();
    }
    struct InitVisitor<'a, 'b> {
        enum_name: &'a str,
        member_names: &'b FxHashSet<&'a str>,
        used: FxHashSet<&'a str>,
    }
    impl<'a> Visit<'a> for InitVisitor<'a, '_> {
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            let name = it.name.as_str();
            if self.member_names.contains(name) {
                self.used.insert(name);
            }
        }
        fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
            if let Expression::Identifier(id) = &it.object
                && id.name.as_str() == self.enum_name
            {
                let prop = it.property.name.as_str();
                if self.member_names.contains(prop) {
                    self.used.insert(prop);
                }
                return;
            }
            walk::walk_static_member_expression(self, it);
        }
        fn visit_computed_member_expression(&mut self, it: &ComputedMemberExpression<'a>) {
            if let Expression::Identifier(id) = &it.object
                && id.name.as_str() == self.enum_name
                && let Some(prop) = static_string(&it.expression)
                && self.member_names.contains(prop)
            {
                self.used.insert(prop);
                return;
            }
            walk::walk_computed_member_expression(self, it);
        }
    }
    let mut visitor = InitVisitor {
        enum_name: e.id.name.as_str(),
        member_names: &member_names,
        used: FxHashSet::default(),
    };
    for m in &e.body.members {
        if let Some(init) = &m.initializer {
            visitor.visit_expression(init);
        }
    }
    visitor.used
}

fn for_each_declaration_name<'a>(d: &Declaration<'a>, mut f: impl FnMut(&'a str, u32)) {
    match d {
        Declaration::VariableDeclaration(v) => {
            for decl in &v.declarations {
                for id in decl.id.get_binding_identifiers() {
                    f(id.name.as_str(), id.span.start);
                }
            }
        }
        Declaration::FunctionDeclaration(func) => {
            if let Some(i) = &func.id {
                f(i.name.as_str(), i.span.start);
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(i) = &c.id {
                f(i.name.as_str(), i.span.start);
            }
        }
        Declaration::TSTypeAliasDeclaration(t) => f(t.id.name.as_str(), t.id.span.start),
        Declaration::TSInterfaceDeclaration(t) => f(t.id.name.as_str(), t.id.span.start),
        Declaration::TSEnumDeclaration(t) => f(t.id.name.as_str(), t.id.span.start),
        Declaration::TSNamespaceDeclaration(t) => f(t.id.name.as_str(), t.id.span.start),
        _ => {}
    }
}

/// Lean AST visitor used when `ExtractOptions::symbols` is off: skips identifier/member/export
/// hooks so LLVM can inline default empty visits across the AST.
struct DepsVisitor<'a, 'b, 's> {
    b: &'b mut FactsBuilder<'s>,
    offset: u32,
    stmt_start: Option<u32>,
    skip_url_new: Option<oxc_span::Span>,
    locals: &'a LocalBindings<'a>,
    shadows: ShadowScopes<'a>,
}

impl DepsVisitor<'_, '_, '_> {
    fn push(&mut self, spec: &str, kinds: DepKinds, ms: ModuleSystem, span: oxc_span::Span) {
        let stmt = self.stmt_start.unwrap_or(span.start);
        self.b.push_dep(
            spec,
            kinds,
            ms,
            shift(span, self.offset),
            stmt + self.offset,
        );
    }
}

impl<'a> Visit<'a> for DepsVisitor<'a, '_, '_> {
    // Static ESM imports/exports are already collected from `module_record`.
    fn visit_import_declaration(&mut self, _it: &ImportDeclaration<'a>) {}
    fn visit_export_all_declaration(&mut self, _it: &ExportAllDeclaration<'a>) {}
    fn visit_export_named_declaration(&mut self, _it: &ExportNamedDeclaration<'a>) {}
    fn visit_export_from_declaration(&mut self, _it: &ExportFromDeclaration<'a>) {}

    fn visit_block_statement(&mut self, it: &BlockStatement<'a>) {
        if self.locals.is_empty() {
            walk::walk_block_statement(self, it);
            return;
        }
        let mark = self.shadows.mark();
        self.shadows.push_block_decls(&it.body, self.locals);
        walk::walk_block_statement(self, it);
        self.shadows.restore(mark);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if self.locals.is_empty() {
            walk::walk_function(self, it, flags);
            return;
        }
        let mark = self.shadows.mark();
        if it.is_expression()
            && let Some(id) = &it.id
        {
            self.shadows.push_if_tracked(id.name.as_str(), self.locals);
        }
        self.shadows.push_params(&it.params, self.locals);
        if let Some(body) = &it.body {
            self.shadows.push_block_decls(&body.statements, self.locals);
            self.shadows
                .push_hoisted_vars(&body.statements, self.locals);
        }
        walk::walk_function(self, it, flags);
        self.shadows.restore(mark);
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        if self.locals.is_empty() {
            walk::walk_arrow_function_expression(self, it);
            return;
        }
        let mark = self.shadows.mark();
        self.shadows.push_params(&it.params, self.locals);
        if let ArrowFunctionBody::FunctionBody(body) = &it.body {
            self.shadows.push_block_decls(&body.statements, self.locals);
            self.shadows
                .push_hoisted_vars(&body.statements, self.locals);
        }
        walk::walk_arrow_function_expression(self, it);
        self.shadows.restore(mark);
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        if self.locals.is_empty() {
            walk::walk_catch_clause(self, it);
            return;
        }
        let mark = self.shadows.mark();
        if let Some(param) = &it.param {
            self.shadows.push_pattern(&param.pattern, self.locals);
        }
        walk::walk_catch_clause(self, it);
        self.shadows.restore(mark);
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        if self.locals.is_empty() {
            walk::walk_for_statement(self, it);
            return;
        }
        let mark = self.shadows.mark();
        if let Some(ForStatementInit::VariableDeclaration(v)) = &it.init {
            for d in &v.declarations {
                self.shadows.push_pattern(&d.id, self.locals);
            }
        }
        walk::walk_for_statement(self, it);
        self.shadows.restore(mark);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        if self.locals.is_empty() {
            walk::walk_for_in_statement(self, it);
            return;
        }
        let mark = self.shadows.mark();
        if let ForStatementLeft::VariableDeclaration(v) = &it.left {
            for d in &v.declarations {
                self.shadows.push_pattern(&d.id, self.locals);
            }
        }
        walk::walk_for_in_statement(self, it);
        self.shadows.restore(mark);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if self.locals.is_empty() {
            walk::walk_for_of_statement(self, it);
            return;
        }
        let mark = self.shadows.mark();
        if let ForStatementLeft::VariableDeclaration(v) = &it.left {
            for d in &v.declarations {
                self.shadows.push_pattern(&d.id, self.locals);
            }
        }
        walk::walk_for_of_statement(self, it);
        self.shadows.restore(mark);
    }

    fn visit_statement(&mut self, it: &Statement<'a>) {
        let prev = self.stmt_start;
        self.stmt_start = Some(it.span().start);
        walk::walk_statement(self, it);
        self.stmt_start = prev;
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        let prev_skip = self.skip_url_new;
        if let Some(span) = visit_import_expr_deps(
            it,
            self.b,
            self.offset,
            self.stmt_start,
            self.locals,
            &self.shadows,
        ) {
            self.skip_url_new = Some(span);
        }
        walk::walk_import_expression(self, it);
        self.skip_url_new = prev_skip;
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        visit_call_deps(
            it,
            self.b,
            self.offset,
            self.stmt_start,
            self.locals,
            &self.shadows,
        );
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if self.skip_url_new != Some(it.span) {
            visit_new_deps(it, self.b, self.offset, self.stmt_start);
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        visit_ts_import_equals_deps(it, self.b, self.offset, self.stmt_start);
        walk::walk_ts_import_equals_declaration(self, it);
    }

    fn visit_ts_import_type(&mut self, it: &TSImportType<'a>) {
        if let Some(v) = it.source.value.as_str() {
            self.push(
                v,
                DepKinds::TYPE_IMPORT | DepKinds::TYPE_ONLY,
                ModuleSystem::Esm,
                it.source.span,
            );
        }
        walk::walk_ts_import_type(self, it);
    }
}

fn push_dep_at(
    b: &mut FactsBuilder<'_>,
    offset: u32,
    stmt_start: Option<u32>,
    spec: &str,
    kinds: DepKinds,
    ms: ModuleSystem,
    span: oxc_span::Span,
) {
    let stmt = stmt_start.unwrap_or(span.start);
    b.push_dep(spec, kinds, ms, shift(span, offset), stmt + offset);
}

fn visit_call_deps(
    it: &CallExpression<'_>,
    b: &mut FactsBuilder<'_>,
    offset: u32,
    stmt_start: Option<u32>,
    locals: &LocalBindings<'_>,
    shadows: &ShadowScopes<'_>,
) {
    if let Some(lit) = it.common_js_require() {
        if let Some(v) = lit.value.as_str() {
            push_dep_at(
                b,
                offset,
                stmt_start,
                v,
                DepKinds::REQUIRE,
                ModuleSystem::Cjs,
                lit.span,
            );
        }
        return;
    }
    if let Some((spec, span)) = inline_create_require_arg(it) {
        push_dep_at(
            b,
            offset,
            stmt_start,
            spec,
            DepKinds::REQUIRE,
            ModuleSystem::Cjs,
            span,
        );
        return;
    }
    if let Expression::StaticMemberExpression(m) = it.callee.without_parentheses() {
        let prop = m.property.name.as_str();
        if prop == "resolve"
            && matches!(m.object.without_parentheses(), Expression::ImportMeta(_))
            && let Some(first) = it.arguments.first().and_then(|a| a.as_expression())
            && let Some(spec) = static_string(first)
        {
            push_dep_at(
                b,
                offset,
                stmt_start,
                spec,
                DepKinds::CALL,
                ModuleSystem::Esm,
                first.span(),
            );
            return;
        }
        if prop == "importActual"
            && matches!(m.object.without_parentheses(), Expression::Identifier(id) if id.name == "vi")
            && let Some(first) = it.arguments.first().and_then(|a| a.as_expression())
            && let Some(spec) = static_string(first)
        {
            push_dep_at(
                b,
                offset,
                stmt_start,
                spec,
                DepKinds::DYNAMIC_IMPORT | DepKinds::CALL,
                ModuleSystem::Esm,
                first.span(),
            );
            return;
        }
        if prop == "requireActual"
            && matches!(m.object.without_parentheses(), Expression::Identifier(id) if id.name == "jest")
            && let Some(first) = it.arguments.first().and_then(|a| a.as_expression())
            && let Some(spec) = static_string(first)
        {
            push_dep_at(
                b,
                offset,
                stmt_start,
                spec,
                DepKinds::REQUIRE | DepKinds::CALL,
                ModuleSystem::Cjs,
                first.span(),
            );
            return;
        }
    }
    if !locals.resolve_helpers.is_empty()
        && let Expression::Identifier(id) = it.callee.without_parentheses()
        && !shadows.is_shadowed(id.name.as_str())
        && let Some(is_cjs) = locals.resolve_helper_is_cjs(id.name.as_str())
        && let Some(first) = it.arguments.first().and_then(|a| a.as_expression())
        && let Some(spec) = static_string(first)
    {
        push_dep_at(
            b,
            offset,
            stmt_start,
            spec,
            DepKinds::CALL,
            if is_cjs {
                ModuleSystem::Cjs
            } else {
                ModuleSystem::Esm
            },
            first.span(),
        );
        return;
    }
    let opts = b.opts;
    if !opts.calls.is_empty() {
        let first = it.arguments.first().and_then(|a| a.as_expression());
        if let Some(spec) = first.and_then(static_string)
            && let Some(name) = opts.calls.iter().find(|c| callee_is(&it.callee, c))
        {
            let span = first.map_or(it.span, oxc_span::GetSpan::span);
            let ms = if name.starts_with("require") {
                ModuleSystem::Cjs
            } else {
                ModuleSystem::Esm
            };
            push_dep_at(b, offset, stmt_start, spec, DepKinds::CALL, ms, span);
        }
    }
    // AMD: define([...], fn) / define("name", [...], fn) / require([...], fn)
    if !b.has_module_syntax && (callee_is(&it.callee, "define") || callee_is(&it.callee, "require"))
    {
        let arr =
            it.arguments
                .iter()
                .find_map(|a| match a.as_expression()?.without_parentheses() {
                    Expression::ArrayExpression(arr) => Some(arr),
                    _ => None,
                });
        if let Some(arr) = arr {
            let kind = DepKinds::AMD_DEFINE;
            for el in &arr.elements {
                if let Some(e) = el.as_expression()
                    && let Some(s) = static_string(e)
                    && !matches!(s, "require" | "exports" | "module")
                {
                    push_dep_at(b, offset, stmt_start, s, kind, ModuleSystem::Amd, e.span());
                }
            }
        }
    }
}

fn visit_new_deps(
    it: &NewExpression<'_>,
    b: &mut FactsBuilder<'_>,
    offset: u32,
    stmt_start: Option<u32>,
) {
    if let Some(t) = url_target(it) {
        let span = it.arguments[0].span();
        push_dep_at(
            b,
            offset,
            stmt_start,
            &relative(t),
            DepKinds::URL,
            ModuleSystem::Esm,
            span,
        );
    } else if matches!(&it.callee, Expression::Identifier(i) if i.name == "Worker" || i.name == "SharedWorker")
        && let Some(first) = it.arguments.first().and_then(|a| a.as_expression())
    {
        if let Expression::NewExpression(inner) = first.without_parentheses()
            && let Some(t) = url_target(inner)
        {
            let span = inner.arguments[0].span();
            push_dep_at(
                b,
                offset,
                stmt_start,
                &relative(t),
                DepKinds::URL | DepKinds::WORKER,
                ModuleSystem::Esm,
                span,
            );
        } else if let Some(s) = static_or_query_busted_relative_path(first) {
            push_dep_at(
                b,
                offset,
                stmt_start,
                &s,
                DepKinds::WORKER,
                ModuleSystem::Esm,
                first.span(),
            );
        }
    }
}

/// Extract a dynamic `import(...)` target. Returns the span of the inner `new URL(...,
/// import.meta.url)` expression when matched so the caller can suppress a duplicate bare
/// `DepKinds::URL` edge while still visiting `it.source` (for symbol refs) and `it.options`.
fn visit_import_expr_deps(
    it: &ImportExpression<'_>,
    b: &mut FactsBuilder<'_>,
    offset: u32,
    stmt_start: Option<u32>,
    locals: &LocalBindings<'_>,
    shadows: &ShadowScopes<'_>,
) -> Option<oxc_span::Span> {
    if let Some(s) = static_string(&it.source) {
        push_dep_at(
            b,
            offset,
            stmt_start,
            s,
            DepKinds::DYNAMIC_IMPORT,
            ModuleSystem::Esm,
            it.source.span(),
        );
        return None;
    }
    if let Some(s) = runtime_query_static_path(&it.source) {
        push_dep_at(
            b,
            offset,
            stmt_start,
            &s,
            DepKinds::DYNAMIC_IMPORT,
            ModuleSystem::Esm,
            it.source.span(),
        );
        return None;
    }
    if let Some((t, span, new_span)) = import_url_target(&it.source, locals, shadows) {
        push_dep_at(
            b,
            offset,
            stmt_start,
            &relative(t),
            DepKinds::DYNAMIC_IMPORT | DepKinds::URL,
            ModuleSystem::Esm,
            span,
        );
        return new_span;
    }
    None
}

fn visit_ts_import_equals_deps(
    it: &TSImportEqualsDeclaration<'_>,
    b: &mut FactsBuilder<'_>,
    offset: u32,
    stmt_start: Option<u32>,
) {
    if let TSModuleReference::ExternalModuleReference(r) = &it.module_reference {
        let mut kinds = DepKinds::IMPORT_EQUALS;
        if it.import_kind.is_type() {
            kinds |= DepKinds::TYPE_ONLY;
        }
        if let Some(v) = r.expression.value.as_str() {
            push_dep_at(
                b,
                offset,
                stmt_start,
                v,
                kinds,
                ModuleSystem::Cjs,
                r.expression.span,
            );
        }
    }
}

struct AstVisitor<'a, 'b, 's> {
    b: &'b mut FactsBuilder<'s>,
    offset: u32,
    /// Start of the innermost enclosing statement, if any.
    stmt_start: Option<u32>,
    skip_url_new: Option<oxc_span::Span>,
    locals: &'a LocalBindings<'a>,
    shadows: ShadowScopes<'a>,
    symbols: Symbols<'a>,
}

impl AstVisitor<'_, '_, '_> {
    fn push(&mut self, spec: &str, kinds: DepKinds, ms: ModuleSystem, span: oxc_span::Span) {
        let stmt = self.stmt_start.unwrap_or(span.start);
        self.b.push_dep(
            spec,
            kinds,
            ms,
            shift(span, self.offset),
            stmt + self.offset,
        );
    }
}

/// Whether `e` identifies the current module for `createRequire(e)` so resolving specifiers
/// relative to the host module is sound.
fn is_current_module_require_base(e: &Expression<'_>) -> bool {
    match e.without_parentheses() {
        Expression::Identifier(id) => id.name == "__filename",
        Expression::StaticMemberExpression(m) => {
            matches!(m.property.name.as_str(), "url" | "filename")
                && matches!(m.object.without_parentheses(), Expression::ImportMeta(_))
        }
        Expression::CallExpression(call) if call.arguments.len() == 1 => {
            let is_file_url_to_path = match call.callee.without_parentheses() {
                Expression::Identifier(id) => id.name == "fileURLToPath",
                Expression::StaticMemberExpression(m) => m.property.name == "fileURLToPath",
                _ => false,
            };
            is_file_url_to_path
                && call.arguments[0]
                    .as_expression()
                    .is_some_and(is_import_meta_url)
        }
        _ => false,
    }
}

/// Matches `createRequire(<current-module>)("spec")` or `createRequire(<current-module>).resolve("spec")`
/// (including `module.createRequire(...)` / `Module.createRequire(...)`).
fn inline_create_require_arg<'a>(
    call: &'a CallExpression<'a>,
) -> Option<(&'a str, oxc_span::Span)> {
    let first = call.arguments.first()?.as_expression()?;
    let spec = static_string(first)?;
    let is_create_require_call = |expr: &Expression<'_>| -> bool {
        let Expression::CallExpression(inner) = expr.without_parentheses() else {
            return false;
        };
        if inner.arguments.len() != 1
            || !inner.arguments[0]
                .as_expression()
                .is_some_and(is_current_module_require_base)
        {
            return false;
        }
        match inner.callee.without_parentheses() {
            Expression::Identifier(id) => id.name == "createRequire",
            Expression::StaticMemberExpression(m) => m.property.name == "createRequire",
            _ => false,
        }
    };
    match call.callee.without_parentheses() {
        e if is_create_require_call(e) => Some((spec, first.span())),
        Expression::StaticMemberExpression(m)
            if m.property.name == "resolve" && is_create_require_call(&m.object) =>
        {
            Some((spec, first.span()))
        }
        _ => None,
    }
}

/// Extract `(imported_name, refs)` from a `TSImportTypeQualifier` (`import("./a").Foo` or
/// `import("./a").Ns.Bar`).
fn import_type_qualifier_parts(q: &TSImportTypeQualifier<'_>) -> (String, UsedRefs) {
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = q;
    loop {
        match cur {
            TSImportTypeQualifier::Identifier(id) => {
                parts.push(id.name.as_str());
                break;
            }
            TSImportTypeQualifier::QualifiedName(qn) => {
                parts.push(qn.right.name.as_str());
                cur = &qn.left;
            }
        }
    }
    parts.reverse();
    match parts.as_slice() {
        [] => ("*".to_string(), UsedRefs::Opaque),
        [head] => ((*head).to_string(), UsedRefs::Opaque),
        [head, member, ..] => (
            (*head).to_string(),
            UsedRefs::Members(vec![(*member).to_string()]),
        ),
    }
}

fn unwrap_ts_parens<'b, 'a>(mut ty: &'b TSType<'a>) -> &'b TSType<'a> {
    while let TSType::TSParenthesizedType(p) = ty {
        ty = &p.type_annotation;
    }
    ty
}

fn unwrap_ts_import_type<'b, 'a>(ty: &'b TSType<'a>) -> Option<&'b TSImportType<'a>> {
    match unwrap_ts_parens(ty) {
        TSType::TSImportType(imp) => Some(imp),
        TSType::TSTypeQuery(q) => match &q.expr_name {
            TSTypeQueryExprName::TSImportType(imp) => Some(imp),
            _ => None,
        },
        _ => None,
    }
}

fn static_string<'a>(e: &Expression<'a>) -> Option<&'a str> {
    match e.without_parentheses() {
        Expression::StringLiteral(s) => s.value.as_str(),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            t.quasis[0].value.cooked.as_ref().and_then(|c| c.as_str())
        }
        _ => None,
    }
}

fn is_asset_query_key(key: &str) -> bool {
    matches!(key, "raw" | "url" | "inline" | "worker" | "sharedworker")
}

fn has_asset_query_param(query: &str) -> bool {
    query
        .split('#')
        .next()
        .unwrap_or("")
        .split('&')
        .any(|part| is_asset_query_key(part.split('=').next().unwrap_or("")))
}

fn has_trailing_asset_query_param(segment: &str) -> bool {
    segment
        .split('#')
        .next()
        .unwrap_or("")
        .split('&')
        .skip(1)
        .any(|part| is_asset_query_key(part.split('=').next().unwrap_or("")))
}

fn head_ends_in_query(head: &str) -> bool {
    head.contains('?') && !head.contains('#')
}

fn validate_static_relative_path(path: &str) -> Option<&str> {
    if !path.starts_with("./") && !path.starts_with("../") {
        return None;
    }
    let file_name = path.rsplit('/').next()?;
    let (stem, ext) = file_name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(path)
}

/// Extract the static relative path before `?` or `#` when a dynamic import or Worker URL appends
/// a runtime cache-busting query/hash (e.g. `` `./x.js?t=${Date.now()}` `` or `'./x.js?v=' + n`).
/// Returns `None` for non-relative paths, paths without a file extension, asset queries (`?raw`,
/// `?url`, `?inline`, `?worker`), or strings containing `/` after `?`/`#`.
fn extract_static_path_before_query(head: &str) -> Option<&str> {
    let sep = head.find(['?', '#'])?;
    let path = validate_static_relative_path(&head[..sep])?;
    let after = &head[sep + 1..];
    if after.contains('/') {
        return None;
    }
    if head.as_bytes()[sep] == b'?' && has_asset_query_param(after) {
        return None;
    }
    Some(path)
}

fn collect_add_operands<'a>(
    e: &'a Expression<'a>,
    out: &mut [Option<&'a str>; 9],
    len: &mut usize,
) -> bool {
    let mut stack: Vec<&'a Expression<'a>> = Vec::with_capacity(out.len());
    stack.push(e);
    while let Some(cur) = stack.pop() {
        match cur.without_parentheses() {
            Expression::BinaryExpression(b) if b.operator == BinaryOperator::Addition => {
                // Each binary `+` increases total leaf count by 1; bail early on deep/long chains.
                if *len + stack.len() + 2 > out.len() {
                    return false;
                }
                stack.push(&b.right);
                stack.push(&b.left);
            }
            other => {
                if *len >= out.len() {
                    return false;
                }
                out[*len] = static_string(other);
                *len += 1;
            }
        }
    }
    true
}

fn runtime_query_static_path<'a>(e: &'a Expression<'a>) -> Option<std::borrow::Cow<'a, str>> {
    match e.without_parentheses() {
        Expression::TemplateLiteral(t) if !t.expressions.is_empty() => {
            let head = t.quasis.first()?.value.cooked.as_ref()?.as_str()?;
            let path = extract_static_path_before_query(head)?;
            let mut in_query = head_ends_in_query(head);
            for q in &t.quasis[1..] {
                if let Some(s) = q.value.cooked.as_ref().and_then(|c| c.as_str()) {
                    if s.contains('/') || (in_query && has_trailing_asset_query_param(s)) {
                        return None;
                    }
                    if s.contains('#') {
                        in_query = false;
                    }
                }
            }
            Some(std::borrow::Cow::Borrowed(path))
        }
        Expression::BinaryExpression(bin) if bin.operator == BinaryOperator::Addition => {
            let mut operands: [Option<&'a str>; 9] = [None; 9];
            let mut len = 0usize;
            if !collect_add_operands(e, &mut operands, &mut len) || len < 2 {
                return None;
            }
            let head = operands[0]?;
            let tail = &operands[1..len];

            // Merge static operands immediately adjacent to `head` so split query prefixes and
            // query keys (e.g. `'./x.js' + '?v=' + v`, `'./x.js?raw' + 'ness=' + v`,
            // `'./x.js?' + 'raw' + v`) are classified as complete tokens without dropping dynamic
            // operand boundaries.
            let head_extra = tail.iter().take_while(|o| o.is_some()).count();
            for seg in tail[head_extra..].iter().flatten() {
                if seg.contains('/') {
                    return None;
                }
            }
            let (path, mut in_query): (std::borrow::Cow<'a, str>, bool) = if head_extra == 0 {
                let path = extract_static_path_before_query(head)?;
                (std::borrow::Cow::Borrowed(path), head_ends_in_query(head))
            } else if let Some(sep) = head.find(['?', '#']) {
                let path = validate_static_relative_path(&head[..sep])?;
                let mut combined_after = String::from(&head[sep + 1..]);
                for seg in tail[..head_extra].iter().flatten() {
                    combined_after.push_str(seg);
                }
                if combined_after.contains('/') {
                    return None;
                }
                let is_query = head.as_bytes()[sep] == b'?';
                if is_query && has_asset_query_param(&combined_after) {
                    return None;
                }
                (
                    std::borrow::Cow::Borrowed(path),
                    is_query && !combined_after.contains('#'),
                )
            } else {
                let mut combined = String::from(head);
                for seg in tail[..head_extra].iter().flatten() {
                    combined.push_str(seg);
                }
                let sep = combined.find(['?', '#'])?;
                let path_str = validate_static_relative_path(&combined[..sep])?.to_string();
                let after = &combined[sep + 1..];
                if after.contains('/') {
                    return None;
                }
                let is_query = combined.as_bytes()[sep] == b'?';
                if is_query && has_asset_query_param(after) {
                    return None;
                }
                (
                    std::borrow::Cow::Owned(path_str),
                    is_query && !after.contains('#'),
                )
            };

            let mut idx = head_extra;
            while idx < tail.len() {
                let Some(first) = tail[idx] else {
                    idx += 1;
                    continue;
                };
                let start = idx;
                idx += 1;
                while idx < tail.len() && tail[idx].is_some() {
                    idx += 1;
                }
                if idx - start == 1 {
                    if in_query && has_trailing_asset_query_param(first) {
                        return None;
                    }
                    if first.contains('#') {
                        in_query = false;
                    }
                } else {
                    let mut combined = String::new();
                    for seg in tail[start..idx].iter().flatten() {
                        combined.push_str(seg);
                    }
                    if in_query && has_trailing_asset_query_param(&combined) {
                        return None;
                    }
                    if combined.contains('#') {
                        in_query = false;
                    }
                }
            }
            Some(path)
        }
        _ => None,
    }
}

fn static_or_query_busted_relative_path<'a>(
    e: &'a Expression<'a>,
) -> Option<std::borrow::Cow<'a, str>> {
    if let Some(s) = static_string(e) {
        return (s.starts_with("./") || s.starts_with("../"))
            .then_some(std::borrow::Cow::Borrowed(s));
    }
    runtime_query_static_path(e)
}

/// Unwrap `new URL("./x.js", import.meta.url)` or a `const` URL binding (and `.href`,
/// `.pathname`, `.toString()`, `String(...)`) used as the source of a dynamic `import(...)`.
/// Returns `(target, dep_span, optional_inline_new_expr_span)`.
fn import_url_target<'a>(
    e: &'a Expression<'a>,
    locals: &LocalBindings<'a>,
    shadows: &ShadowScopes<'a>,
) -> Option<(&'a str, oxc_span::Span, Option<oxc_span::Span>)> {
    match e.without_parentheses() {
        Expression::NewExpression(ne) => {
            url_target(ne).map(|t| (t, ne.arguments[0].span(), Some(ne.span)))
        }
        Expression::Identifier(id)
            if !locals.url_consts.is_empty() && !shadows.is_shadowed(id.name.as_str()) =>
        {
            locals
                .url_target(id.name.as_str())
                .map(|t| (t, id.span, None))
        }
        Expression::StaticMemberExpression(m)
            if matches!(m.property.name.as_str(), "href" | "pathname") =>
        {
            import_url_target(&m.object, locals, shadows)
        }
        Expression::CallExpression(c) => {
            if c.arguments.is_empty()
                && let Expression::StaticMemberExpression(m) = c.callee.without_parentheses()
                && m.property.name == "toString"
            {
                return import_url_target(&m.object, locals, shadows);
            }
            if c.arguments.len() == 1
                && matches!(c.callee.without_parentheses(), Expression::Identifier(i) if i.name == "String")
            {
                return c.arguments[0]
                    .as_expression()
                    .and_then(|arg| import_url_target(arg, locals, shadows));
            }
            None
        }
        _ => None,
    }
}

/// Whether the callee is the identifier or `a.b.c` member chain `name`, compared segment by
/// segment so no dotted string is built for the (many) calls that are not of interest.
fn callee_is(e: &Expression<'_>, name: &str) -> bool {
    match e.without_parentheses() {
        Expression::Identifier(i) => i.name == name,
        Expression::StaticMemberExpression(m) => name
            .strip_suffix(m.property.name.as_str())
            .and_then(|rest| rest.strip_suffix('.'))
            .is_some_and(|rest| callee_is(&m.object, rest)),
        _ => false,
    }
}

fn is_import_meta_url(e: &Expression<'_>) -> bool {
    match e.without_parentheses() {
        Expression::StaticMemberExpression(m) => {
            m.property.name == "url"
                && matches!(m.object.without_parentheses(), Expression::ImportMeta(_))
        }
        _ => false,
    }
}

/// `new URL("./x", import.meta.url)` -> `"./x"`. Directories (`"."`, `"../"`) are not modules.
fn url_target<'a>(ne: &'a NewExpression<'_>) -> Option<&'a str> {
    if !matches!(&ne.callee, Expression::Identifier(i) if i.name == "URL")
        || ne.arguments.len() != 2
    {
        return None;
    }
    let first = ne.arguments[0].as_expression()?;
    let second = ne.arguments[1].as_expression()?;
    if !is_import_meta_url(second) {
        return None;
    }
    static_string(first).filter(|s| !matches!(*s, "." | ".." | "") && !s.ends_with('/'))
}

fn relative(spec: &str) -> String {
    if spec.starts_with('.') || spec.starts_with('/') || spec.contains(':') {
        spec.to_string()
    } else {
        format!("./{spec}")
    }
}

fn export_name_of<'a>(n: &ModuleExportName<'a>) -> &'a str {
    match n {
        ModuleExportName::IdentifierName(i) => i.name.as_str(),
        ModuleExportName::IdentifierReference(i) => i.name.as_str(),
        ModuleExportName::StringLiteral(s) => s.value.as_str().unwrap_or_default(),
    }
}

impl<'a> Symbols<'a> {
    /// Record how to delete each specifier of `export { a, b }`: with the comma that separates
    /// it from a neighbour, or the whole statement when it is the only one.
    fn fix_specifiers(&mut self, specs: &[ExportSpecifier<'a>], statement: oxc_span::Span) {
        for (i, s) in specs.iter().enumerate() {
            let range = match (specs.len(), i) {
                (1, _) => (statement.start, statement.end),
                (n, i) if i + 1 < n => (s.span.start, specs[i + 1].span.start),
                (_, i) => (specs[i - 1].span.end, s.span.end),
            };
            self.list_fix(export_name_of(&s.exported), range);
        }
    }

    fn list_fix(&mut self, name: &'a str, range: (u32, u32)) {
        self.listed_fixes
            .entry(name)
            .and_modify(|r| *r = None)
            .or_insert(Some(range));
    }

    /// Relative index of the import `name` is bound by, if it is an import binding.
    #[inline]
    fn import_rel(&self, name: &str) -> Option<u32> {
        self.slots
            .get(name)
            .and_then(|s| (s.import != u32::MAX).then_some(s.import))
    }
}

impl<'a> Visit<'a> for AstVisitor<'a, '_, '_> {
    // Static ESM imports are already collected from `module_record` and contain no value/type references.
    fn visit_import_declaration(&mut self, _it: &ImportDeclaration<'a>) {}

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if let Some(&slot) = self.symbols.slots.get(it.name.as_str()) {
            if slot.import != u32::MAX {
                self.symbols.opaque.insert(slot.import as usize);
            } else if slot.export_local != u32::MAX {
                self.symbols.referenced.insert(slot.export_local as usize);
                self.symbols
                    .referenced_opaque
                    .insert(slot.export_local as usize);
            }
        }
    }

    /// `ns.a` reads one member of an import or exported local binding; it is not a whole-value use.
    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if let Expression::Identifier(id) = &it.object
            && let Some(&slot) = self.symbols.slots.get(id.name.as_str())
        {
            if slot.import != u32::MAX {
                if !self.symbols.opaque.contains(slot.import as usize) {
                    self.symbols
                        .members
                        .entry(slot.import)
                        .or_default()
                        .push(it.property.name.as_str());
                }
                return;
            } else if slot.export_local != u32::MAX {
                self.symbols.referenced.insert(slot.export_local as usize);
                return;
            }
        }
        if let Expression::CallExpression(call) = it.object.without_parentheses()
            && let Some(lit) = call.common_js_require()
            && let Some(spec) = lit.value.as_str()
        {
            self.symbols.extra_imports.push(ImportFact {
                specifier: spec.to_string(),
                imported: it.property.name.to_string(),
                local: None,
                is_type: false,
                module_system: ModuleSystem::Cjs,
                refs: UsedRefs::Opaque,
            });
            self.symbols.bound_requires.push(call.span.start);
        }
        walk::walk_static_member_expression(self, it);
    }

    /// `<Icons.Home />` reads one member of a namespace import without making it opaque.
    fn visit_jsx_member_expression(&mut self, it: &JSXMemberExpression<'a>) {
        if let JSXMemberExpressionObject::IdentifierReference(id) = &it.object
            && let Some(&slot) = self.symbols.slots.get(id.name.as_str())
        {
            if slot.import != u32::MAX {
                if !self.symbols.opaque.contains(slot.import as usize) {
                    self.symbols
                        .members
                        .entry(slot.import)
                        .or_default()
                        .push(it.property.name.as_str());
                }
                return;
            } else if slot.export_local != u32::MAX {
                self.symbols.referenced.insert(slot.export_local as usize);
                return;
            }
        }
        walk::walk_jsx_member_expression(self, it);
    }

    /// `ns.T` in a type position.
    fn visit_ts_qualified_name(&mut self, it: &TSQualifiedName<'a>) {
        if let TSTypeName::IdentifierReference(id) = &it.left
            && let Some(&slot) = self.symbols.slots.get(id.name.as_str())
        {
            if slot.import != u32::MAX {
                if !self.symbols.opaque.contains(slot.import as usize) {
                    self.symbols
                        .members
                        .entry(slot.import)
                        .or_default()
                        .push(it.right.name.as_str());
                }
                return;
            } else if slot.export_local != u32::MAX {
                self.symbols.referenced.insert(slot.export_local as usize);
                return;
            }
        }
        walk::walk_ts_qualified_name(self, it);
    }

    /// A type annotation `x: MyEnum` references the local export's type without reading all runtime
    /// enum members.
    fn visit_ts_type_reference(&mut self, it: &TSTypeReference<'a>) {
        if let TSTypeName::IdentifierReference(id) = &it.type_name
            && let Some(&slot) = self.symbols.slots.get(id.name.as_str())
        {
            if slot.import != u32::MAX {
                self.symbols.opaque.insert(slot.import as usize);
            } else if slot.export_local != u32::MAX {
                self.symbols.referenced.insert(slot.export_local as usize);
            }
            if let Some(args) = &it.type_arguments {
                self.visit_ts_type_parameter_instantiation(args);
            }
            return;
        }
        walk::walk_ts_type_reference(self, it);
    }

    /// `export { a, b }` lists names; it is not a use in the file. A re-exported namespace
    /// import is the exception: nothing narrows what the re-export's users read from it.
    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        self.symbols.fix_specifiers(&it.specifiers, it.span);
        for spec in &it.specifiers {
            if let ModuleExportName::IdentifierReference(id) = &spec.local
                && let Some(rel) = self.symbols.import_rel(&id.name)
            {
                self.symbols.reexported_imports.push((
                    export_name_of(&spec.exported),
                    self.symbols.first.imports + rel as usize,
                ));
            }
        }
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        self.symbols.fix_specifiers(&it.specifiers, it.span);
        walk::walk_export_from_declaration(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        if let Some(name) = &it.exported {
            self.symbols
                .list_fix(export_name_of(name), (it.span.start, it.span.end));
        }
        walk::walk_export_all_declaration(self, it);
    }

    fn visit_export_declaration(&mut self, it: &ExportDeclaration<'a>) {
        self.symbols
            .keyword_fixes
            .push((it.span.start, (it.span.start, it.declaration.span().start)));
        walk::walk_export_declaration(self, it);
    }

    fn visit_block_statement(&mut self, it: &BlockStatement<'a>) {
        if self.locals.is_empty() {
            walk::walk_block_statement(self, it);
            return;
        }
        let mark = self.shadows.mark();
        self.shadows.push_block_decls(&it.body, self.locals);
        walk::walk_block_statement(self, it);
        self.shadows.restore(mark);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if self.locals.is_empty() {
            walk::walk_function(self, it, flags);
            return;
        }
        let mark = self.shadows.mark();
        if it.is_expression()
            && let Some(id) = &it.id
        {
            self.shadows.push_if_tracked(id.name.as_str(), self.locals);
        }
        self.shadows.push_params(&it.params, self.locals);
        if let Some(body) = &it.body {
            self.shadows.push_block_decls(&body.statements, self.locals);
            self.shadows
                .push_hoisted_vars(&body.statements, self.locals);
        }
        walk::walk_function(self, it, flags);
        self.shadows.restore(mark);
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        if self.locals.is_empty() {
            walk::walk_arrow_function_expression(self, it);
            return;
        }
        let mark = self.shadows.mark();
        self.shadows.push_params(&it.params, self.locals);
        if let ArrowFunctionBody::FunctionBody(body) = &it.body {
            self.shadows.push_block_decls(&body.statements, self.locals);
            self.shadows
                .push_hoisted_vars(&body.statements, self.locals);
        }
        walk::walk_arrow_function_expression(self, it);
        self.shadows.restore(mark);
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        if self.locals.is_empty() {
            walk::walk_catch_clause(self, it);
            return;
        }
        let mark = self.shadows.mark();
        if let Some(param) = &it.param {
            self.shadows.push_pattern(&param.pattern, self.locals);
        }
        walk::walk_catch_clause(self, it);
        self.shadows.restore(mark);
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        if self.locals.is_empty() {
            walk::walk_for_statement(self, it);
            return;
        }
        let mark = self.shadows.mark();
        if let Some(ForStatementInit::VariableDeclaration(v)) = &it.init {
            for d in &v.declarations {
                self.shadows.push_pattern(&d.id, self.locals);
            }
        }
        walk::walk_for_statement(self, it);
        self.shadows.restore(mark);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        if self.locals.is_empty() {
            walk::walk_for_in_statement(self, it);
            return;
        }
        let mark = self.shadows.mark();
        if let ForStatementLeft::VariableDeclaration(v) = &it.left {
            for d in &v.declarations {
                self.shadows.push_pattern(&d.id, self.locals);
            }
        }
        walk::walk_for_in_statement(self, it);
        self.shadows.restore(mark);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if self.locals.is_empty() {
            walk::walk_for_of_statement(self, it);
            return;
        }
        let mark = self.shadows.mark();
        if let ForStatementLeft::VariableDeclaration(v) = &it.left {
            for d in &v.declarations {
                self.shadows.push_pattern(&d.id, self.locals);
            }
        }
        walk::walk_for_of_statement(self, it);
        self.shadows.restore(mark);
    }

    fn visit_statement(&mut self, it: &Statement<'a>) {
        let prev = self.stmt_start;
        self.stmt_start = Some(it.span().start);
        walk::walk_statement(self, it);
        self.stmt_start = prev;
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        let prev_skip = self.skip_url_new;
        if let Some(span) = visit_import_expr_deps(
            it,
            self.b,
            self.offset,
            self.stmt_start,
            self.locals,
            &self.shadows,
        ) {
            self.skip_url_new = Some(span);
        }
        walk::walk_import_expression(self, it);
        self.skip_url_new = prev_skip;
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        visit_call_deps(
            it,
            self.b,
            self.offset,
            self.stmt_start,
            self.locals,
            &self.shadows,
        );
        if let Some(lit) = it.common_js_require() {
            if let Some(spec) = lit.value.as_str()
                && !self.symbols.bound_requires.contains(&it.span.start)
            {
                self.symbols.extra_imports.push(ImportFact {
                    specifier: spec.to_string(),
                    imported: "*".to_string(),
                    local: None,
                    is_type: false,
                    module_system: ModuleSystem::Cjs,
                    refs: UsedRefs::Opaque,
                });
            }
        } else if let Some((spec, _)) = inline_create_require_arg(it) {
            self.symbols.extra_imports.push(ImportFact {
                specifier: spec.to_string(),
                imported: "*".to_string(),
                local: None,
                is_type: false,
                module_system: ModuleSystem::Cjs,
                refs: UsedRefs::Opaque,
            });
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if self.skip_url_new != Some(it.span) {
            visit_new_deps(it, self.b, self.offset, self.stmt_start);
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        visit_ts_import_equals_deps(it, self.b, self.offset, self.stmt_start);
        walk::walk_ts_import_equals_declaration(self, it);
    }

    fn visit_ts_indexed_access_type(&mut self, it: &TSIndexedAccessType<'a>) {
        // `(typeof import("./a"))["v3"]` or `import("./a")["v3"]` credits only `"v3"`.
        if let Some(imp) = unwrap_ts_import_type(&it.object_type)
            && imp.qualifier.is_none()
            && let TSType::TSLiteralType(lit) = unwrap_ts_parens(&it.index_type)
            && let TSLiteral::StringLiteral(key) = &lit.literal
            && let Some(spec) = imp.source.value.as_str()
            && let Some(member) = key.value.as_str()
        {
            self.push(
                spec,
                DepKinds::TYPE_IMPORT | DepKinds::TYPE_ONLY,
                ModuleSystem::Esm,
                imp.source.span,
            );
            // Dotted export names (e.g. `export { v as "a.b" }`) collide with `exports.rs`'s
            // `export.member` encoding, so fall back to an opaque namespace reference.
            let imported = if member.is_empty() || member.contains('.') {
                "*".to_string()
            } else {
                member.to_string()
            };
            self.symbols.extra_imports.push(ImportFact {
                specifier: spec.to_string(),
                imported,
                local: None,
                is_type: true,
                module_system: ModuleSystem::Esm,
                refs: UsedRefs::Opaque,
            });
            if let Some(args) = &imp.type_arguments {
                self.visit_ts_type_parameter_instantiation(args);
            }
            return;
        }
        walk::walk_ts_indexed_access_type(self, it);
    }

    fn visit_ts_import_type(&mut self, it: &TSImportType<'a>) {
        if let Some(v) = it.source.value.as_str() {
            self.push(
                v,
                DepKinds::TYPE_IMPORT | DepKinds::TYPE_ONLY,
                ModuleSystem::Esm,
                it.source.span,
            );
            let (imported, refs) = match &it.qualifier {
                Some(q) => import_type_qualifier_parts(q),
                None => ("*".to_string(), UsedRefs::Opaque),
            };
            self.symbols.extra_imports.push(ImportFact {
                specifier: v.to_string(),
                imported,
                local: None,
                is_type: true,
                module_system: ModuleSystem::Esm,
                refs,
            });
        }
        walk::walk_ts_import_type(self, it);
    }
}
