//! Pure, zero-I/O static extraction of entry points and package references from tool
//! configuration files (Vite, Jest, Vitest, Playwright, Storybook, Babel) and Vite HTML files.
//!
//! JS/TS config files are parsed with `oxc_parser` using the caller's `&Allocator` and evaluated
//! statically into `serde_json::Value`; no ASTs are retained after return.

use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, ArrowFunctionExpression,
    AssignmentOperator, AssignmentTarget, BinaryOperator, BindingPattern, Declaration,
    ExportDefaultDeclarationKind, Expression, FormalParameters, Function, FunctionBody,
    LogicalOperator, MemberExpression, ObjectPropertyKind, PropertyKey, Statement,
    VariableDeclaration,
};
use oxc_parser::Parser;
use oxc_span::SourceType;
use oxc_syntax::module_record::ImportImportName;
use oxcruise_core::ToolConfigFact;
pub use oxcruise_core::bare_package_name;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Map, Value};

const PROVIDE_PLUGIN_KEY: &str = "__oxcruiseProvidePlugin";
const PROVIDE_PLUGIN_LOCAL_KEY: &str = "__oxcruiseProvideLocal";
const ROLLUP_BABEL_KEY: &str = "__oxcruiseRollupBabel";

/// Maximum total JSON value nodes evaluated/cloned across a single JS/TS config file so chained
/// local helper calls (e.g. `pair(x) => [x, x]`) cannot grow memory exponentially.
const MAX_EVAL_NODES: usize = 32_768;
/// Maximum total string bytes allocated/cloned across a single JS/TS config file so repeated
/// string concatenation (`s1 = s0 + s0`) or large local clones cannot OOM.
const MAX_EVAL_BYTES: usize = 2 * 1024 * 1024;
/// Maximum expression nodes visited while scanning `require(...)` calls.
const MAX_REQUIRE_SCAN_NODES: usize = 65_536;

#[derive(Clone, Copy)]
enum LocalFn<'a> {
    Function(&'a Function<'a>),
    Arrow(&'a ArrowFunctionExpression<'a>),
}

/// Local identifier bindings imported from specific tool packages that carry semantic options.
struct ConfigEvalCtx<'a> {
    fns: FxHashMap<&'a str, LocalFn<'a>>,
    rollup_babel_fns: FxHashSet<&'a str>,
    import_x_bindings: FxHashSet<&'a str>,
    import_x_flat_configs: FxHashSet<&'a str>,
    next_intl_fns: FxHashSet<&'a str>,
    extra_imports: FxHashSet<String>,
    extra_entries: Vec<String>,
    /// Variable bindings whose evaluated value came from a resolved-local path expression
    /// (`path.resolve`, `path.join`, `new URL`, `__dirname`, `require.resolve("./...")`).
    local_path_vars: FxHashSet<String>,
    /// Set whenever evaluating the current expression touches a resolved-local path expression.
    saw_local_path: bool,
    remaining_nodes: usize,
    remaining_bytes: usize,
}

impl Default for ConfigEvalCtx<'_> {
    fn default() -> Self {
        Self {
            fns: FxHashMap::default(),
            rollup_babel_fns: FxHashSet::default(),
            import_x_bindings: FxHashSet::default(),
            import_x_flat_configs: FxHashSet::default(),
            next_intl_fns: FxHashSet::default(),
            extra_imports: FxHashSet::default(),
            extra_entries: Vec::new(),
            local_path_vars: FxHashSet::default(),
            saw_local_path: false,
            remaining_nodes: MAX_EVAL_NODES,
            remaining_bytes: MAX_EVAL_BYTES,
        }
    }
}

impl ConfigEvalCtx<'_> {
    fn charge_nodes(&mut self, n: usize) -> bool {
        if self.remaining_nodes < n {
            self.remaining_nodes = 0;
            return false;
        }
        self.remaining_nodes -= n;
        true
    }

    fn charge_bytes(&mut self, n: usize) -> bool {
        if self.remaining_bytes < n {
            self.remaining_bytes = 0;
            return false;
        }
        self.remaining_bytes -= n;
        true
    }

    fn exhausted(&self) -> bool {
        self.remaining_nodes == 0 || self.remaining_bytes == 0
    }

    fn clone_value(&mut self, val: &Value) -> Value {
        let (nodes, bytes) = count_value_cost(
            val,
            self.remaining_nodes.saturating_add(1),
            self.remaining_bytes.saturating_add(1),
        );
        if !self.charge_nodes(nodes) || !self.charge_bytes(bytes) {
            return Value::Null;
        }
        val.clone()
    }

    fn clone_locals(
        &mut self,
        locals: Option<&FxHashMap<String, Value>>,
    ) -> Option<FxHashMap<String, Value>> {
        let Some(map) = locals else {
            return Some(FxHashMap::default());
        };
        let mut out = FxHashMap::with_capacity_and_hasher(map.len(), Default::default());
        for (k, v) in map {
            if !self.charge_bytes(k.len()) {
                return None;
            }
            let cloned = if v.is_null() {
                Value::Null
            } else {
                let c = self.clone_value(v);
                if c.is_null() && self.exhausted() {
                    return None;
                }
                c
            };
            out.insert(k.clone(), cloned);
        }
        Some(out)
    }
}

fn count_value_cost(val: &Value, node_limit: usize, byte_limit: usize) -> (usize, usize) {
    let mut nodes = 1usize;
    let mut bytes = match val {
        Value::String(s) => s.len(),
        _ => 0,
    };
    if nodes >= node_limit || bytes >= byte_limit {
        return (nodes.min(node_limit), bytes.min(byte_limit));
    }
    match val {
        Value::Array(arr) => {
            for item in arr {
                let (n, b) = count_value_cost(item, node_limit - nodes, byte_limit - bytes);
                nodes = nodes.saturating_add(n);
                bytes = bytes.saturating_add(b);
                if nodes >= node_limit || bytes >= byte_limit {
                    return (nodes.min(node_limit), bytes.min(byte_limit));
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                bytes = bytes.saturating_add(k.len());
                if bytes >= byte_limit {
                    return (nodes.min(node_limit), byte_limit);
                }
                let (n, b) = count_value_cost(v, node_limit - nodes, byte_limit - bytes);
                nodes = nodes.saturating_add(n);
                bytes = bytes.saturating_add(b);
                if nodes >= node_limit || bytes >= byte_limit {
                    return (nodes.min(node_limit), bytes.min(byte_limit));
                }
            }
        }
        _ => {}
    }
    (nodes, bytes)
}

/// Lexical lookup scope: optional per-call local bindings shadowing the module's top-level scope.
#[derive(Clone, Copy)]
struct EvalEnv<'a> {
    top: &'a FxHashMap<String, Value>,
    locals: Option<&'a FxHashMap<String, Value>>,
}

impl<'a> EvalEnv<'a> {
    fn root(top: &'a FxHashMap<String, Value>) -> Self {
        Self { top, locals: None }
    }

    fn with_locals(
        top: &'a FxHashMap<String, Value>,
        locals: &'a FxHashMap<String, Value>,
    ) -> Self {
        Self {
            top,
            locals: Some(locals),
        }
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        self.locals
            .and_then(|l| l.get(name))
            .or_else(|| self.top.get(name))
    }
}

/// Result of statically evaluating a JS/TS configuration file.
#[derive(Debug, Default, Clone)]
pub struct JsConfigEval {
    /// Statically evaluated default / `module.exports` value (`Value::Null` if dynamic).
    pub value: Value,
    /// Bare npm package names imported via static `import`/`export` or `require(...)`.
    pub imports: Vec<String>,
    /// Extra relative entry paths discovered from plugin factory calls (e.g. `createNextIntlPlugin`).
    pub extra_entries: Vec<String>,
}

/// Parse a JS/TS configuration file and statically evaluate its exported config value.
pub fn eval_js_config(path: &Path, source: &str, allocator: &Allocator) -> JsConfigEval {
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::tsx());
    let ret = Parser::new(allocator, source, source_type)
        .with_options(crate::parse_options())
        .parse();
    if ret.fatal_error {
        return JsConfigEval::default();
    }

    let mut import_set: FxHashSet<String> = FxHashSet::default();
    let mut ctx = ConfigEvalCtx::default();
    if let Some(record) = &ret.module_record {
        for spec in record.requested_modules.keys() {
            if let Some(pkg) = bare_package_name(spec.as_str()) {
                import_set.insert(pkg);
            }
        }
        for entry in &record.import_entries {
            let spec = entry.module_request.name.as_str();
            let local = entry.local_name.name.as_str();
            if matches!(
                bare_package_name(spec).as_deref(),
                Some("@rollup/plugin-babel" | "rollup-plugin-babel")
            ) {
                match &entry.import_name {
                    ImportImportName::Default(_) => {
                        ctx.rollup_babel_fns.insert(local);
                    }
                    ImportImportName::Name(n)
                        if matches!(
                            n.name.as_str(),
                            "babel" | "getBabelOutputPlugin" | "default"
                        ) =>
                    {
                        ctx.rollup_babel_fns.insert(local);
                    }
                    _ => {}
                }
            } else if bare_package_name(spec).as_deref() == Some("eslint-plugin-import-x") {
                match &entry.import_name {
                    ImportImportName::Default(_) | ImportImportName::NamespaceObject => {
                        ctx.import_x_bindings.insert(local);
                    }
                    ImportImportName::Name(n) if n.name.as_str() == "flatConfigs" => {
                        ctx.import_x_flat_configs.insert(local);
                    }
                    _ => {}
                }
            } else if spec == "next-intl/plugin"
                && matches!(entry.import_name, ImportImportName::Default(_))
            {
                ctx.next_intl_fns.insert(local);
            }
        }
    }

    for stmt in &ret.program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id
                    && f.body.is_some()
                {
                    ctx.fns
                        .insert(id.name.as_str(), LocalFn::Function(f.as_ref()));
                }
            }
            Statement::ExportDeclaration(exp) => {
                if let Declaration::FunctionDeclaration(f) = &exp.declaration
                    && let Some(id) = &f.id
                    && f.body.is_some()
                {
                    ctx.fns
                        .insert(id.name.as_str(), LocalFn::Function(f.as_ref()));
                }
            }
            _ => {}
        }
    }

    let mut env: FxHashMap<String, Value> = FxHashMap::default();
    let mut exported: Option<Value> = None;

    fn eval_top_var_decl<'a>(
        decl: &'a VariableDeclaration<'a>,
        env: &mut FxHashMap<String, Value>,
        import_set: &mut FxHashSet<String>,
        ctx: &mut ConfigEvalCtx<'a>,
    ) {
        for d in &decl.declarations {
            if let Some(init) = &d.init {
                collect_requires(init, import_set);
                record_cjs_plugin_binding(&d.id, init, ctx);
                if let Some(id) = d.id.get_binding_identifier() {
                    match init.without_parentheses() {
                        Expression::ArrowFunctionExpression(f) => {
                            ctx.fns.insert(id.name.as_str(), LocalFn::Arrow(f.as_ref()));
                        }
                        Expression::FunctionExpression(f) if f.body.is_some() => {
                            ctx.fns
                                .insert(id.name.as_str(), LocalFn::Function(f.as_ref()));
                        }
                        _ => {}
                    }
                    let prev_local = std::mem::replace(&mut ctx.saw_local_path, false);
                    let val = eval_expr(init, EvalEnv::root(env), ctx, 0);
                    let was_local = std::mem::replace(&mut ctx.saw_local_path, prev_local);
                    if !val.is_null() {
                        env.insert(id.name.to_string(), val);
                        if was_local {
                            ctx.local_path_vars.insert(id.name.to_string());
                        } else {
                            ctx.local_path_vars.remove(id.name.as_str());
                        }
                    }
                }
            }
        }
    }

    for stmt in &ret.program.body {
        match stmt {
            Statement::VariableDeclaration(decl) => {
                eval_top_var_decl(decl, &mut env, &mut import_set, &mut ctx);
            }
            Statement::ExportDeclaration(exp) => {
                if let Declaration::VariableDeclaration(decl) = &exp.declaration {
                    eval_top_var_decl(decl, &mut env, &mut import_set, &mut ctx);
                }
            }
            Statement::ExportDefaultDeclaration(decl) => {
                exported = Some(match &decl.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => f
                        .body
                        .as_deref()
                        .map(|b| {
                            eval_body_with_shadowed_params(
                                &f.params,
                                b,
                                EvalEnv::root(&env),
                                &mut ctx,
                                0,
                            )
                        })
                        .unwrap_or(Value::Null),
                    other => other
                        .as_expression()
                        .map(|e| {
                            collect_requires(e, &mut import_set);
                            eval_expr(e, EvalEnv::root(&env), &mut ctx, 0)
                        })
                        .unwrap_or(Value::Null),
                });
            }
            Statement::ExportNamedDeclaration(decl) => {
                for spec in &decl.specifiers {
                    if spec.exported.name() == "default"
                        && let Some(val) = env.get(spec.local.name().as_str())
                    {
                        exported = Some(ctx.clone_value(val));
                    }
                }
            }
            Statement::TSExportAssignment(assign) => {
                collect_requires(&assign.expression, &mut import_set);
                exported = Some(eval_expr(
                    &assign.expression,
                    EvalEnv::root(&env),
                    &mut ctx,
                    0,
                ));
            }
            Statement::ExpressionStatement(expr_stmt) => {
                collect_requires(&expr_stmt.expression, &mut import_set);
                if let Expression::AssignmentExpression(assign) = &expr_stmt.expression {
                    if let Some(rhs) = cjs_export_rhs(assign) {
                        exported = Some(eval_expr(rhs, EvalEnv::root(&env), &mut ctx, 0));
                    } else if assign.operator == AssignmentOperator::Assign
                        && let Some((root, path)) = static_assignment_path(&assign.left)
                    {
                        let val = eval_expr(&assign.right, EvalEnv::root(&env), &mut ctx, 0);
                        if !val.is_null() {
                            if root == "module" && path.first().is_some_and(|k| k == "exports") {
                                if path.len() > 1 {
                                    let target =
                                        exported.get_or_insert_with(|| Value::Object(Map::new()));
                                    set_nested_property(target, &path[1..], val);
                                }
                            } else if let Some(target) = env.get_mut(root) {
                                set_nested_property(target, &path, val);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    import_set.extend(ctx.extra_imports);
    let mut imports: Vec<String> = import_set.into_iter().collect();
    imports.sort();
    let extra_entries = normalize_and_dedup_entries(ctx.extra_entries);
    JsConfigEval {
        value: exported.unwrap_or(Value::Null),
        imports,
        extra_entries,
    }
}

fn record_cjs_plugin_binding<'a>(
    id: &oxc_ast::ast::BindingPattern<'a>,
    init: &Expression<'a>,
    ctx: &mut ConfigEvalCtx<'a>,
) {
    let Expression::CallExpression(call) = init.without_parentheses() else {
        return;
    };
    let Expression::Identifier(callee) = call.callee.without_parentheses() else {
        return;
    };
    if callee.name != "require" {
        return;
    }
    let Some(Argument::StringLiteral(s)) = call.arguments.first() else {
        return;
    };
    let Some(raw_spec) = s.value.as_str() else {
        return;
    };
    if raw_spec == "next-intl/plugin"
        && let Some(bind) = id.get_binding_identifier()
    {
        ctx.next_intl_fns.insert(bind.name.as_str());
        return;
    }
    let Some(pkg) = bare_package_name(raw_spec) else {
        return;
    };
    if pkg == "@rollup/plugin-babel" || pkg == "rollup-plugin-babel" {
        if let Some(bind) = id.get_binding_identifier() {
            ctx.rollup_babel_fns.insert(bind.name.as_str());
        } else if let oxc_ast::ast::BindingPattern::ObjectPattern(obj) = id {
            for prop in &obj.properties {
                if let Some(key) = prop.key.static_name()
                    && matches!(
                        key.as_str(),
                        Some("babel" | "getBabelOutputPlugin" | "default")
                    )
                    && let Some(bind) = prop.value.get_binding_identifier()
                {
                    ctx.rollup_babel_fns.insert(bind.name.as_str());
                }
            }
        }
    } else if pkg == "eslint-plugin-import-x" {
        if let Some(bind) = id.get_binding_identifier() {
            ctx.import_x_bindings.insert(bind.name.as_str());
        } else if let oxc_ast::ast::BindingPattern::ObjectPattern(obj) = id {
            for prop in &obj.properties {
                if let Some(key) = prop.key.static_name()
                    && key.as_str() == Some("flatConfigs")
                    && let Some(bind) = prop.value.get_binding_identifier()
                {
                    ctx.import_x_flat_configs.insert(bind.name.as_str());
                }
            }
        }
    }
}

fn static_assignment_path<'a>(target: &'a AssignmentTarget<'a>) -> Option<(&'a str, Vec<String>)> {
    let mut keys: Vec<String> = Vec::new();
    let MemberExpression::StaticMemberExpression(first) = target.as_member_expression()? else {
        return None;
    };
    let mut cur: &oxc_ast::ast::StaticMemberExpression<'a> = first;
    keys.push(cur.property.name.to_string());
    while keys.len() < 8 {
        match cur.object.without_parentheses() {
            Expression::Identifier(id) => {
                keys.reverse();
                return Some((id.name.as_str(), keys));
            }
            Expression::StaticMemberExpression(next) => {
                keys.push(next.property.name.to_string());
                cur = next;
            }
            _ => return None,
        }
    }
    None
}

fn set_nested_property(target: &mut Value, path: &[String], val: Value) {
    let Some((first, rest)) = path.split_first() else {
        return;
    };
    let Value::Object(map) = target else {
        return;
    };
    if rest.is_empty() {
        map.insert(first.clone(), val);
    } else {
        let entry = map
            .entry(first.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        set_nested_property(entry, rest, val);
    }
}

/// Return the RHS of `module.exports = rhs`, `exports.default = rhs`, or chained
/// `exports = module.exports = rhs`.
fn cjs_export_rhs<'a>(
    assign: &'a oxc_ast::ast::AssignmentExpression<'a>,
) -> Option<&'a Expression<'a>> {
    if is_cjs_export_target(&assign.left) {
        return Some(&assign.right);
    }
    if assign.operator == AssignmentOperator::Assign
        && matches!(
            &assign.left,
            AssignmentTarget::AssignmentTargetIdentifier(id) if id.name == "exports"
        )
        && let Expression::AssignmentExpression(inner) = assign.right.without_parentheses()
        && is_cjs_export_target(&inner.left)
    {
        return Some(&inner.right);
    }
    None
}

fn is_cjs_export_target(target: &AssignmentTarget<'_>) -> bool {
    let Some(member) = target.as_member_expression() else {
        return false;
    };
    let oxc_ast::ast::MemberExpression::StaticMemberExpression(s) = member else {
        return false;
    };
    let Expression::Identifier(obj) = &s.object else {
        return false;
    };
    (obj.name == "module" && s.property.name == "exports")
        || (obj.name == "exports" && s.property.name == "default")
}

/// Collect bare package specifiers from `require("...")` calls inside an expression iteratively
/// so deeply nested postfix chains (`f()()()...`, `a!!!!...`) cannot overflow the call stack.
fn collect_requires(expr: &Expression<'_>, out: &mut FxHashSet<String>) {
    let mut stack: Vec<&Expression<'_>> = vec![expr];
    let mut visited = 0usize;
    while let Some(cur) = stack.pop() {
        visited += 1;
        if visited > MAX_REQUIRE_SCAN_NODES {
            break;
        }
        match cur {
            Expression::CallExpression(call) => {
                if let Expression::Identifier(id) = &call.callee
                    && id.name == "require"
                    && let Some(Argument::StringLiteral(s)) = call.arguments.first()
                    && let Some(raw) = s.value.as_str()
                    && let Some(pkg) = bare_package_name(raw)
                {
                    out.insert(pkg);
                }
                for arg in call.arguments.iter().rev() {
                    if let Some(e) = arg.as_expression() {
                        stack.push(e);
                    }
                }
                stack.push(&call.callee);
            }
            Expression::ArrayExpression(arr) => {
                for el in arr.elements.iter().rev() {
                    match el {
                        ArrayExpressionElement::SpreadElement(s) => stack.push(&s.argument),
                        other => {
                            if let Some(e) = other.as_expression() {
                                stack.push(e);
                            }
                        }
                    }
                }
            }
            Expression::ObjectExpression(obj) => {
                for prop in obj.properties.iter().rev() {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => stack.push(&p.value),
                        ObjectPropertyKind::SpreadProperty(s) => stack.push(&s.argument),
                        ObjectPropertyKind::MethodProperty(_) => {}
                    }
                }
            }
            Expression::ParenthesizedExpression(p) => stack.push(&p.expression),
            Expression::TSAsExpression(e) => stack.push(&e.expression),
            Expression::TSSatisfiesExpression(e) => stack.push(&e.expression),
            Expression::TSNonNullExpression(e) => stack.push(&e.expression),
            Expression::TSTypeAssertion(e) => stack.push(&e.expression),
            Expression::AssignmentExpression(a) => stack.push(&a.right),
            Expression::ArrowFunctionExpression(f) => match &f.body {
                ArrowFunctionBody::FunctionBody(b) => {
                    for stmt in b.statements.iter().rev() {
                        if let Statement::ReturnStatement(r) = stmt
                            && let Some(arg) = &r.argument
                        {
                            stack.push(arg);
                        } else if let Statement::ExpressionStatement(e) = stmt {
                            stack.push(&e.expression);
                        }
                    }
                }
                other => {
                    if let Some(e) = other.as_expression() {
                        stack.push(e);
                    }
                }
            },
            _ => {}
        }
    }
}

const MAX_EVAL_DEPTH: u8 = 16;

fn eval_body_with_shadowed_params(
    params: &FormalParameters<'_>,
    body: &FunctionBody<'_>,
    env: EvalEnv<'_>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> Value {
    if params.items.is_empty() && params.rest.is_none() {
        return eval_function_body(body, env, ctx, depth);
    }
    let Some(mut locals) = ctx.clone_locals(env.locals) else {
        return Value::Null;
    };
    for p in &params.items {
        shadow_pattern_names(&p.pattern, &mut locals);
    }
    if let Some(rest) = &params.rest {
        shadow_pattern_names(&rest.rest.argument, &mut locals);
    }
    eval_function_body(body, EvalEnv::with_locals(env.top, &locals), ctx, depth)
}

fn eval_function_body(
    body: &FunctionBody<'_>,
    env: EvalEnv<'_>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> Value {
    if depth >= MAX_EVAL_DEPTH || ctx.exhausted() {
        return Value::Null;
    }
    let mut owned_locals: Option<FxHashMap<String, Value>> = None;
    for stmt in &body.statements {
        match stmt {
            Statement::VariableDeclaration(decl) => {
                for d in &decl.declarations {
                    let current = owned_locals
                        .as_ref()
                        .map_or(env, |l| EvalEnv::with_locals(env.top, l));
                    let val = d
                        .init
                        .as_ref()
                        .map(|init| eval_expr(init, current, ctx, depth + 1))
                        .unwrap_or(Value::Null);
                    let locals = match &mut owned_locals {
                        Some(l) => l,
                        None => {
                            let Some(cloned) = ctx.clone_locals(env.locals) else {
                                return Value::Null;
                            };
                            owned_locals.insert(cloned)
                        }
                    };
                    if let Some(id) = d.id.get_binding_identifier() {
                        // Always insert (even `Value::Null`) so dynamic locals shadow top-level bindings.
                        locals.insert(id.name.to_string(), val);
                    } else {
                        shadow_pattern_names(&d.id, locals);
                    }
                }
            }
            Statement::ExpressionStatement(e) if body.statements.len() == 1 => {
                let current = owned_locals
                    .as_ref()
                    .map_or(env, |l| EvalEnv::with_locals(env.top, l));
                return eval_expr(&e.expression, current, ctx, depth + 1);
            }
            Statement::ExpressionStatement(e) => {
                if let Expression::AssignmentExpression(assign) = &e.expression
                    && assign.operator == AssignmentOperator::Assign
                    && let Some((root, path)) = static_assignment_path(&assign.left)
                {
                    let current = owned_locals
                        .as_ref()
                        .map_or(env, |l| EvalEnv::with_locals(env.top, l));
                    if current.get(root).is_some() {
                        let val = eval_expr(&assign.right, current, ctx, depth + 1);
                        if !val.is_null() {
                            let locals = match &mut owned_locals {
                                Some(l) => l,
                                None => {
                                    let Some(cloned) = ctx.clone_locals(env.locals) else {
                                        return Value::Null;
                                    };
                                    owned_locals.insert(cloned)
                                }
                            };
                            if !locals.contains_key(root)
                                && let Some(top_val) = env.top.get(root)
                            {
                                let cloned = ctx.clone_value(top_val);
                                if !cloned.is_null() {
                                    locals.insert(root.to_string(), cloned);
                                }
                            }
                            if let Some(target) = locals.get_mut(root) {
                                set_nested_property(target, &path, val);
                            }
                        }
                    }
                }
            }
            Statement::ReturnStatement(r) => {
                let current = owned_locals
                    .as_ref()
                    .map_or(env, |l| EvalEnv::with_locals(env.top, l));
                return r
                    .argument
                    .as_ref()
                    .map(|a| eval_expr(a, current, ctx, depth + 1))
                    .unwrap_or(Value::Null);
            }
            _ => {}
        }
    }
    Value::Null
}

fn eval_expr(
    expr: &Expression<'_>,
    env: EvalEnv<'_>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> Value {
    if depth >= MAX_EVAL_DEPTH || ctx.exhausted() || !ctx.charge_nodes(1) {
        return Value::Null;
    }
    match expr {
        Expression::ParenthesizedExpression(p) => eval_expr(&p.expression, env, ctx, depth + 1),
        Expression::TSAsExpression(e) => eval_expr(&e.expression, env, ctx, depth + 1),
        Expression::TSSatisfiesExpression(e) => eval_expr(&e.expression, env, ctx, depth + 1),
        Expression::TSNonNullExpression(e) => eval_expr(&e.expression, env, ctx, depth + 1),
        Expression::TSTypeAssertion(e) => eval_expr(&e.expression, env, ctx, depth + 1),
        Expression::TSInstantiationExpression(e) => eval_expr(&e.expression, env, ctx, depth + 1),
        Expression::StringLiteral(s) => s
            .value
            .as_str()
            .filter(|v| ctx.charge_bytes(v.len()))
            .map(|v| Value::String(v.to_string()))
            .unwrap_or(Value::Null),
        Expression::BooleanLiteral(b) => Value::Bool(b.value),
        Expression::NumericLiteral(n) => serde_json::Number::from_f64(n.value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Expression::Identifier(id) => {
            let name = id.name.as_str();
            if matches!(name, "__dirname" | "rootDir") {
                return Value::String(".".to_string());
            }
            if !env.locals.is_some_and(|l| l.contains_key(name))
                && ctx.local_path_vars.contains(name)
            {
                ctx.saw_local_path = true;
            }
            env.get(name)
                .map(|v| ctx.clone_value(v))
                .unwrap_or(Value::Null)
        }
        Expression::TemplateLiteral(tpl) => eval_template(tpl, env, ctx, depth + 1),
        Expression::BinaryExpression(bin) if bin.operator == BinaryOperator::Addition => {
            let left = eval_expr(&bin.left, env, ctx, depth + 1);
            let right = eval_expr(&bin.right, env, ctx, depth + 1);
            match (left.as_str(), right.as_str()) {
                (Some("."), Some(r)) => {
                    if !ctx.charge_bytes(r.len()) {
                        return Value::Null;
                    }
                    let norm = normalize_rel_path(r);
                    ctx.saw_local_path = true;
                    Value::String(norm)
                }
                (Some(l), Some(r)) => {
                    let Some(total) = l.len().checked_add(r.len()) else {
                        return Value::Null;
                    };
                    if !ctx.charge_bytes(total) {
                        return Value::Null;
                    }
                    Value::String(format!("{l}{r}"))
                }
                _ => Value::Null,
            }
        }
        Expression::ArrayExpression(arr) => {
            let mut out = Vec::with_capacity(arr.elements.len());
            for el in &arr.elements {
                match el {
                    ArrayExpressionElement::SpreadElement(s) => {
                        if let Value::Array(items) = eval_expr(&s.argument, env, ctx, depth + 1) {
                            out.extend(items);
                        }
                    }
                    other => {
                        if let Some(e) = other.as_expression() {
                            let v = eval_expr(e, env, ctx, depth + 1);
                            if !v.is_null() {
                                out.push(v);
                            }
                        }
                    }
                }
            }
            Value::Array(out)
        }
        Expression::ObjectExpression(obj) => {
            let mut map = Map::new();
            for prop in &obj.properties {
                match prop {
                    ObjectPropertyKind::SpreadProperty(s) => {
                        if let Value::Object(other) = eval_expr(&s.argument, env, ctx, depth + 1) {
                            for (k, v) in other {
                                map.insert(k, v);
                            }
                        }
                    }
                    ObjectPropertyKind::ObjectProperty(p) => {
                        let Some(key) = static_property_key(&p.key) else {
                            continue;
                        };
                        let val = eval_expr(&p.value, env, ctx, depth + 1);
                        if !val.is_null() {
                            map.insert(key, val);
                        }
                    }
                    ObjectPropertyKind::MethodProperty(_) => {}
                }
            }
            Value::Object(map)
        }
        Expression::ArrowFunctionExpression(f) => match &f.body {
            ArrowFunctionBody::FunctionBody(b) => {
                eval_body_with_shadowed_params(&f.params, b, env, ctx, depth + 1)
            }
            other => {
                let Some(e) = other.as_expression() else {
                    return Value::Null;
                };
                if f.params.items.is_empty() && f.params.rest.is_none() {
                    eval_expr(e, env, ctx, depth + 1)
                } else {
                    let Some(mut locals) = ctx.clone_locals(env.locals) else {
                        return Value::Null;
                    };
                    for p in &f.params.items {
                        shadow_pattern_names(&p.pattern, &mut locals);
                    }
                    if let Some(rest) = &f.params.rest {
                        shadow_pattern_names(&rest.rest.argument, &mut locals);
                    }
                    eval_expr(e, EvalEnv::with_locals(env.top, &locals), ctx, depth + 1)
                }
            }
        },
        Expression::FunctionExpression(f) => f
            .body
            .as_deref()
            .map(|b| eval_body_with_shadowed_params(&f.params, b, env, ctx, depth + 1))
            .unwrap_or(Value::Null),
        Expression::NewExpression(n) => eval_new_expr(n, env, ctx, depth + 1),
        Expression::StaticMemberExpression(s) => {
            if is_import_x_typescript_preset(s, ctx) {
                ctx.extra_imports
                    .insert("eslint-import-resolver-typescript".to_string());
                return Value::Null;
            }
            if s.property.name == "pathname"
                && let Expression::NewExpression(n) = &s.object
            {
                return eval_new_url(n, env, ctx, depth + 1);
            }
            if s.property.name == "dirname" && matches!(&s.object, Expression::ImportMeta(_)) {
                return Value::String(".".to_string());
            }
            let obj = eval_expr(&s.object, env, ctx, depth + 1);
            match obj {
                Value::Object(mut map) => {
                    map.remove(s.property.name.as_str()).unwrap_or(Value::Null)
                }
                _ => Value::Null,
            }
        }
        Expression::ConditionalExpression(cond) => {
            let cons = eval_expr(&cond.consequent, env, ctx, depth + 1);
            let alt = eval_expr(&cond.alternate, env, ctx, depth + 1);
            combine_branch_values(cons, alt)
        }
        Expression::LogicalExpression(log) => match log.operator {
            LogicalOperator::And => eval_expr(&log.right, env, ctx, depth + 1),
            LogicalOperator::Or | LogicalOperator::Coalesce => {
                let left = eval_expr(&log.left, env, ctx, depth + 1);
                let right = eval_expr(&log.right, env, ctx, depth + 1);
                combine_branch_values(left, right)
            }
        },
        Expression::CallExpression(call) => eval_call(call, env, ctx, depth + 1),
        _ => Value::Null,
    }
}

/// Merge two static conditional/fallback branches so extractors inspect both possibilities
/// (e.g. `process.env.CI ? 'github' : 'list'` or conditional plugin arrays).
fn combine_branch_values(a: Value, b: Value) -> Value {
    match (a, b) {
        (Value::Null, v) | (v, Value::Null) => v,
        (Value::Array(mut xs), Value::Array(ys)) => {
            xs.extend(ys);
            Value::Array(xs)
        }
        (Value::Array(mut xs), other) => {
            xs.push(other);
            Value::Array(xs)
        }
        (other, Value::Array(mut ys)) => {
            ys.insert(0, other);
            Value::Array(ys)
        }
        (Value::Object(mut ma), Value::Object(mb)) => {
            for (k, vb) in mb {
                if let Some(va) = ma.remove(&k) {
                    ma.insert(k, combine_branch_values(va, vb));
                } else {
                    ma.insert(k, vb);
                }
            }
            Value::Object(ma)
        }
        (va, vb) if va == vb => va,
        (va, vb) => Value::Array(vec![va, vb]),
    }
}

fn is_import_x_typescript_preset(
    s: &oxc_ast::ast::StaticMemberExpression<'_>,
    ctx: &ConfigEvalCtx<'_>,
) -> bool {
    if s.property.name != "typescript" {
        return false;
    }
    match s.object.without_parentheses() {
        Expression::Identifier(id) => ctx.import_x_flat_configs.contains(id.name.as_str()),
        Expression::StaticMemberExpression(inner) if inner.property.name == "flatConfigs" => {
            matches!(inner.object.without_parentheses(), Expression::Identifier(id)
                if ctx.import_x_bindings.contains(id.name.as_str()))
        }
        _ => false,
    }
}

fn eval_template(
    tpl: &oxc_ast::ast::TemplateLiteral<'_>,
    env: EvalEnv<'_>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> Value {
    let mut out = String::new();
    for (i, quasi) in tpl.quasis.iter().enumerate() {
        let q = quasi
            .value
            .cooked
            .as_ref()
            .and_then(|c| c.as_str())
            .unwrap_or(quasi.value.raw.as_str());
        if !ctx.charge_bytes(q.len()) {
            return Value::Null;
        }
        out.push_str(q);
        if let Some(expr) = tpl.expressions.get(i) {
            if is_dir_anchor(expr) {
                continue;
            }
            match eval_expr(expr, env, ctx, depth + 1) {
                Value::String(s) if s == "." => {}
                Value::String(s) => {
                    if !ctx.charge_bytes(s.len()) {
                        return Value::Null;
                    }
                    out.push_str(&s);
                }
                _ => return Value::Null,
            }
        }
    }
    if !tpl.expressions.is_empty() && tpl.expressions.iter().any(is_dir_anchor) {
        let norm = normalize_rel_path(&out);
        ctx.saw_local_path = true;
        Value::String(norm)
    } else {
        Value::String(out)
    }
}

fn is_dir_anchor(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::Identifier(id) => matches!(id.name.as_str(), "__dirname" | "rootDir"),
        Expression::StaticMemberExpression(s) => {
            s.property.name == "dirname" && matches!(&s.object, Expression::ImportMeta(_))
        }
        Expression::CallExpression(c) => {
            matches!(&c.callee, Expression::StaticMemberExpression(s)
                if matches!(&s.object, Expression::Identifier(o) if o.name == "process")
                && s.property.name == "cwd")
        }
        _ => false,
    }
}

fn eval_new_expr(
    n: &oxc_ast::ast::NewExpression<'_>,
    env: EvalEnv<'_>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> Value {
    let is_provide_plugin = match n.callee.without_parentheses() {
        Expression::Identifier(id) => id.name == "ProvidePlugin",
        Expression::StaticMemberExpression(s) => s.property.name == "ProvidePlugin",
        _ => false,
    };
    if is_provide_plugin && let Some(first) = n.arguments.first().and_then(Argument::as_expression)
    {
        let mut local_keys: Vec<Value> = Vec::new();
        let arg = if let Expression::ObjectExpression(obj) = first.without_parentheses() {
            let mut obj_map = Map::new();
            for prop in &obj.properties {
                match prop {
                    ObjectPropertyKind::SpreadProperty(s) => {
                        let prev_local = std::mem::replace(&mut ctx.saw_local_path, false);
                        let spread_val = eval_expr(&s.argument, env, ctx, depth + 1);
                        let was_local = std::mem::replace(&mut ctx.saw_local_path, prev_local);
                        if let Value::Object(other) = spread_val {
                            for (k, v) in other {
                                if was_local {
                                    local_keys.push(Value::String(k.clone()));
                                }
                                obj_map.insert(k, v);
                            }
                        }
                    }
                    ObjectPropertyKind::ObjectProperty(p) => {
                        let Some(key) = static_property_key(&p.key) else {
                            continue;
                        };
                        let prev_local = std::mem::replace(&mut ctx.saw_local_path, false);
                        let val = eval_expr(&p.value, env, ctx, depth + 1);
                        let was_local = std::mem::replace(&mut ctx.saw_local_path, prev_local);
                        if !val.is_null() {
                            if was_local {
                                local_keys.push(Value::String(key.clone()));
                            }
                            obj_map.insert(key, val);
                        }
                    }
                    ObjectPropertyKind::MethodProperty(_) => {}
                }
            }
            Value::Object(obj_map)
        } else {
            let prev_local = std::mem::replace(&mut ctx.saw_local_path, false);
            let val = eval_expr(first, env, ctx, depth + 1);
            let was_local = std::mem::replace(&mut ctx.saw_local_path, prev_local);
            if was_local && let Value::Object(ref obj_map) = val {
                for k in obj_map.keys() {
                    local_keys.push(Value::String(k.clone()));
                }
            }
            val
        };
        if arg.is_object() {
            let mut map = Map::new();
            map.insert(PROVIDE_PLUGIN_KEY.to_string(), arg);
            if !local_keys.is_empty() {
                map.insert(
                    PROVIDE_PLUGIN_LOCAL_KEY.to_string(),
                    Value::Array(local_keys),
                );
            }
            return Value::Object(map);
        }
    }
    eval_new_url(n, env, ctx, depth + 1)
}

fn eval_new_url(
    n: &oxc_ast::ast::NewExpression<'_>,
    env: EvalEnv<'_>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> Value {
    if let Expression::Identifier(id) = &n.callee
        && id.name == "URL"
        && let Some(first) = n.arguments.first().and_then(Argument::as_expression)
        && let Value::String(spec) = eval_expr(first, env, ctx, depth + 1)
    {
        let norm = normalize_rel_path(&spec);
        ctx.saw_local_path = true;
        return Value::String(norm);
    }
    Value::Null
}

fn eval_call(
    call: &oxc_ast::ast::CallExpression<'_>,
    env: EvalEnv<'_>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> Value {
    // `process.cwd()` -> "."
    if let Expression::StaticMemberExpression(s) = &call.callee
        && matches!(&s.object, Expression::Identifier(o) if o.name == "process")
        && s.property.name == "cwd"
    {
        return Value::String(".".to_string());
    }

    // `Object.assign({}, a, b)` -> shallow object merge
    if let Expression::StaticMemberExpression(s) = &call.callee
        && matches!(&s.object, Expression::Identifier(o) if o.name == "Object")
        && s.property.name == "assign"
    {
        let mut map = Map::new();
        for arg in &call.arguments {
            if let Some(e) = arg.as_expression()
                && let Value::Object(obj) = eval_expr(e, env, ctx, depth + 1)
            {
                for (k, v) in obj {
                    map.insert(k, v);
                }
            }
        }
        return if map.is_empty() {
            Value::Null
        } else {
            Value::Object(map)
        };
    }

    // `require.resolve("...")` -> "..."
    if let Expression::StaticMemberExpression(s) = &call.callee
        && matches!(&s.object, Expression::Identifier(o) if o.name == "require")
        && s.property.name == "resolve"
        && let Some(first) = call.arguments.first().and_then(Argument::as_expression)
    {
        let val = eval_expr(first, env, ctx, depth + 1);
        if let Value::String(ref spec) = val
            && (spec.starts_with("./") || spec.starts_with("../"))
        {
            ctx.saw_local_path = true;
        }
        return val;
    }

    // `@rollup/plugin-babel` / `rollup-plugin-babel` plugin invocation
    if let Expression::Identifier(id) = call.callee.without_parentheses()
        && !env.locals.is_some_and(|l| l.contains_key(id.name.as_str()))
        && ctx.rollup_babel_fns.contains(id.name.as_str())
        && let Some(first) = call.arguments.first().and_then(Argument::as_expression)
    {
        let arg = eval_expr(first, env, ctx, depth + 1);
        if arg.is_object() {
            let mut map = Map::new();
            map.insert(ROLLUP_BABEL_KEY.to_string(), arg);
            return Value::Object(map);
        }
    }

    // `createNextIntlPlugin("./src/i18n/request.ts")`
    if let Expression::Identifier(id) = call.callee.without_parentheses()
        && !env.locals.is_some_and(|l| l.contains_key(id.name.as_str()))
        && ctx.next_intl_fns.contains(id.name.as_str())
    {
        if let Some(first) = call.arguments.first().and_then(Argument::as_expression)
            && let Value::String(path) = eval_expr(first, env, ctx, depth + 1)
        {
            let norm = normalize_rel_path(&path);
            if !norm.is_empty() && !norm.starts_with("..") {
                ctx.extra_entries.push(norm);
            }
        }
        return Value::Null;
    }

    // Call to a local function/arrow declaration in the same config file (e.g. `export default buildConfig()`)
    if let Expression::Identifier(id) = call.callee.without_parentheses()
        && !env.locals.is_some_and(|l| l.contains_key(id.name.as_str()))
        && let Some(&local_fn) = ctx.fns.get(id.name.as_str())
    {
        let (params, res) = match local_fn {
            LocalFn::Function(func) => {
                let Some(body) = func.body.as_deref() else {
                    return Value::Null;
                };
                let (call_locals, has_unbound_param) =
                    bind_function_params(&func.params, &call.arguments, env, ctx, depth + 1);
                let fn_env = match &call_locals {
                    Some(locals) => EvalEnv::with_locals(env.top, locals),
                    None => EvalEnv::root(env.top),
                };
                (
                    has_unbound_param,
                    eval_function_body(body, fn_env, ctx, depth + 1),
                )
            }
            LocalFn::Arrow(arrow) => {
                let (call_locals, has_unbound_param) =
                    bind_function_params(&arrow.params, &call.arguments, env, ctx, depth + 1);
                let fn_env = match &call_locals {
                    Some(locals) => EvalEnv::with_locals(env.top, locals),
                    None => EvalEnv::root(env.top),
                };
                let val = match &arrow.body {
                    ArrowFunctionBody::FunctionBody(body) => {
                        eval_function_body(body, fn_env, ctx, depth + 1)
                    }
                    other => other
                        .as_expression()
                        .map(|e| eval_expr(e, fn_env, ctx, depth + 1))
                        .unwrap_or(Value::Null),
                };
                (has_unbound_param, val)
            }
        };
        let empty_with_unbound = params
            && match &res {
                Value::Object(m) => m.is_empty(),
                Value::Array(a) => a.is_empty(),
                _ => false,
            };
        if !res.is_null() && !empty_with_unbound {
            return res;
        }
    }

    // `path.resolve(...)` / `resolve(...)` / `path.join(...)` / `join(...)`
    // Only match member calls on path-like receivers so `Promise.resolve({...})` and
    // `arr.join(",")` are not misclassified.
    let is_path_join = match &call.callee {
        Expression::Identifier(id) => matches!(id.name.as_str(), "resolve" | "join"),
        Expression::StaticMemberExpression(s)
            if matches!(s.property.name.as_str(), "resolve" | "join") =>
        {
            match s.object.without_parentheses() {
                Expression::Identifier(o) => {
                    matches!(o.name.as_str(), "path" | "posix" | "win32" | "upath")
                }
                Expression::StaticMemberExpression(inner) => {
                    matches!(inner.property.name.as_str(), "posix" | "win32" | "path")
                }
                _ => false,
            }
        }
        _ => false,
    };
    if is_path_join {
        let mut parts: Vec<String> = vec![];
        let mut total_bytes = 0usize;
        for arg in &call.arguments {
            let Some(e) = arg.as_expression() else {
                return Value::Null;
            };
            if is_dir_anchor(e) {
                continue;
            }
            match eval_expr(e, env, ctx, depth + 1) {
                Value::String(s) if s == "." => {}
                Value::String(s) => {
                    total_bytes = total_bytes.saturating_add(s.len()).saturating_add(1);
                    if !ctx.charge_bytes(total_bytes) {
                        return Value::Null;
                    }
                    parts.push(s);
                }
                _ => return Value::Null,
            }
        }
        if parts.is_empty() {
            return Value::Null;
        }
        let norm = normalize_rel_path(&parts.join("/"));
        ctx.saw_local_path = true;
        return Value::String(norm);
    }

    // ESLint `FlatCompat`: `compat.extends(...)`, `compat.plugins(...)`, `compat.config(...)`.
    if let Expression::StaticMemberExpression(s) = &call.callee
        && is_flat_compat_receiver(&s.object)
    {
        match s.property.name.as_str() {
            "extends" => {
                let mut items = Vec::new();
                for arg in &call.arguments {
                    if let Some(e) = arg.as_expression()
                        && let Value::String(st) = eval_expr(e, env, ctx, depth + 1)
                    {
                        items.push(Value::String(st));
                    }
                }
                if !items.is_empty() {
                    let mut map = Map::new();
                    map.insert("extends".to_string(), Value::Array(items));
                    return Value::Array(vec![Value::Object(map)]);
                }
            }
            "plugins" => {
                let mut items = Vec::new();
                for arg in &call.arguments {
                    if let Some(e) = arg.as_expression()
                        && let Value::String(st) = eval_expr(e, env, ctx, depth + 1)
                    {
                        items.push(Value::String(st));
                    }
                }
                if !items.is_empty() {
                    let mut map = Map::new();
                    map.insert("plugins".to_string(), Value::Array(items));
                    return Value::Array(vec![Value::Object(map)]);
                }
            }
            "config" => {
                let mut items = Vec::new();
                for arg in &call.arguments {
                    if let Some(e) = arg.as_expression() {
                        match eval_expr(e, env, ctx, depth + 1) {
                            Value::Object(map) => items.push(Value::Object(map)),
                            Value::Array(arr) => items.extend(arr),
                            _ => {}
                        }
                    }
                }
                if !items.is_empty() {
                    return Value::Array(items);
                }
            }
            _ => {}
        }
    }

    // `fileURLToPath(new URL("./...", import.meta.url))`
    let callee_name = match &call.callee {
        Expression::Identifier(id) => Some(id.name.as_str()),
        Expression::StaticMemberExpression(s) => Some(s.property.name.as_str()),
        _ => None,
    };
    if callee_name == Some("fileURLToPath")
        && let Some(first) = call.arguments.first().and_then(Argument::as_expression)
    {
        return eval_expr(first, env, ctx, depth + 1);
    }

    // `mergeConfig(a, b)`
    if callee_name == Some("mergeConfig") && call.arguments.len() >= 2 {
        let mut acc = Value::Null;
        for arg in &call.arguments {
            if let Some(e) = arg.as_expression() {
                let v = eval_expr(e, env, ctx, depth + 1);
                acc = deep_merge(acc, v);
            }
        }
        return acc;
    }

    // Config wrapper calls: `defineConfig(...)`, `defineProject(...)`, `defineWorkspace(...)`,
    // `createJestConfig(...)`, or any generic wrapper taking an object/array/factory config.
    if let Some(first) = call.arguments.first().and_then(Argument::as_expression) {
        let v = eval_expr(first, env, ctx, depth + 1);
        if matches!(v, Value::Object(_) | Value::Array(_)) {
            return v;
        }
    }
    if call.arguments.len() > 1
        && let Some(last) = call.arguments.last().and_then(Argument::as_expression)
    {
        let v = eval_expr(last, env, ctx, depth + 1);
        if matches!(v, Value::Object(_) | Value::Array(_)) {
            return v;
        }
    }
    Value::Null
}

fn is_flat_compat_receiver(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::Identifier(id) => id.name.as_str().to_ascii_lowercase().contains("compat"),
        Expression::NewExpression(n) => {
            matches!(&n.callee, Expression::Identifier(id) if id.name == "FlatCompat")
        }
        Expression::ParenthesizedExpression(p) => is_flat_compat_receiver(&p.expression),
        _ => false,
    }
}

fn shadow_pattern_names(pattern: &BindingPattern<'_>, local_env: &mut FxHashMap<String, Value>) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => {
            local_env.insert(id.name.to_string(), Value::Null);
        }
        BindingPattern::AssignmentPattern(ap) => {
            shadow_pattern_names(&ap.left, local_env);
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                shadow_pattern_names(&prop.value, local_env);
            }
            if let Some(rest) = &obj.rest {
                shadow_pattern_names(&rest.argument, local_env);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(pat) = el.as_binding_pattern() {
                    shadow_pattern_names(pat, local_env);
                }
            }
            if let Some(rest) = &arr.rest {
                shadow_pattern_names(&rest.argument, local_env);
            }
        }
    }
}

/// Bind evaluated call arguments to a local function declaration's parameters.
/// Arguments are evaluated in `caller_env`; parameter defaults are evaluated in the function's
/// lexical scope (`caller_env.top`) overlaid with parameters bound so far.
/// Every declared parameter name (including rest and destructured patterns that cannot be bound)
/// shadows same-named top-level bindings with `Null`.
/// Returns `(Option<call_locals>, has_unbound_param)`.
fn bind_function_params(
    params: &FormalParameters<'_>,
    args: &[Argument<'_>],
    caller_env: EvalEnv<'_>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> (Option<FxHashMap<String, Value>>, bool) {
    if params.items.is_empty() && params.rest.is_none() {
        return (None, false);
    }
    let mut local_env: FxHashMap<String, Value> = FxHashMap::default();
    let mut has_unbound = params.rest.is_some();
    for (idx, param) in params.items.iter().enumerate() {
        let arg_val = args
            .get(idx)
            .and_then(Argument::as_expression)
            .map(|e| eval_expr(e, caller_env, ctx, depth))
            .filter(|v| !v.is_null());
        if !bind_param_pattern(
            &param.pattern,
            arg_val,
            &mut local_env,
            caller_env.top,
            ctx,
            depth,
        ) {
            has_unbound = true;
        }
    }
    if let Some(rest) = &params.rest {
        shadow_pattern_names(&rest.rest.argument, &mut local_env);
    }
    (Some(local_env), has_unbound)
}

fn bind_param_pattern(
    pattern: &BindingPattern<'_>,
    val: Option<Value>,
    local_env: &mut FxHashMap<String, Value>,
    top_env: &FxHashMap<String, Value>,
    ctx: &mut ConfigEvalCtx<'_>,
    depth: u8,
) -> bool {
    match pattern {
        BindingPattern::BindingIdentifier(id) => {
            if let Some(v) = val {
                local_env.insert(id.name.to_string(), v);
                true
            } else {
                // Shadow any same-named top-level binding with `Null` (JS `undefined`).
                local_env.insert(id.name.to_string(), Value::Null);
                false
            }
        }
        BindingPattern::AssignmentPattern(ap) => {
            let resolved = val.or_else(|| {
                let default_env = EvalEnv::with_locals(top_env, local_env);
                let v = eval_expr(&ap.right, default_env, ctx, depth);
                (!v.is_null()).then_some(v)
            });
            bind_param_pattern(&ap.left, resolved, local_env, top_env, ctx, depth)
        }
        BindingPattern::ObjectPattern(obj) => {
            let Some(Value::Object(mut map)) = val else {
                shadow_pattern_names(pattern, local_env);
                return false;
            };
            let mut all_bound = obj.rest.is_none();
            for (idx, prop) in obj.properties.iter().enumerate() {
                let Some(key) = prop.key.static_name() else {
                    shadow_pattern_names(&prop.value, local_env);
                    all_bound = false;
                    continue;
                };
                let prop_val = key.as_str().and_then(|k| {
                    let read_again = obj.properties[idx + 1..].iter().any(|later| {
                        later
                            .key
                            .static_name()
                            .is_some_and(|later_key| later_key.as_str() == Some(k))
                    });
                    if read_again {
                        map.get(k).map(|v| ctx.clone_value(v))
                    } else {
                        map.remove(k)
                    }
                });
                if !bind_param_pattern(&prop.value, prop_val, local_env, top_env, ctx, depth) {
                    all_bound = false;
                }
            }
            if let Some(rest) = &obj.rest {
                shadow_pattern_names(&rest.argument, local_env);
            }
            all_bound
        }
        _ => {
            shadow_pattern_names(pattern, local_env);
            false
        }
    }
}

fn deep_merge(a: Value, b: Value) -> Value {
    match (a, b) {
        (Value::Null, other) | (other, Value::Null) => other,
        (Value::Object(mut ma), Value::Object(mb)) => {
            for (k, vb) in mb {
                let merged = match ma.remove(&k) {
                    Some(va) => deep_merge(va, vb),
                    None => vb,
                };
                ma.insert(k, merged);
            }
            Value::Object(ma)
        }
        (Value::Array(mut aa), Value::Array(ab)) => {
            aa.extend(ab);
            Value::Array(aa)
        }
        (_, b) => b,
    }
}

fn static_property_key(key: &PropertyKey<'_>) -> Option<String> {
    key.static_name()
        .and_then(|n| n.as_str().map(str::to_string))
}

// ---------------------------------------------------------------------------
// Tool-specific extractors
// ---------------------------------------------------------------------------

/// Extract Vite `root` directory (relative to config dir) if set.
pub fn vite_root(val: &Value) -> Option<String> {
    let s = val.get("root")?.as_str()?;
    let norm = normalize_rel_path(s);
    (!norm.is_empty() && norm != ".").then_some(norm)
}

/// Extract entries and packages from a Vite configuration.
pub fn extract_vite_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = vec![];
    let mut packages: Vec<String> = imports.to_vec();

    if let Some(build) = val.get("build") {
        for opt_key in ["rollupOptions", "rolldownOptions"] {
            if let Some(input) = build.get(opt_key).and_then(|o| o.get("input")) {
                collect_string_leaves(input, &mut entries);
            }
        }
        if let Some(entry) = build.get("lib").and_then(|l| l.get("entry")) {
            collect_string_leaves(entry, &mut entries);
        }
    }

    let entries = normalize_and_dedup_entries(entries);
    packages.sort();
    packages.dedup();
    ToolConfigFact {
        convention: "vite".to_string(),
        entries,
        packages,
        bins: vec![],
    }
}

/// Extract entries and packages from a Jest configuration (`jest.config.*` or `package.json#jest`).
pub fn extract_jest_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = vec![];
    let mut packages: Vec<String> = imports.to_vec();
    extract_jest_object(val, &mut entries, &mut packages, 0);
    ToolConfigFact {
        convention: "jest".to_string(),
        entries: normalize_and_dedup_entries(entries),
        packages: dedup_sorted(packages),
        bins: vec![],
    }
}

fn extract_jest_object(
    val: &Value,
    entries: &mut Vec<String>,
    packages: &mut Vec<String>,
    depth: u8,
) {
    if depth > 4 {
        return;
    }
    let Some(obj) = val.as_object() else {
        return;
    };

    // Single string fields (path or package, or conditional string alternatives)
    for key in [
        "globalSetup",
        "globalTeardown",
        "resolver",
        "testSequencer",
        "testResultsProcessor",
        "runner",
        "testRunner",
        "dependencyExtractor",
        "prettierPath",
        "preset",
    ] {
        if let Some(val) = obj.get(key) {
            for_each_str_value(val, |s| classify_jest_ref(s, entries, packages));
        }
    }

    // `testEnvironment`
    if let Some(env_val) = obj.get("testEnvironment") {
        for_each_str_value(env_val, |env| match env {
            "node" => {}
            "jsdom" => packages.push("jest-environment-jsdom".to_string()),
            other => classify_jest_ref(other, entries, packages),
        });
    }

    // String array fields
    for key in ["setupFiles", "setupFilesAfterEnv", "snapshotSerializers"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    classify_jest_ref(s, entries, packages);
                }
            }
        }
    }

    // `reporters` and `watchPlugins`: string or `[string, options]` (and conditional alternatives)
    for key in ["reporters", "watchPlugins"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                let mut push_ref = |s: &str| {
                    if key == "reporters" && matches!(s, "default" | "summary" | "github-actions") {
                        return;
                    }
                    classify_jest_ref(s, entries, packages);
                };
                match item {
                    Value::String(s) => push_ref(s),
                    Value::Array(a) => {
                        for el in a {
                            if let Some(s) = el.as_str() {
                                push_ref(s);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // `transform`: `{ pattern: string | [string, options] }` (and conditional alternatives)
    if let Some(map) = obj.get("transform").and_then(Value::as_object) {
        let mut handle_transform = |v: &Value| match v {
            Value::String(s) => classify_jest_ref(s, entries, packages),
            Value::Array(a) => {
                // `combine_branch_values` concatenates conditional `[transformer, options]`
                // tuples into one flat array (e.g. `[t1, opts1, t2, opts2]`), so walk every
                // element and pair each string transformer with an immediately following options
                // object.
                let mut i = 0;
                while i < a.len() {
                    match &a[i] {
                        Value::String(s) => {
                            classify_jest_ref(s, entries, packages);
                            if let Some(opts) = a.get(i + 1).filter(|v| v.is_object()) {
                                extract_jest_transformer_options(s, opts, entries, packages);
                                i += 2;
                            } else {
                                i += 1;
                            }
                        }
                        Value::Array(inner) => {
                            if let Some(s) = inner.first().and_then(Value::as_str) {
                                classify_jest_ref(s, entries, packages);
                                if let Some(opts) = inner.get(1) {
                                    extract_jest_transformer_options(s, opts, entries, packages);
                                }
                            }
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
            }
            _ => {}
        };
        for v in map.values() {
            handle_transform(v);
        }
    }

    // Legacy `globals["ts-jest"]` transformer options.
    if let Some(ts_jest) = obj.get("globals").and_then(|g| g.get("ts-jest")) {
        extract_jest_transformer_options("ts-jest", ts_jest, entries, packages);
    }

    // `moduleNameMapper`: `{ pattern: string | string[] }` (skip `$1`..`$9` regex backrefs)
    if let Some(map) = obj.get("moduleNameMapper").and_then(Value::as_object) {
        for v in map.values() {
            let mut targets = vec![];
            collect_string_leaves(v, &mut targets);
            for t in targets {
                if has_regex_backref(&t) {
                    continue;
                }
                classify_jest_ref(&t, entries, packages);
            }
        }
    }

    // Recursive `projects[]`
    if let Some(projects) = obj.get("projects").and_then(Value::as_array) {
        for proj in projects {
            if proj.is_object() {
                extract_jest_object(proj, entries, packages, depth + 1);
            }
        }
    }
}

fn extract_jest_transformer_options(
    transformer: &str,
    opts: &Value,
    entries: &mut Vec<String>,
    packages: &mut Vec<String>,
) {
    let pkg = bare_package_name(transformer);
    match pkg.as_deref() {
        Some("babel-jest") => {
            extract_babel_object(opts, entries, packages, 0);
        }
        Some("@swc/jest") => {
            if let Some(jsc) = opts.get("jsc") {
                if jsc.get("externalHelpers").and_then(Value::as_bool) == Some(true) {
                    packages.push("@swc/helpers".to_string());
                }
                if let Some(plugins) = jsc
                    .get("experimental")
                    .and_then(|e| e.get("plugins"))
                    .and_then(Value::as_array)
                {
                    for item in plugins {
                        let raw = item.as_str().or_else(|| {
                            item.as_array()
                                .and_then(|a| a.first())
                                .and_then(Value::as_str)
                        });
                        if let Some(s) = raw {
                            classify_jest_ref(s, entries, packages);
                        }
                    }
                }
            }
        }
        Some("ts-jest" | "jest-preset-angular") => {
            if let Some(babel) = opts.get("babelConfig") {
                match babel {
                    Value::Object(_) => extract_babel_object(babel, entries, packages, 0),
                    Value::String(s) => classify_jest_ref(s, entries, packages),
                    _ => {}
                }
            }
            if let Some(ast_t) = opts.get("astTransformers").and_then(Value::as_object) {
                for phase in ["before", "after", "afterDeclarations"] {
                    if let Some(arr) = ast_t.get(phase).and_then(Value::as_array) {
                        for item in arr {
                            let raw = item.as_str().or_else(|| {
                                item.as_object()
                                    .and_then(|o| o.get("path"))
                                    .and_then(Value::as_str)
                            });
                            if let Some(s) = raw {
                                classify_jest_ref(s, entries, packages);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn classify_jest_ref(raw: &str, entries: &mut Vec<String>, packages: &mut Vec<String>) {
    let raw = raw.trim();
    if raw.is_empty() {
        return;
    }
    if let Some(rest) = raw
        .strip_prefix("<rootDir>/")
        .or_else(|| raw.strip_prefix("<rootDir>"))
    {
        let norm = normalize_rel_path(rest);
        if !norm.is_empty() && norm != "." {
            entries.push(norm);
        }
        return;
    }
    if is_relative_path(raw) {
        let norm = normalize_rel_path(raw);
        if !norm.is_empty() && norm != "." {
            entries.push(norm);
        }
    } else if let Some(pkg) = bare_package_name(raw) {
        packages.push(pkg);
    }
}

fn has_regex_backref(s: &str) -> bool {
    let b = s.as_bytes();
    b.windows(2)
        .any(|w| w[0] == b'$' && matches!(w[1], b'1'..=b'9'))
}

/// Extract entries and packages from a Vitest configuration (`vitest.config.*`,
/// `vitest.workspace.*`, or `vite.config.*#test`).
pub fn extract_vitest_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = vec![];
    let mut packages: Vec<String> = imports.to_vec();
    extract_vitest_value(val, &mut entries, &mut packages, 0);
    ToolConfigFact {
        convention: "vitest".to_string(),
        entries: normalize_and_dedup_entries(entries),
        packages: dedup_sorted(packages),
        bins: vec![],
    }
}

fn extract_vitest_value(
    val: &Value,
    entries: &mut Vec<String>,
    packages: &mut Vec<String>,
    depth: u8,
) {
    if depth > 4 {
        return;
    }
    match val {
        Value::Array(arr) => {
            // `vitest.workspace.*` often exports an array of project configs.
            for item in arr {
                extract_vitest_value(item, entries, packages, depth + 1);
            }
        }
        Value::Object(obj) => {
            if let Some(test) = obj.get("test") {
                extract_vitest_test_block(test, entries, packages, depth + 1);
            } else {
                extract_vitest_test_block(val, entries, packages, depth + 1);
            }
        }
        _ => {}
    }
}

fn extract_vitest_test_block(
    val: &Value,
    entries: &mut Vec<String>,
    packages: &mut Vec<String>,
    depth: u8,
) {
    if depth > 5 {
        return;
    }
    let Some(obj) = val.as_object() else {
        return;
    };

    for key in ["setupFiles", "globalSetup", "snapshotSerializers"] {
        if let Some(v) = obj.get(key) {
            let mut items = vec![];
            collect_string_leaves(v, &mut items);
            for s in items {
                classify_rel_or_pkg(&s, entries, packages);
            }
        }
    }

    if let Some(env_val) = obj.get("environment") {
        for_each_str_value(env_val, |env| match env {
            "node" | "threads" | "forks" | "vmThreads" | "vmForks" => {}
            "jsdom" => packages.push("jsdom".to_string()),
            "happy-dom" => packages.push("happy-dom".to_string()),
            "edge-runtime" => packages.push("@edge-runtime/vm".to_string()),
            other => classify_rel_or_pkg(other, entries, packages),
        });
    }

    if let Some(reporters) = obj.get("reporters") {
        let mut items = vec![];
        match reporters {
            Value::String(s) => items.push(s.as_str()),
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str().or_else(|| {
                        item.as_array()
                            .and_then(|a| a.first())
                            .and_then(Value::as_str)
                    }) {
                        items.push(s);
                    }
                }
            }
            _ => {}
        }
        for r in items {
            if matches!(
                r,
                "default"
                    | "basic"
                    | "verbose"
                    | "dot"
                    | "json"
                    | "html"
                    | "junit"
                    | "tap"
                    | "tap-flat"
                    | "hanging-process"
                    | "github-actions"
                    | "blob"
                    | "tree"
            ) {
                continue;
            }
            classify_rel_or_pkg(r, entries, packages);
        }
    }

    if let Some(runner) = obj.get("runner") {
        for_each_str_value(runner, |r| classify_rel_or_pkg(r, entries, packages));
    }

    if let Some(seq) = obj.get("sequence").and_then(|s| s.get("sequencer")) {
        for_each_str_value(seq, |s| classify_rel_or_pkg(s, entries, packages));
    }

    if let Some(cov) = obj.get("coverage") {
        if let Some(provider_val) = cov.get("provider") {
            for_each_str_value(provider_val, |provider| match provider {
                "v8" => packages.push("@vitest/coverage-v8".to_string()),
                "istanbul" => packages.push("@vitest/coverage-istanbul".to_string()),
                "custom" => {}
                other => {
                    if let Some(pkg) = bare_package_name(other) {
                        packages.push(pkg);
                    }
                }
            });
        }
        if let Some(custom) = cov.get("customProviderModule") {
            for_each_str_value(custom, |c| classify_rel_or_pkg(c, entries, packages));
        }
    }

    if let Some(browser) = obj.get("browser") {
        if let Some(provider_val) = browser.get("provider") {
            for_each_str_value(provider_val, |provider| match provider {
                "playwright" => packages.push("playwright".to_string()),
                "webdriverio" => packages.push("webdriverio".to_string()),
                other => {
                    if let Some(pkg) = bare_package_name(other) {
                        packages.push(pkg);
                    }
                }
            });
        }
        if let Some(instances) = browser.get("instances").and_then(Value::as_array) {
            for inst in instances {
                extract_vitest_test_block(inst, entries, packages, depth + 1);
                for key in ["include", "testMatch"] {
                    if let Some(v) = inst.get(key) {
                        let mut items = vec![];
                        collect_string_leaves(v, &mut items);
                        for s in items {
                            let norm = normalize_rel_path(&s);
                            if !norm.is_empty() && !norm.starts_with("..") {
                                entries.push(norm);
                            }
                        }
                    }
                }
            }
        }
    }

    for key in ["projects", "workspace"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                extract_vitest_value(item, entries, packages, depth + 1);
            }
        }
    }
}

/// Extract entries and packages from a Playwright configuration (`playwright.config.*`).
pub fn extract_playwright_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = vec![];
    let mut packages: Vec<String> = imports.to_vec();

    if let Some(obj) = val.as_object() {
        for key in ["globalSetup", "globalTeardown", "stylePath"] {
            if let Some(v) = obj.get(key) {
                let mut items = vec![];
                collect_string_leaves(v, &mut items);
                for s in items {
                    let norm = normalize_rel_path(&s);
                    if !norm.is_empty() && norm != "." {
                        entries.push(norm);
                    }
                }
            }
        }
        if let Some(style_path) = obj
            .get("expect")
            .and_then(|e| e.get("toHaveScreenshot"))
            .and_then(|t| t.get("stylePath"))
        {
            let mut items = vec![];
            collect_string_leaves(style_path, &mut items);
            for s in items {
                let norm = normalize_rel_path(&s);
                if !norm.is_empty() && norm != "." {
                    entries.push(norm);
                }
            }
        }

        if let Some(dir) = obj.get("testDir") {
            for_each_str_value(dir, |d| push_playwright_test_dir(d, &mut entries));
        }
        if let Some(projects) = obj.get("projects").and_then(Value::as_array) {
            for proj in projects {
                if let Some(dir) = proj.get("testDir") {
                    for_each_str_value(dir, |d| push_playwright_test_dir(d, &mut entries));
                }
            }
        }

        if let Some(rep) = obj.get("reporter") {
            let mut items = vec![];
            match rep {
                Value::String(s) => items.push(s.as_str()),
                Value::Array(arr) => {
                    for item in arr {
                        if let Some(s) = item.as_str().or_else(|| {
                            item.as_array()
                                .and_then(|a| a.first())
                                .and_then(Value::as_str)
                        }) {
                            items.push(s);
                        }
                    }
                }
                _ => {}
            }
            for r in items {
                if matches!(
                    r,
                    "list"
                        | "line"
                        | "dot"
                        | "html"
                        | "blob"
                        | "json"
                        | "junit"
                        | "github"
                        | "null"
                ) {
                    continue;
                }
                classify_rel_or_pkg(r, &mut entries, &mut packages);
            }
        }
    }

    ToolConfigFact {
        convention: "playwright".to_string(),
        entries: normalize_and_dedup_entries(entries),
        packages: dedup_sorted(packages),
        bins: vec![],
    }
}

fn push_playwright_test_dir(dir: &str, entries: &mut Vec<String>) {
    let norm = normalize_rel_path(dir);
    let glob = if norm.is_empty() || norm == "." {
        "**/*.{test,spec}.{js,jsx,ts,tsx,mjs,cjs,mts,cts}".to_string()
    } else {
        format!("{norm}/**/*.{{test,spec}}.{{js,jsx,ts,tsx,mjs,cjs,mts,cts}}")
    };
    entries.push(glob);
}

/// Extract entries and packages from `.storybook/main.*`.
/// Paths inside `.storybook/main.*` are resolved relative to `.storybook/`.
pub fn extract_storybook_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = vec![];
    let mut packages: Vec<String> = imports.to_vec();

    if let Some(obj) = val.as_object() {
        if let Some(stories) = obj.get("stories").and_then(Value::as_array) {
            for item in stories {
                match item {
                    Value::String(s) => {
                        let expanded = if !s.contains(['*', '?', '{', '['])
                            && !s.rsplit('/').next().is_some_and(|seg| seg.contains('.'))
                        {
                            format!(
                                "{}/**/*.stories.@(mdx|tsx|ts|jsx|js)",
                                s.trim_end_matches('/')
                            )
                        } else {
                            s.clone()
                        };
                        let resolved = resolve_from_storybook_dir(&convert_extglob(&expanded));
                        if !resolved.is_empty() {
                            entries.push(resolved);
                        }
                    }
                    Value::Object(spec) => {
                        if let Some(dir) = spec.get("directory").and_then(Value::as_str) {
                            let files = spec
                                .get("files")
                                .and_then(Value::as_str)
                                .unwrap_or("**/*.stories.@(mdx|tsx|ts|jsx|js)");
                            let combined = format!("{dir}/{}", files.trim_start_matches("./"));
                            let resolved = resolve_from_storybook_dir(&convert_extglob(&combined));
                            if !resolved.is_empty() {
                                entries.push(resolved);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(addons) = obj.get("addons").and_then(Value::as_array) {
            for item in addons {
                if let Some(name) = name_from_str_or_obj(item) {
                    classify_storybook_ref(name, &mut entries, &mut packages);
                }
            }
        }

        if let Some(fw) = obj.get("framework").and_then(name_from_str_or_obj) {
            classify_storybook_ref(fw, &mut entries, &mut packages);
        }

        if let Some(builder) = obj
            .get("core")
            .and_then(|c| c.get("builder"))
            .and_then(name_from_str_or_obj)
        {
            match builder {
                "vite" => packages.push("@storybook/builder-vite".to_string()),
                "webpack5" => packages.push("@storybook/builder-webpack5".to_string()),
                other => classify_storybook_ref(other, &mut entries, &mut packages),
            }
        }
    }

    ToolConfigFact {
        convention: "storybook".to_string(),
        entries: normalize_and_dedup_entries(entries),
        packages: dedup_sorted(packages),
        bins: vec![],
    }
}

fn name_from_str_or_obj(v: &Value) -> Option<&str> {
    v.as_str().or_else(|| {
        v.as_object()
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
    })
}

fn classify_storybook_ref(raw: &str, entries: &mut Vec<String>, packages: &mut Vec<String>) {
    if is_relative_path(raw) {
        let resolved = resolve_from_storybook_dir(raw);
        if !resolved.is_empty() {
            entries.push(resolved);
        }
    } else if let Some(pkg) = bare_package_name(raw) {
        packages.push(pkg);
    }
}

fn resolve_from_storybook_dir(path: &str) -> String {
    normalize_rel_path(&format!(".storybook/{path}"))
}

/// Convert `@(a|b|c)` extglobs into `{a,b,c}` brace globs supported by `PathPatterns`.
fn convert_extglob(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len());
    let bytes = glob.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@'
            && bytes.get(i + 1) == Some(&b'(')
            && let Some(close) = glob[i + 2..].find(')')
        {
            let inner = &glob[i + 2..i + 2 + close];
            out.push('{');
            out.push_str(&inner.replace('|', ","));
            out.push('}');
            i += 2 + close + 1;
            continue;
        }
        let Some(ch) = glob[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Extract entries and packages from a Babel configuration (`babel.config.*`, `.babelrc*`,
/// or `package.json#babel`).
pub fn extract_babel_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = vec![];
    let mut packages: Vec<String> = imports.to_vec();
    extract_babel_object(val, &mut entries, &mut packages, 0);
    ToolConfigFact {
        convention: "babel".to_string(),
        entries: normalize_and_dedup_entries(entries),
        packages: dedup_sorted(packages),
        bins: vec![],
    }
}

fn extract_babel_object(
    val: &Value,
    entries: &mut Vec<String>,
    packages: &mut Vec<String>,
    depth: u8,
) {
    if depth > 4 {
        return;
    }
    let Some(obj) = val.as_object() else {
        return;
    };

    if let Some(presets) = obj.get("presets").and_then(Value::as_array) {
        for item in presets {
            if let Some(name) = babel_entry_name(item) {
                classify_babel_ref(name, "preset", entries, packages);
            }
        }
    }

    if let Some(plugins) = obj.get("plugins").and_then(Value::as_array) {
        for item in plugins {
            if let Some(name) = babel_entry_name(item) {
                classify_babel_ref(name, "plugin", entries, packages);
            }
        }
    }

    if let Some(ext) = obj.get("extends").and_then(Value::as_str) {
        classify_rel_or_pkg(ext, entries, packages);
    }

    if let Some(env_map) = obj.get("env").and_then(Value::as_object) {
        for v in env_map.values() {
            extract_babel_object(v, entries, packages, depth + 1);
        }
    }

    if let Some(overrides) = obj.get("overrides").and_then(Value::as_array) {
        for v in overrides {
            extract_babel_object(v, entries, packages, depth + 1);
        }
    }
}

fn babel_entry_name(v: &Value) -> Option<&str> {
    v.as_str()
        .or_else(|| v.as_array().and_then(|a| a.first()).and_then(Value::as_str))
}

fn classify_babel_ref(
    raw: &str,
    kind: &str,
    entries: &mut Vec<String>,
    packages: &mut Vec<String>,
) {
    let raw = raw.trim();
    if raw.is_empty() {
        return;
    }
    if is_relative_path(raw) {
        let norm = normalize_rel_path(raw);
        if !norm.is_empty() && norm != "." {
            entries.push(norm);
        }
        return;
    }
    if let Some(pkg) = resolve_babel_shorthand(raw, kind) {
        packages.push(pkg);
    }
}

/// Resolve Babel's preset/plugin shorthand naming convention to an npm package name.
///
/// - `module:foo/bar` -> `foo`
/// - `@babel/env` -> `@babel/preset-env` (or `@babel/plugin-foo`)
/// - `@scope/x` -> `@scope/babel-preset-x` (or `@scope/babel-plugin-x`)
/// - `@scope` -> `@scope/babel-preset` (or `@scope/babel-plugin`)
/// - `foo` -> `babel-preset-foo` (or `babel-plugin-foo`)
fn resolve_babel_shorthand(raw: &str, kind: &str) -> Option<String> {
    if let Some(rest) = raw.strip_prefix("module:") {
        return bare_package_name(rest);
    }
    if raw.starts_with(['.', '/', '~', '$']) || raw.contains(':') {
        return None;
    }
    let (babel_prefix, babel_exact, short_prefix) = match kind {
        "preset" => ("babel-preset-", "babel-preset", "preset-"),
        "plugin" => ("babel-plugin-", "babel-plugin", "plugin-"),
        _ => return None,
    };
    if let Some(rest) = raw.strip_prefix('@') {
        let Some((scope, name_and_sub)) = rest.split_once('/') else {
            return Some(format!("@{rest}/{babel_exact}"));
        };
        let name = name_and_sub.split('/').next().unwrap_or(name_and_sub);
        if scope == "babel" {
            if name.starts_with(short_prefix) || name.starts_with(babel_prefix) {
                return Some(format!("@babel/{name}"));
            }
            return Some(format!("@babel/{short_prefix}{name}"));
        }
        if name.starts_with(babel_prefix) || name == babel_exact {
            return Some(format!("@{scope}/{name}"));
        }
        return Some(format!("@{scope}/{babel_prefix}{name}"));
    }
    let first = raw.split('/').next().unwrap_or(raw);
    if first.starts_with(babel_prefix) {
        Some(first.to_string())
    } else {
        Some(format!("{babel_prefix}{first}"))
    }
}

// ---------------------------------------------------------------------------
// HTML `<script src>` scanner (Vite)
// ---------------------------------------------------------------------------

/// Scan an HTML document for local `<script ... src="...">` entries.
///
/// `html_rel_dir` is the HTML file's directory relative to the manifest directory (`""` for root).
/// `vite_root` is Vite's `root` option relative to the manifest directory, if any.
pub fn extract_html_script_entries(
    html: &str,
    html_rel_dir: &str,
    vite_root: Option<&str>,
) -> Vec<String> {
    let mut entries = vec![];
    let bytes = html.as_bytes();
    let mut pos = 0;

    while let Some(rel) = bytes[pos..].iter().position(|&b| b == b'<') {
        let tag_start = pos + rel;
        let after = tag_start + 7;
        if bytes
            .get(tag_start..after)
            .is_none_or(|w| !w.eq_ignore_ascii_case(b"<script"))
        {
            pos = tag_start + 1;
            continue;
        }
        // Must be followed by whitespace, `>`, or `/`
        if bytes
            .get(after)
            .is_some_and(|b| !b.is_ascii_whitespace() && *b != b'>' && *b != b'/')
        {
            pos = after;
            continue;
        }
        let Some(end_rel) = bytes[after..].iter().position(|&b| b == b'>') else {
            break;
        };
        let tag_end = after + end_rel;
        let attrs = &html[after..tag_end];
        if let Some(src) = extract_src_attr(attrs)
            && let Some(entry) = resolve_html_src(&src, html_rel_dir, vite_root)
        {
            entries.push(entry);
        }
        pos = tag_end + 1;
    }

    normalize_and_dedup_entries(entries)
}

fn extract_src_attr(attrs: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        // Skip whitespace
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            if i == name_start {
                i += 1;
            }
            continue;
        }
        i += 1; // skip `=`
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let start = i;
            while i < len && bytes[i] != quote {
                i += 1;
            }
            let s = &attrs[start..i];
            if i < len {
                i += 1;
            }
            s
        } else {
            let start = i;
            while i < len && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &attrs[start..i]
        };
        if name.eq_ignore_ascii_case("src") {
            return Some(val.to_string());
        }
    }
    None
}

/// Extract package references from `tsconfig.json` (`extends`, `compilerOptions.types`,
/// `compilerOptions.plugins[].name`, `compilerOptions.jsxImportSource`).
pub fn extract_tsconfig(val: &Value) -> ToolConfigFact {
    let mut packages: Vec<String> = Vec::new();
    let push_pkg = |pkgs: &mut Vec<String>, s: &str| {
        if let Some(pkg) = bare_package_name(s) {
            pkgs.push(pkg);
        }
    };

    if let Some(ext) = val.get("extends") {
        match ext {
            Value::String(s) => push_pkg(&mut packages, s),
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        push_pkg(&mut packages, s);
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(co) = val.get("compilerOptions").and_then(Value::as_object) {
        if let Some(types) = co.get("types").and_then(Value::as_array) {
            for t in types {
                if let Some(s) = t.as_str() {
                    if s.starts_with('@') {
                        push_pkg(&mut packages, s);
                    } else if let Some(pkg) = bare_package_name(s) {
                        packages.push(format!("@types/{pkg}"));
                        packages.push(pkg);
                    }
                }
            }
        }
        if let Some(plugins) = co.get("plugins").and_then(Value::as_array) {
            for p in plugins {
                if let Some(name) = p.get("name").and_then(Value::as_str) {
                    push_pkg(&mut packages, name);
                }
                if let Some(transform) = p.get("transform").and_then(Value::as_str) {
                    push_pkg(&mut packages, transform);
                }
            }
        }
        if let Some(jsx) = co.get("jsxImportSource").and_then(Value::as_str) {
            push_pkg(&mut packages, jsx);
        }
        if co.get("importHelpers").and_then(Value::as_bool) == Some(true) {
            packages.push("tslib".to_string());
        }
    }

    let mut entries: Vec<String> = Vec::new();
    if let Some(ts_node) = val.get("ts-node").and_then(Value::as_object) {
        if let Some(req) = ts_node.get("require") {
            let mut items = vec![];
            collect_string_leaves(req, &mut items);
            for s in items {
                classify_rel_or_pkg(&s, &mut entries, &mut packages);
            }
        }
        for key in ["compiler", "transpiler"] {
            if let Some(s) = ts_node.get(key).and_then(Value::as_str) {
                classify_rel_or_pkg(s, &mut entries, &mut packages);
                if key == "transpiler" && s.contains("swc") {
                    packages.push("@swc/helpers".to_string());
                }
            }
        }
        if ts_node
            .get("compilerOptions")
            .and_then(|co| co.get("importHelpers"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            packages.push("tslib".to_string());
        }
    }

    packages.sort();
    packages.dedup();
    ToolConfigFact {
        convention: "typescript".to_string(),
        entries: normalize_and_dedup_entries(entries),
        packages,
        bins: vec![],
    }
}

/// Extract entries and packages from generic JS/TS/JSON tool configs (`eslint`, `next`, `astro`,
/// `nuxt`, `svelte`, `webpack`, `rspack`, `rsbuild`, `rollup`, `rolldown`, `tsdown`, `tsup`,
/// `postcss`, `tailwind`, `prettier`, `stylelint`, `commitlint`, `drizzle`).
fn finish_fact(
    convention: &str,
    entries: Vec<String>,
    mut packages: Vec<String>,
) -> ToolConfigFact {
    let entries = normalize_and_dedup_entries(entries);
    packages.sort();
    packages.dedup();
    ToolConfigFact {
        convention: convention.to_string(),
        entries,
        packages,
        bins: vec![],
    }
}

/// Extract entries (`entry`), loader packages (`module.rules[].loader` / `use`), `babel-loader`
/// preset/plugin options, and `ProvidePlugin` modules from `webpack.config.*` or `rspack.config.*`.
pub fn extract_webpack_config(convention: &str, val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries: Vec<String> = Vec::new();
    let mut packages: Vec<String> = imports.to_vec();

    fn collect_entry_item(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                let norm = normalize_rel_path(s);
                if !norm.is_empty() && !norm.starts_with("..") {
                    out.push(norm);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect_entry_item(item, out);
                }
            }
            Value::Object(map) => {
                if let Some(imp) = map.get("import") {
                    collect_entry_item(imp, out);
                }
            }
            _ => {}
        }
    }

    fn collect_entry(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for item in map.values() {
                    collect_entry_item(item, out);
                }
            }
            _ => collect_entry_item(v, out),
        }
    }

    fn is_babel_loader(raw: &str) -> bool {
        let stripped = raw.split('?').next().unwrap_or(raw).trim();
        stripped == "babel-loader"
            || stripped.ends_with("/babel-loader")
            || bare_package_name(stripped).as_deref() == Some("babel-loader")
    }

    fn push_loader(raw: &str, out: &mut Vec<String>) {
        let stripped = raw.split('?').next().unwrap_or(raw).trim();
        if stripped.is_empty() || stripped.starts_with('.') || stripped.starts_with('/') {
            return;
        }
        if let Some(pkg) = bare_package_name(stripped) {
            out.push(pkg);
        }
    }

    fn collect_loader_obj(
        map: &Map<String, Value>,
        entries: &mut Vec<String>,
        packages: &mut Vec<String>,
    ) {
        if let Some(Value::String(loader)) = map.get("loader") {
            push_loader(loader, packages);
            if is_babel_loader(loader)
                && let Some(opts) = map.get("options").or_else(|| map.get("query"))
            {
                extract_babel_object(opts, entries, packages, 0);
            }
        }
    }

    fn collect_use(v: &Value, entries: &mut Vec<String>, packages: &mut Vec<String>) {
        match v {
            Value::String(s) => push_loader(s, packages),
            Value::Array(arr) => {
                for item in arr {
                    collect_use(item, entries, packages);
                }
            }
            Value::Object(map) => collect_loader_obj(map, entries, packages),
            _ => {}
        }
    }

    fn collect_rules(v: &Value, entries: &mut Vec<String>, packages: &mut Vec<String>) {
        let Some(arr) = v.as_array() else {
            return;
        };
        for rule in arr {
            let Some(obj) = rule.as_object() else {
                continue;
            };
            collect_loader_obj(obj, entries, packages);
            if let Some(u) = obj.get("use") {
                collect_use(u, entries, packages);
            }
            if let Some(one_of) = obj.get("oneOf") {
                collect_rules(one_of, entries, packages);
            }
            if let Some(nested) = obj.get("rules") {
                collect_rules(nested, entries, packages);
            }
        }
    }

    fn collect_provide_value(
        raw: &str,
        is_local: bool,
        entries: &mut Vec<String>,
        packages: &mut Vec<String>,
    ) {
        let parts: Vec<&str> = raw.split('!').filter(|s| !s.is_empty()).collect();
        let Some((&target, loaders)) = parts.split_last() else {
            return;
        };
        for loader in loaders {
            push_loader(loader, packages);
        }
        let target = target.trim();
        if target.is_empty() {
            return;
        }
        let norm = normalize_rel_path(target);
        if is_local {
            if !norm.is_empty() && !norm.starts_with("..") {
                entries.push(norm);
            }
        } else if target.starts_with("./") || target.starts_with("../") || target.starts_with('/') {
            // Bare relative requests in ProvidePlugin resolve from each consumer module, not config dir.
        } else if let Some(pkg) = bare_package_name(target) {
            packages.push(pkg);
        }
    }

    fn collect_plugins(v: &Value, entries: &mut Vec<String>, packages: &mut Vec<String>) {
        let Some(arr) = v.as_array() else {
            return;
        };
        for item in arr {
            let Some(provide) = item.get(PROVIDE_PLUGIN_KEY).and_then(Value::as_object) else {
                continue;
            };
            let local_keys: FxHashSet<&str> = item
                .get(PROVIDE_PLUGIN_LOCAL_KEY)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            for (key, val) in provide {
                let raw = val.as_str().or_else(|| {
                    val.as_array()
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                });
                if let Some(s) = raw {
                    collect_provide_value(s, local_keys.contains(key.as_str()), entries, packages);
                }
            }
        }
    }

    let inspect_obj =
        |obj: &Map<String, Value>, entries: &mut Vec<String>, packages: &mut Vec<String>| {
            if let Some(entry) = obj.get("entry") {
                collect_entry(entry, entries);
            }
            if let Some(rules) = obj.get("module").and_then(|m| m.get("rules")) {
                collect_rules(rules, entries, packages);
            }
            if let Some(plugins) = obj.get("plugins") {
                collect_plugins(plugins, entries, packages);
            }
        };

    match val {
        Value::Object(map) => inspect_obj(map, &mut entries, &mut packages),
        Value::Array(arr) => {
            for item in arr {
                if let Value::Object(map) = item {
                    inspect_obj(map, &mut entries, &mut packages);
                }
            }
        }
        _ => {}
    }

    finish_fact(convention, entries, packages)
}

/// Extract entries (`input`) and `@rollup/plugin-babel` / `rollup-plugin-babel` Babel options from
/// `rollup.config.*` or `rolldown.config.*`.
pub fn extract_rollup_config(convention: &str, val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut fact = extract_generic_config(convention, val, imports, &["input"], &[]);

    fn collect_plugins(v: &Value, entries: &mut Vec<String>, packages: &mut Vec<String>) {
        let Some(arr) = v.as_array() else {
            return;
        };
        for item in arr {
            if let Some(opts) = item.get(ROLLUP_BABEL_KEY) {
                extract_babel_object(opts, entries, packages, 0);
            }
        }
    }

    match val {
        Value::Object(map) => {
            if let Some(plugins) = map.get("plugins") {
                collect_plugins(plugins, &mut fact.entries, &mut fact.packages);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(plugins) = item.get("plugins") {
                    collect_plugins(plugins, &mut fact.entries, &mut fact.packages);
                }
            }
        }
        _ => {}
    }

    finish_fact(convention, fact.entries, fact.packages)
}

/// Extract `extends`, `plugins`, `parser`, `parserOptions`, and `import/resolver` packages from
/// `eslint.config.*` and `.eslintrc.*`.
pub fn extract_eslint_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries: Vec<String> = Vec::new();
    let mut packages: Vec<String> = imports.to_vec();

    fn normalize_eslint_pkg(raw: &str, mut prefix: &str) -> Option<String> {
        let mut s = raw.trim();
        if s.is_empty() || s.starts_with('.') || s.starts_with('/') || s.starts_with("eslint:") {
            return None;
        }
        if let Some(rest) = s.strip_prefix("plugin:") {
            // Reject nested/malformed `plugin:plugin:...` prefixes without recursing.
            if rest.is_empty()
                || rest.starts_with('.')
                || rest.starts_with('/')
                || rest.starts_with("eslint:")
                || rest.starts_with("plugin:")
            {
                return None;
            }
            // Unscoped: `plugin:react/recommended` -> `react` -> `eslint-plugin-react`.
            // Scoped with 2 segments: `plugin:@typescript-eslint/recommended` -> `@typescript-eslint` -> `@typescript-eslint/eslint-plugin`.
            // Scoped with 3+ segments: `plugin:@next/next/recommended` -> `@next/next` -> `@next/eslint-plugin-next`.
            s = if rest.starts_with('@') {
                let mut parts = rest.split('/');
                let scope = parts.next()?;
                let second = parts.next()?;
                if parts.next().is_some() {
                    // 3+ segments: `@scope/pkg/config` -> `@scope/pkg`
                    &rest[..scope.len() + 1 + second.len()]
                } else {
                    scope
                }
            } else {
                rest.split('/').next()?
            };
            prefix = "eslint-plugin-";
        }
        if let Some(rest) = s.strip_prefix('@') {
            let mut parts = rest.splitn(2, '/');
            let scope = parts.next()?;
            return match parts.next() {
                None => Some(format!("@{scope}/{}", prefix.trim_end_matches('-'))),
                Some(name) => {
                    let pkg_name = name.split('/').next().unwrap_or(name);
                    if pkg_name.starts_with(prefix) || pkg_name == prefix.trim_end_matches('-') {
                        Some(format!("@{scope}/{pkg_name}"))
                    } else {
                        Some(format!("@{scope}/{prefix}{pkg_name}"))
                    }
                }
            };
        }
        let head = s.split('/').next().unwrap_or(s);
        if head.starts_with(prefix) {
            Some(head.to_string())
        } else {
            Some(format!("{prefix}{head}"))
        }
    }

    fn push_parser_value(v: &Value, packages: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                if s != "espree"
                    && let Some(pkg) = bare_package_name(s)
                {
                    packages.push(pkg);
                }
            }
            Value::Object(map) => {
                for item in map.values() {
                    if let Some(s) = item.as_str()
                        && s != "espree"
                        && let Some(pkg) = bare_package_name(s)
                    {
                        packages.push(pkg);
                    }
                }
            }
            _ => {}
        }
    }

    fn inspect_parser_options(
        po: &Map<String, Value>,
        entries: &mut Vec<String>,
        packages: &mut Vec<String>,
    ) {
        if let Some(parser) = po.get("parser") {
            push_parser_value(parser, packages);
        }
        if let Some(tokenizer) = po.get("templateTokenizer") {
            push_parser_value(tokenizer, packages);
        }
        if let Some(babel_opts) = po.get("babelOptions") {
            extract_babel_object(babel_opts, entries, packages, 0);
        }
    }

    fn push_import_resolver(raw: &str, packages: &mut Vec<String>) {
        let s = raw.trim();
        if s.is_empty() || s == "node" || s.starts_with('.') || s.starts_with('/') {
            return;
        }
        if let Some(pkg) = normalize_eslint_pkg(s, "eslint-import-resolver-") {
            packages.push(pkg);
        }
    }

    fn inspect(obj: &Map<String, Value>, entries: &mut Vec<String>, packages: &mut Vec<String>) {
        if let Some(ext) = obj.get("extends") {
            let items: Vec<&str> = match ext {
                Value::String(s) => vec![s.as_str()],
                Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
                _ => vec![],
            };
            for item in items {
                if item == "plugin:import-x/typescript" {
                    packages.push("eslint-import-resolver-typescript".to_string());
                }
                if let Some(pkg) = normalize_eslint_pkg(item, "eslint-config-") {
                    packages.push(pkg);
                }
            }
        }
        if let Some(Value::Array(plugins)) = obj.get("plugins") {
            for p in plugins {
                if let Some(s) = p.as_str()
                    && let Some(pkg) = normalize_eslint_pkg(s, "eslint-plugin-")
                {
                    packages.push(pkg);
                }
            }
        }
        if let Some(Value::String(parser)) = obj.get("parser")
            && parser != "espree"
            && let Some(pkg) = bare_package_name(parser)
        {
            packages.push(pkg);
        }
        if let Some(Value::Object(po)) = obj.get("parserOptions") {
            inspect_parser_options(po, entries, packages);
        }
        if let Some(Value::Object(lo)) = obj.get("languageOptions")
            && let Some(Value::Object(po)) = lo.get("parserOptions")
        {
            inspect_parser_options(po, entries, packages);
        }
        if let Some(Value::Object(settings)) = obj.get("settings") {
            for key in ["import/resolver", "import-x/resolver"] {
                if let Some(res) = settings.get(key) {
                    match res {
                        Value::String(s) => push_import_resolver(s, packages),
                        Value::Object(map) => {
                            for (k, v) in map {
                                if v != &Value::Bool(false) {
                                    push_import_resolver(k, packages);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(Value::Array(overrides)) = obj.get("overrides") {
            for ov in overrides {
                if let Value::Object(map) = ov {
                    inspect(map, entries, packages);
                }
            }
        }
    }

    match val {
        Value::Object(map) => inspect(map, &mut entries, &mut packages),
        Value::Array(arr) => {
            for item in arr {
                if let Value::Object(map) = item {
                    inspect(map, &mut entries, &mut packages);
                }
            }
        }
        _ => {}
    }

    finish_fact("eslint", entries, packages)
}

/// Extract spec and support file entries from `cypress.config.*`.
pub fn extract_cypress_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries: Vec<String> = Vec::new();
    let packages: Vec<String> = imports.to_vec();

    if let Some(obj) = val.as_object() {
        for section in ["e2e", "component"] {
            let Some(sec) = obj.get(section).and_then(Value::as_object) else {
                continue;
            };
            for key in ["specPattern", "supportFile", "indexHtmlFile"] {
                match sec.get(key) {
                    Some(Value::String(s)) => {
                        let norm = normalize_rel_path(s);
                        if !norm.is_empty() && !norm.starts_with("..") {
                            entries.push(norm);
                        }
                    }
                    Some(Value::Array(arr)) => {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                let norm = normalize_rel_path(s);
                                if !norm.is_empty() && !norm.starts_with("..") {
                                    entries.push(norm);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    finish_fact("cypress", entries, packages)
}

/// Extract packages and custom image loader entry from `next.config.*`.
pub fn extract_next_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries: Vec<String> = Vec::new();
    let mut packages: Vec<String> = imports.to_vec();

    if let Some(obj) = val.as_object() {
        for key in ["transpilePackages", "serverExternalPackages"] {
            if let Some(Value::Array(arr)) = obj.get(key) {
                for item in arr {
                    if let Some(s) = item.as_str()
                        && let Some(pkg) = bare_package_name(s)
                    {
                        packages.push(pkg);
                    }
                }
            }
        }
        if let Some(Value::String(loader)) = obj.get("images").and_then(|i| i.get("loaderFile")) {
            let norm = normalize_rel_path(loader);
            if !norm.is_empty() && !norm.starts_with("..") {
                entries.push(norm);
            }
        }
        if let Some(exp) = obj.get("experimental") {
            if let Some(Value::Array(arr)) = exp.get("serverComponentsExternalPackages") {
                for item in arr {
                    if let Some(s) = item.as_str()
                        && let Some(pkg) = bare_package_name(s)
                    {
                        packages.push(pkg);
                    }
                }
            }
            if let Some(Value::Array(swc_plugins)) = exp.get("swcPlugins") {
                for item in swc_plugins {
                    let raw = item.as_str().or_else(|| {
                        item.as_array()
                            .and_then(|a| a.first())
                            .and_then(Value::as_str)
                    });
                    if let Some(s) = raw
                        && let Some(pkg) = bare_package_name(s)
                    {
                        packages.push(pkg);
                    }
                }
            }
        }
        if let Some(wp) = obj.get("webpack") {
            let wp_fact = extract_webpack_config("next", wp, &[]);
            entries.extend(wp_fact.entries);
            packages.extend(wp_fact.packages);
        }
    }

    finish_fact("next", entries, packages)
}

/// Extract entries (`entry`) and optional `publint`/`attw` packages from `tsdown.config.*`.
pub fn extract_tsdown_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut fact = extract_generic_config("tsdown", val, imports, &["entry"], &[]);
    let mut check_obj = |obj: &Map<String, Value>| {
        if obj
            .get("publint")
            .is_some_and(|v| !matches!(v, Value::Bool(false) | Value::Null))
        {
            fact.packages.push("publint".to_string());
        }
        if obj
            .get("attw")
            .is_some_and(|v| !matches!(v, Value::Bool(false) | Value::Null))
        {
            fact.packages.push("@arethetypeswrong/core".to_string());
        }
    };
    match val {
        Value::Object(obj) => check_obj(obj),
        Value::Array(arr) => {
            for item in arr {
                if let Value::Object(obj) = item {
                    check_obj(obj);
                }
            }
        }
        _ => {}
    }
    finish_fact("tsdown", fact.entries, fact.packages)
}

/// Extract `entryPoints` (string, string[], object map, or `{ in, out }[]`) from `esbuild.config.*`.
pub fn extract_esbuild_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = Vec::new();
    let packages = imports.to_vec();
    let mut collect_ep = |ep: &Value| match ep {
        Value::String(s) => {
            let norm = normalize_rel_path(s);
            if !norm.is_empty() && !norm.starts_with("..") {
                entries.push(norm);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                let raw = item.as_str().or_else(|| {
                    item.as_object()
                        .and_then(|o| o.get("in"))
                        .and_then(Value::as_str)
                });
                if let Some(s) = raw {
                    let norm = normalize_rel_path(s);
                    if !norm.is_empty() && !norm.starts_with("..") {
                        entries.push(norm);
                    }
                }
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                if let Some(s) = v.as_str() {
                    let norm = normalize_rel_path(s);
                    if !norm.is_empty() && !norm.starts_with("..") {
                        entries.push(norm);
                    }
                }
            }
        }
        _ => {}
    };
    match val {
        Value::Object(obj) => {
            if let Some(ep) = obj.get("entryPoints") {
                collect_ep(ep);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(ep) = item.get("entryPoints") {
                    collect_ep(ep);
                }
            }
        }
        _ => {}
    }
    finish_fact("esbuild", entries, packages)
}

/// Extract plugins and `conventional-changelog-<preset>` packages from semantic-release configs.
pub fn extract_semantic_release_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = Vec::new();
    let mut packages: Vec<String> = imports.to_vec();
    let push_preset = |preset: &str, packages: &mut Vec<String>| {
        let trimmed = preset.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(pkg) = bare_package_name(trimmed) {
            if pkg.starts_with("conventional-changelog-") {
                packages.push(pkg);
            } else {
                packages.push(format!("conventional-changelog-{pkg}"));
            }
        }
    };
    if let Some(obj) = val.as_object() {
        if let Some(ext) = obj.get("extends") {
            let mut items = vec![];
            collect_string_leaves(ext, &mut items);
            for s in items {
                classify_rel_or_pkg(&s, &mut entries, &mut packages);
            }
        }
        if let Some(preset) = obj.get("preset") {
            for_each_str_value(preset, |p| push_preset(p, &mut packages));
        }
        if let Some(plugins) = obj.get("plugins").and_then(Value::as_array) {
            for item in plugins {
                let (name, opts) = match item {
                    Value::String(s) => (Some(s.as_str()), None),
                    Value::Array(a) => (a.first().and_then(Value::as_str), a.get(1)),
                    _ => (None, None),
                };
                if let Some(s) = name {
                    classify_rel_or_pkg(s, &mut entries, &mut packages);
                }
                if let Some(preset) = opts.and_then(|o| o.get("preset")).and_then(Value::as_str) {
                    push_preset(preset, &mut packages);
                }
            }
        }
    }
    finish_fact("semantic-release", entries, packages)
}

/// Extract builder packages, asset/style packages, and custom webpack configs from `angular.json`.
pub fn extract_angular_json(val: &Value) -> ToolConfigFact {
    let mut entries = Vec::new();
    let mut packages = Vec::new();
    let push_nm_or_pkg = |raw: &str, packages: &mut Vec<String>| {
        let stripped = raw.trim().strip_prefix("./").unwrap_or(raw.trim());
        if let Some(rest) = stripped.strip_prefix("node_modules/") {
            if let Some(pkg) = bare_package_name(rest) {
                packages.push(pkg);
            }
        } else if !stripped.starts_with('/')
            && !stripped.starts_with('.')
            && let Some(pkg) = bare_package_name(stripped)
        {
            packages.push(pkg);
        }
    };
    let inspect_options =
        |opts: &Map<String, Value>, entries: &mut Vec<String>, packages: &mut Vec<String>| {
            for key in ["main", "browser", "server", "tsConfig"] {
                if let Some(s) = opts.get(key).and_then(Value::as_str) {
                    let norm = normalize_rel_path(s);
                    if !norm.is_empty() && !norm.starts_with("..") {
                        entries.push(norm);
                    }
                }
            }
            if let Some(cw) = opts
                .get("customWebpackConfig")
                .and_then(|c| c.get("path"))
                .and_then(Value::as_str)
            {
                let norm = normalize_rel_path(cw);
                if !norm.is_empty() && !norm.starts_with("..") {
                    entries.push(norm);
                }
            }
            for key in ["styles", "scripts", "polyfills"] {
                if let Some(v) = opts.get(key) {
                    let items: Vec<&str> = match v {
                        Value::String(s) => vec![s.as_str()],
                        Value::Array(arr) => arr
                            .iter()
                            .filter_map(|item| {
                                item.as_str().or_else(|| {
                                    item.as_object()
                                        .and_then(|o| o.get("input"))
                                        .and_then(Value::as_str)
                                })
                            })
                            .collect(),
                        _ => vec![],
                    };
                    for s in items {
                        let trimmed = s.trim();
                        if let Some(rest) = trimmed
                            .strip_prefix("./")
                            .unwrap_or(trimmed)
                            .strip_prefix("node_modules/")
                        {
                            if let Some(pkg) = bare_package_name(rest) {
                                packages.push(pkg);
                            }
                        } else if trimmed.contains('/') && !trimmed.starts_with('@') {
                            // Workspace file path (e.g. `src/styles.scss`) — credit as entry, not pkg.
                            let norm = normalize_rel_path(trimmed);
                            if !norm.is_empty() && !norm.starts_with("..") {
                                entries.push(norm);
                            }
                        } else {
                            push_nm_or_pkg(trimmed, packages);
                        }
                    }
                }
            }
            if let Some(assets) = opts.get("assets").and_then(Value::as_array) {
                for item in assets {
                    let raw = item.as_str().or_else(|| {
                        item.as_object()
                            .and_then(|o| o.get("input"))
                            .and_then(Value::as_str)
                    });
                    if let Some(s) = raw
                        && let Some(rest) = s
                            .trim()
                            .strip_prefix("./")
                            .unwrap_or(s.trim())
                            .strip_prefix("node_modules/")
                        && let Some(pkg) = bare_package_name(rest)
                    {
                        packages.push(pkg);
                    }
                }
            }
            if let Some(inc) = opts
                .get("stylePreprocessorOptions")
                .and_then(|s| s.get("includePaths"))
                .and_then(Value::as_array)
            {
                for item in inc {
                    if let Some(s) = item.as_str()
                        && let Some(rest) = s
                            .trim()
                            .strip_prefix("./")
                            .unwrap_or(s.trim())
                            .strip_prefix("node_modules/")
                        && let Some(pkg) = bare_package_name(rest)
                    {
                        packages.push(pkg);
                    }
                }
            }
        };

    if let Some(projects) = val.get("projects").and_then(Value::as_object) {
        for proj in projects.values() {
            if let Some(arch) = proj.get("architect").and_then(Value::as_object) {
                for target in arch.values() {
                    if let Some(builder) = target.get("builder").and_then(Value::as_str)
                        && let Some((pkg_part, _)) = builder.split_once(':')
                    {
                        if is_relative_path(pkg_part) {
                            let norm = normalize_rel_path(pkg_part);
                            if !norm.is_empty() && !norm.starts_with("..") {
                                entries.push(norm);
                            }
                        } else if let Some(pkg) = bare_package_name(pkg_part) {
                            packages.push(pkg);
                        }
                    }
                    if let Some(opts) = target.get("options").and_then(Value::as_object) {
                        inspect_options(opts, &mut entries, &mut packages);
                    }
                    if let Some(confs) = target.get("configurations").and_then(Value::as_object) {
                        for c in confs.values() {
                            if let Some(opts) = c.as_object() {
                                inspect_options(opts, &mut entries, &mut packages);
                            }
                        }
                    }
                }
            }
        }
    }
    finish_fact("angular", entries, packages)
}

/// Extract `lib.entryFile` and `assets` from `ng-package.json`.
pub fn extract_ng_package_json(val: &Value) -> ToolConfigFact {
    let mut entries = Vec::new();
    let mut packages = Vec::new();
    if let Some(obj) = val.as_object() {
        if let Some(entry_file) = obj
            .get("lib")
            .and_then(|l| l.get("entryFile"))
            .and_then(Value::as_str)
        {
            let norm = normalize_rel_path(entry_file);
            if !norm.is_empty() && !norm.starts_with("..") {
                entries.push(norm);
            }
        }
        if let Some(assets) = obj.get("assets").and_then(Value::as_array) {
            for item in assets {
                let raw = item.as_str().or_else(|| {
                    item.as_object()
                        .and_then(|o| o.get("input"))
                        .and_then(Value::as_str)
                });
                if let Some(s) = raw {
                    let trimmed = s.trim();
                    if let Some(rest) = trimmed
                        .strip_prefix("./")
                        .unwrap_or(trimmed)
                        .strip_prefix("node_modules/")
                        && let Some(pkg) = bare_package_name(rest)
                    {
                        packages.push(pkg);
                    }
                }
            }
        }
    }
    finish_fact("angular", entries, packages)
}

/// Extract executor packages, webpack configs, and run-commands scripts from Nx `project.json`.
pub fn extract_nx_project_json(val: &Value) -> (ToolConfigFact, Vec<String>) {
    let mut entries = Vec::new();
    let mut packages = Vec::new();
    let mut commands = Vec::new();
    let collect_cmds = |opts: &Map<String, Value>, commands: &mut Vec<String>| {
        for key in ["command", "commands"] {
            if let Some(v) = opts.get(key) {
                match v {
                    Value::String(s) => commands.push(s.clone()),
                    Value::Array(arr) => {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                commands.push(s.to_string());
                            } else if let Some(s) = item.get("command").and_then(Value::as_str) {
                                commands.push(s.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    };
    let collect_webpack = |opts: &Map<String, Value>, entries: &mut Vec<String>| {
        if let Some(p) = opts
            .get("customWebpackConfig")
            .and_then(|c| c.get("path"))
            .and_then(Value::as_str)
            .or_else(|| opts.get("extraWebpackConfig").and_then(Value::as_str))
        {
            let norm = normalize_rel_path(p);
            if !norm.is_empty() && !norm.starts_with("..") {
                entries.push(norm);
            }
        }
    };
    if let Some(targets) = val.get("targets").and_then(Value::as_object) {
        for target in targets.values() {
            if let Some(exec) = target.get("executor").and_then(Value::as_str)
                && let Some((pkg_part, _)) = exec.split_once(':')
                && let Some(pkg) = bare_package_name(pkg_part)
            {
                packages.push(pkg);
            }
            if let Some(obj) = target.as_object() {
                collect_cmds(obj, &mut commands);
                if let Some(opts) = obj.get("options").and_then(Value::as_object) {
                    collect_cmds(opts, &mut commands);
                    collect_webpack(opts, &mut entries);
                }
                if let Some(confs) = obj.get("configurations").and_then(Value::as_object) {
                    for c in confs.values() {
                        if let Some(opts) = c.as_object() {
                            collect_cmds(opts, &mut commands);
                            collect_webpack(opts, &mut entries);
                        }
                    }
                }
            }
        }
    }
    (finish_fact("nx", entries, packages), commands)
}

/// Extract font packages from Astro config (`fonts` / `experimental.fonts`).
pub fn extract_astro_config(val: &Value, imports: &[String]) -> ToolConfigFact {
    let mut entries = Vec::new();
    let mut packages: Vec<String> = imports.to_vec();
    let fonts = val
        .get("fonts")
        .or_else(|| val.get("experimental").and_then(|e| e.get("fonts")));
    if let Some(arr) = fonts.and_then(Value::as_array) {
        for font in arr {
            let Some(obj) = font.as_object() else {
                continue;
            };
            if let Some(opts) = obj.get("options").and_then(Value::as_object) {
                if let Some(pkg) = opts
                    .get("package")
                    .and_then(Value::as_str)
                    .and_then(bare_package_name)
                {
                    packages.push(pkg);
                }
                if let Some(variants) = opts.get("variants").and_then(Value::as_array) {
                    for var in variants {
                        if let Some(src) = var.get("src") {
                            let mut items = vec![];
                            collect_string_leaves(src, &mut items);
                            for s in items {
                                classify_rel_or_pkg(&s, &mut entries, &mut packages);
                            }
                        }
                    }
                }
                // `fontProviders.npm({ remote: false })` loads `@fontsource/<kebab-name>`.
                if opts.get("remote").and_then(Value::as_bool) == Some(false)
                    && let Some(name) = obj.get("name").and_then(Value::as_str)
                {
                    let kebab: String = name
                        .trim()
                        .to_ascii_lowercase()
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                        .collect();
                    let kebab = kebab.trim_matches('-');
                    if !kebab.is_empty() {
                        packages.push(format!("@fontsource/{kebab}"));
                    }
                }
            }
        }
    }
    finish_fact("astro", entries, packages)
}

/// Extract plugins, commands, hooks, and helpClass from `package.json#oclif` or `.oclifrc`.
pub fn extract_oclif_config(val: &Value) -> ToolConfigFact {
    let mut entries = Vec::new();
    let mut packages = Vec::new();
    if let Some(obj) = val.as_object() {
        for key in ["plugins", "devPlugins"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str()
                        && let Some(pkg) = bare_package_name(s)
                    {
                        packages.push(pkg);
                    }
                }
            }
        }
        if let Some(commands) = obj.get("commands") {
            let mut items = vec![];
            collect_string_leaves(commands, &mut items);
            for s in items {
                let norm = normalize_rel_path(&s);
                if !norm.is_empty() && !norm.starts_with("..") {
                    entries.push(format!("{norm}/**/*.{{js,ts,mjs,cjs,mts,cts}}"));
                }
            }
        }
        if let Some(hooks) = obj.get("hooks").and_then(Value::as_object) {
            for v in hooks.values() {
                let mut items = vec![];
                collect_string_leaves(v, &mut items);
                for s in items {
                    let norm = normalize_rel_path(&s);
                    if !norm.is_empty() && !norm.starts_with("..") {
                        entries.push(norm);
                    }
                }
            }
        }
        if let Some(help) = obj.get("helpClass") {
            for_each_str_value(help, |h| {
                classify_rel_or_pkg(h, &mut entries, &mut packages);
            });
        }
    }
    finish_fact("oclif", entries, packages)
}

/// Extract entry points (`main` and `env.*.main`) from `wrangler.json` / `wrangler.jsonc`.
pub fn extract_wrangler_json(val: &Value) -> ToolConfigFact {
    let mut entries = Vec::new();
    if let Some(obj) = val.as_object() {
        if let Some(main) = obj.get("main").and_then(Value::as_str) {
            let norm = normalize_rel_path(main);
            if !norm.is_empty() && !norm.starts_with("..") {
                entries.push(norm);
            }
        }
        if let Some(envs) = obj.get("env").and_then(Value::as_object) {
            for env_val in envs.values() {
                if let Some(main) = env_val.get("main").and_then(Value::as_str) {
                    let norm = normalize_rel_path(main);
                    if !norm.is_empty() && !norm.starts_with("..") {
                        entries.push(norm);
                    }
                }
            }
        }
    }
    finish_fact("wrangler", entries, vec![])
}

/// Strip a trailing `#` comment from a TOML line while respecting single/double-quoted strings.
fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_double && !in_single => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// Extract a TOML string value (basic, literal, or single-line triple-quoted) and report whether
/// it opens an unclosed multiline string (`"""` or `'''`).
fn parse_toml_string_rhs(v: &str) -> (Option<&str>, Option<&'static str>) {
    if let Some(rest) = v.strip_prefix("\"\"\"") {
        if let Some((inner, _)) = rest.split_once("\"\"\"") {
            (Some(inner), None)
        } else {
            (None, Some("\"\"\""))
        }
    } else if let Some(rest) = v.strip_prefix("'''") {
        if let Some((inner, _)) = rest.split_once("'''") {
            (Some(inner), None)
        } else {
            (None, Some("'''"))
        }
    } else if let Some(rest) = v.strip_prefix('"') {
        let bytes = rest.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                return (Some(&rest[..i]), None);
            }
            i += 1;
        }
        (None, None)
    } else if let Some(rest) = v.strip_prefix('\'') {
        (rest.split_once('\'').map(|(s, _)| s), None)
    } else {
        (None, None)
    }
}

/// Advance multiline string state (`"""` / `'''`) across a line that is not a `main = ...` value.
fn update_toml_multiline_state(line: &str, open: &mut Option<&'static str>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(delim) = *open {
            if delim == "\"\"\"" && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if line[i..].starts_with(delim) {
                *open = None;
                i += 3;
                continue;
            }
            i += 1;
        } else if bytes[i] == b'#' {
            break;
        } else if line[i..].starts_with("\"\"\"") {
            *open = Some("\"\"\"");
            i += 3;
        } else if line[i..].starts_with("'''") {
            *open = Some("'''");
            i += 3;
        } else if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        } else if bytes[i] == b'\'' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\'' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
}

/// Extract entry points (`main` and `[env.*]` `main`) from `wrangler.toml`.
pub fn extract_wrangler_toml(source: &str) -> ToolConfigFact {
    let mut entries = Vec::new();
    let mut in_allowed_section = true;
    let mut open_multiline: Option<&'static str> = None;
    for raw_line in source.lines() {
        if open_multiline.is_some() {
            update_toml_multiline_state(raw_line, &mut open_multiline);
            continue;
        }
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let header = strip_toml_comment(line).trim();
            // Accept only direct `[env.<name>]` tables (including spaced `[ env . prod ]` and
            // quoted `[env."prod#1"]`), excluding descendant tables such as `[env.production.vars]`.
            in_allowed_section = !header.starts_with("[[")
                && header
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .map(str::trim)
                    .and_then(|inner| inner.strip_prefix("env"))
                    .map(str::trim_start)
                    .and_then(|after_env| after_env.strip_prefix('.'))
                    .map(str::trim)
                    .is_some_and(|name| {
                        if let Some(rest) = name.strip_prefix('"') {
                            rest.strip_suffix('"')
                                .is_some_and(|inner| !inner.is_empty() && !inner.contains('"'))
                        } else if let Some(rest) = name.strip_prefix('\'') {
                            rest.strip_suffix('\'')
                                .is_some_and(|inner| !inner.is_empty() && !inner.contains('\''))
                        } else {
                            !name.is_empty()
                                && !name.contains('.')
                                && !name.contains(char::is_whitespace)
                        }
                    });
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v_trimmed = v.trim();
            if in_allowed_section && k.trim() == "main" {
                let (unquoted, next_multi) = parse_toml_string_rhs(v_trimmed);
                open_multiline = next_multi;
                if let Some(main) = unquoted {
                    let norm = normalize_rel_path(main);
                    if !norm.is_empty() && !norm.starts_with("..") {
                        entries.push(norm);
                    }
                }
            } else {
                update_toml_multiline_state(v_trimmed, &mut open_multiline);
            }
        }
    }
    finish_fact("wrangler", entries, vec![])
}

/// Extract shell commands (`buildCommand`, `installCommand`, `devCommand`) from `vercel.json`.
pub fn extract_vercel_scripts(val: &Value) -> Vec<(String, String)> {
    let Some(obj) = val.as_object() else {
        return vec![];
    };
    let mut out = Vec::new();
    for key in ["buildCommand", "installCommand", "devCommand"] {
        if let Some(cmd) = obj.get(key).and_then(Value::as_str)
            && !cmd.trim().is_empty()
        {
            out.push((key.to_string(), cmd.to_string()));
        }
    }
    out
}

pub fn extract_generic_config(
    convention: &str,
    val: &Value,
    imports: &[String],
    entry_keys: &[&str],
    pkg_keys: &[&str],
) -> ToolConfigFact {
    let mut entries: Vec<String> = Vec::new();
    let mut packages: Vec<String> = imports.to_vec();

    fn collect_entry_val(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                let norm = normalize_rel_path(s);
                if !norm.is_empty() && !norm.starts_with("..") {
                    out.push(norm);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect_entry_val(item, out);
                }
            }
            Value::Object(map) => {
                for item in map.values() {
                    collect_entry_val(item, out);
                }
            }
            _ => {}
        }
    }

    fn collect_pkg_val(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                if let Some(pkg) = bare_package_name(s) {
                    out.push(pkg);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect_pkg_val(item, out);
                }
            }
            Value::Object(map) => {
                for k in map.keys() {
                    if let Some(pkg) = bare_package_name(k) {
                        out.push(pkg);
                    }
                }
            }
            _ => {}
        }
    }

    let inspect_obj =
        |obj: &Map<String, Value>, entries: &mut Vec<String>, packages: &mut Vec<String>| {
            for &k in entry_keys {
                if let Some(v) = obj.get(k) {
                    collect_entry_val(v, entries);
                }
            }
            for &k in pkg_keys {
                if let Some(v) = obj.get(k) {
                    collect_pkg_val(v, packages);
                }
            }
        };

    match val {
        Value::Object(map) => inspect_obj(map, &mut entries, &mut packages),
        Value::Array(arr) => {
            for item in arr {
                if let Some(map) = item.as_object() {
                    inspect_obj(map, &mut entries, &mut packages);
                }
            }
        }
        _ => {}
    }

    let entries = normalize_and_dedup_entries(entries);
    packages.sort();
    packages.dedup();
    ToolConfigFact {
        convention: convention.to_string(),
        entries,
        packages,
        bins: vec![],
    }
}

fn resolve_html_src(src: &str, html_rel_dir: &str, vite_root: Option<&str>) -> Option<String> {
    let src = src.trim();
    if src.is_empty()
        || src.starts_with("http://")
        || src.starts_with("https://")
        || src.starts_with("//")
        || src.starts_with("data:")
        || src.starts_with("blob:")
        || src.starts_with("javascript:")
    {
        return None;
    }
    let src = src.split(['?', '#']).next().unwrap_or(src);
    if src.is_empty() {
        return None;
    }
    let joined = if let Some(rest) = src.strip_prefix('/') {
        match vite_root {
            Some(r) if !r.is_empty() && r != "." => format!("{r}/{rest}"),
            _ => rest.to_string(),
        }
    } else if html_rel_dir.is_empty() || html_rel_dir == "." {
        src.to_string()
    } else {
        format!("{html_rel_dir}/{src}")
    };
    let norm = normalize_rel_path(&joined);
    (!norm.is_empty() && norm != ".").then_some(norm)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn collect_string_leaves(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) if !s.is_empty() => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| collect_string_leaves(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_string_leaves(x, out)),
        _ => {}
    }
}

/// Visit a single string value or an array of string alternatives produced by
/// `combine_branch_values` (e.g. `process.env.CI ? "./a.ts" : "./b.ts"`).
fn for_each_str_value(val: &Value, mut f: impl FnMut(&str)) {
    match val {
        Value::String(s) => f(s),
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    f(s);
                }
            }
        }
        _ => {}
    }
}

fn classify_rel_or_pkg(raw: &str, entries: &mut Vec<String>, packages: &mut Vec<String>) {
    let raw = raw.trim();
    if raw.is_empty() {
        return;
    }
    if is_relative_path(raw) {
        let norm = normalize_rel_path(raw);
        if !norm.is_empty() && norm != "." {
            entries.push(norm);
        }
    } else if let Some(pkg) = bare_package_name(raw) {
        packages.push(pkg);
    }
}

fn is_relative_path(s: &str) -> bool {
    s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with('/')
        || s.contains('/') && !s.starts_with('@') && has_source_ext(s)
}

fn has_source_ext(s: &str) -> bool {
    matches!(
        s.rsplit('.').next(),
        Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "html")
    )
}

/// Normalize a relative path: convert `\`, resolve `.` and `..`, strip leading `./` or `/`.
pub fn normalize_rel_path(raw: &str) -> String {
    let owned = raw.replace('\\', "/");
    let mut parts: Vec<&str> = vec![];
    for seg in owned.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn normalize_and_dedup_entries(entries: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = entries
        .into_iter()
        .map(|e| normalize_rel_path(&e))
        .filter(|e| !e.is_empty() && e != ".")
        .collect();
    out.sort();
    out.dedup();
    out
}

fn dedup_sorted(mut items: Vec<String>) -> Vec<String> {
    items.sort();
    items.dedup();
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(filename: &str, src: &str) -> JsConfigEval {
        let alloc = Allocator::default();
        eval_js_config(Path::new(filename), src, &alloc)
    }

    #[test]
    fn eval_js_config_handles_ts_wrappers_bindings_paths_and_merge() {
        let src = r#"
            import { defineConfig, mergeConfig } from 'vite';
            import react from '@vitejs/plugin-react';
            import path from 'node:path';
            import { fileURLToPath } from 'node:url';

            const base = {
                build: {
                    rollupOptions: {
                        input: {
                            main: path.resolve(__dirname, 'index.html'),
                            admin: fileURLToPath(new URL('./src/admin.ts', import.meta.url)),
                        },
                    },
                },
            };

            const extra = {
                build: {
                    lib: {
                        entry: `${__dirname}/src/lib.ts`,
                    },
                },
            } as const;

            export default defineConfig(({ mode }) => {
                return mergeConfig(base, extra);
            });
        "#;
        let res = eval("vite.config.ts", src);
        assert_eq!(res.imports, ["@vitejs/plugin-react", "vite"]);
        let fact = extract_vite_config(&res.value, &res.imports);
        assert_eq!(fact.entries, ["index.html", "src/admin.ts", "src/lib.ts"]);
        assert_eq!(fact.packages, ["@vitejs/plugin-react", "vite"]);
    }

    #[test]
    fn eval_js_config_handles_cjs_module_exports_and_require_resolve() {
        let src = r#"
            const presets = ['@babel/env', ['@babel/react', { runtime: 'automatic' }]];
            module.exports = {
                presets: [...presets, 'module:metro-react-native-babel-preset'],
                plugins: [
                    '@babel/transform-runtime',
                    'lodash',
                    '@myorg/custom',
                    './tools/local-plugin.js',
                    require.resolve('babel-plugin-macros'),
                ],
                env: {
                    test: {
                        plugins: ['dynamic-import-node'],
                    },
                },
            };
        "#;
        let res = eval("babel.config.js", src);
        let fact = extract_babel_config(&res.value, &res.imports);
        assert_eq!(fact.entries, ["tools/local-plugin.js"]);
        assert_eq!(
            fact.packages,
            [
                "@babel/plugin-transform-runtime",
                "@babel/preset-env",
                "@babel/preset-react",
                "@myorg/babel-plugin-custom",
                "babel-plugin-dynamic-import-node",
                "babel-plugin-lodash",
                "babel-plugin-macros",
                "metro-react-native-babel-preset",
            ]
        );
    }

    #[test]
    fn extract_jest_config_covers_entries_packages_backrefs_and_projects() {
        let val: Value = serde_json::json!({
            "preset": "ts-jest",
            "testEnvironment": "jsdom",
            "setupFiles": ["<rootDir>/src/setup.ts"],
            "setupFilesAfterEnv": ["./test/afterEnv.ts"],
            "globalSetup": "<rootDir>/test/globalSetup.ts",
            "transform": {
                "^.+\\.tsx?$": ["ts-jest", { "tsconfig": "tsconfig.json" }],
                "^.+\\.svg$": "<rootDir>/test/svgTransform.js"
            },
            "reporters": ["default", "summary", "github-actions", ["jest-junit", {}]],
            "moduleNameMapper": {
                "^@/(.*)$": "<rootDir>/src/$1",
                "\\.css$": "<rootDir>/test/styleMock.js"
            },
            "projects": [
                {
                    "testEnvironment": "node",
                    "setupFiles": ["<rootDir>/packages/a/setup.ts"]
                }
            ]
        });
        let fact = extract_jest_config(&val, &[]);
        assert_eq!(
            fact.entries,
            [
                "packages/a/setup.ts",
                "src/setup.ts",
                "test/afterEnv.ts",
                "test/globalSetup.ts",
                "test/styleMock.js",
                "test/svgTransform.js",
            ]
        );
        assert_eq!(
            fact.packages,
            ["jest-environment-jsdom", "jest-junit", "ts-jest"]
        );
    }

    #[test]
    fn extract_vitest_config_covers_environment_coverage_browser_and_workspace() {
        let val: Value = serde_json::json!({
            "test": {
                "setupFiles": ["./src/test/setup.ts"],
                "globalSetup": "./src/test/global.ts",
                "environment": "happy-dom",
                "reporters": ["default", "verbose", "vitest-sonar-reporter"],
                "coverage": {
                    "provider": "v8",
                    "customProviderModule": "./src/test/cov.ts"
                },
                "browser": {
                    "provider": "playwright"
                }
            }
        });
        let fact = extract_vitest_config(&val, &["vitest".to_string()]);
        assert_eq!(
            fact.entries,
            ["src/test/cov.ts", "src/test/global.ts", "src/test/setup.ts"]
        );
        assert_eq!(
            fact.packages,
            [
                "@vitest/coverage-v8",
                "happy-dom",
                "playwright",
                "vitest",
                "vitest-sonar-reporter",
            ]
        );
    }

    #[test]
    fn extract_playwright_config_covers_test_dir_and_reporters() {
        let val: Value = serde_json::json!({
            "testDir": "./e2e",
            "globalSetup": "./e2e/global-setup.ts",
            "globalTeardown": "./e2e/global-teardown.ts",
            "reporter": [["html"], ["allure-playwright", {}], "./e2e/custom-reporter.ts"],
            "projects": [
                { "name": "api", "testDir": "tests/api" }
            ]
        });
        let fact = extract_playwright_config(&val, &["@playwright/test".to_string()]);
        assert_eq!(
            fact.entries,
            [
                "e2e/**/*.spec.ts"
                    .replace(".spec.ts", ".{test,spec}.{js,jsx,ts,tsx,mjs,cjs,mts,cts}"),
                "e2e/custom-reporter.ts".to_string(),
                "e2e/global-setup.ts".to_string(),
                "e2e/global-teardown.ts".to_string(),
                "tests/api/**/*.{test,spec}.{js,jsx,ts,tsx,mjs,cjs,mts,cts}".to_string(),
            ]
        );
        assert_eq!(fact.packages, ["@playwright/test", "allure-playwright"]);
    }

    #[test]
    fn extract_storybook_config_normalizes_from_storybook_dir_and_extglobs() {
        let val: Value = serde_json::json!({
            "stories": [
                "../src/**/*.stories.@(js|jsx|ts|tsx)",
                { "directory": "../packages/ui/src", "files": "*.stories.@(ts|tsx)" }
            ],
            "addons": [
                "@storybook/addon-essentials",
                { "name": "@storybook/addon-interactions" },
                "./local-addon.ts"
            ],
            "framework": { "name": "@storybook/react-vite", "options": {} },
            "core": { "builder": "vite" }
        });
        let fact = extract_storybook_config(&val, &[]);
        assert_eq!(
            fact.entries,
            [
                ".storybook/local-addon.ts",
                "packages/ui/src/*.stories.{ts,tsx}",
                "src/**/*.stories.{js,jsx,ts,tsx}",
            ]
        );
        assert_eq!(
            fact.packages,
            [
                "@storybook/addon-essentials",
                "@storybook/addon-interactions",
                "@storybook/builder-vite",
                "@storybook/react-vite",
            ]
        );
    }

    #[test]
    fn extract_html_script_entries_scans_local_scripts() {
        let html = r#"
            <!doctype html>
            <html>
              <head>
                <script src="https://cdn.example.com/lib.js"></script>
                <script src="//cdn.example.com/a.js"></script>
                <script type="module" src="/src/main.tsx?v=1"></script>
                <SCRIPT defer SRC='./local.js#hash'></SCRIPT>
              </head>
            </html>
        "#;
        assert_eq!(
            extract_html_script_entries(html, "", None),
            ["local.js", "src/main.tsx"]
        );
        assert_eq!(
            extract_html_script_entries(html, "pages", Some("client")),
            ["client/src/main.tsx", "pages/local.js"]
        );
    }

    #[test]
    fn extract_webpack_eslint_cypress_and_next_configs() {
        let wp = serde_json::json!({
            "entry": { "main": { "import": "./src/main.ts" }, "worker": ["./src/worker.ts"] },
            "module": {
                "rules": [
                    { "use": ["style-loader", { "loader": "css-loader?modules" }] },
                    { "loader": "babel-loader" }
                ]
            }
        });
        let wp_fact = extract_webpack_config("webpack", &wp, &[]);
        assert_eq!(wp_fact.entries, ["src/main.ts", "src/worker.ts"]);
        assert_eq!(
            wp_fact.packages,
            ["babel-loader", "css-loader", "style-loader"]
        );

        // Top-level entry literally named `import` must not be mistaken for a descriptor object.
        let wp_named_import = serde_json::json!({
            "entry": { "import": "./src/import.ts", "worker": "./src/worker.ts" }
        });
        assert_eq!(
            extract_webpack_config("webpack", &wp_named_import, &[]).entries,
            ["src/import.ts", "src/worker.ts"]
        );

        let eslint = serde_json::json!({
            "extends": [
                "eslint:recommended",
                "prettier",
                "plugin:react/recommended",
                "plugin:@typescript-eslint/recommended",
                "plugin:@next/next/recommended",
                "plugin:@tanstack/eslint-plugin-query/recommended",
                "@acme/base"
            ],
            "plugins": ["import", "@typescript-eslint"],
            "parser": "@typescript-eslint/parser"
        });
        let es_fact = extract_eslint_config(&eslint, &[]);
        assert_eq!(
            es_fact.packages,
            [
                "@acme/eslint-config-base",
                "@next/eslint-plugin-next",
                "@tanstack/eslint-plugin-query",
                "@typescript-eslint/eslint-plugin",
                "@typescript-eslint/parser",
                "eslint-config-prettier",
                "eslint-plugin-import",
                "eslint-plugin-react",
            ]
        );

        let cy = serde_json::json!({
            "e2e": { "specPattern": "cypress/e2e/**/*.cy.ts", "supportFile": "cypress/support/e2e.ts" }
        });
        let cy_fact = extract_cypress_config(&cy, &[]);
        assert_eq!(
            cy_fact.entries,
            ["cypress/e2e/**/*.cy.ts", "cypress/support/e2e.ts"]
        );

        let next = serde_json::json!({
            "transpilePackages": ["@acme/ui"],
            "images": { "loaderFile": "./src/image-loader.ts" },
            "experimental": { "swcPlugins": [["next-superjson-plugin", {}]] }
        });
        let next_fact = extract_next_config(&next, &[]);
        assert_eq!(next_fact.entries, ["src/image-loader.ts"]);
        assert_eq!(next_fact.packages, ["@acme/ui", "next-superjson-plugin"]);
    }

    #[test]
    fn eslint_flat_compat_wrangler_and_vercel_extractors() {
        let alloc = Allocator::default();
        let eslint_src = r#"
import { FlatCompat } from "@eslint/eslintrc";
const compat = new FlatCompat({ baseDirectory: __dirname });
export default [
  ...compat.extends("next/core-web-vitals", "plugin:react/recommended", "prettier"),
  ...compat.plugins("react-hooks", "@typescript-eslint"),
  ...compat.config({ extends: ["airbnb"], plugins: ["import"] }),
];
"#;
        let eval = eval_js_config(Path::new("eslint.config.mjs"), eslint_src, &alloc);
        let es_fact = extract_eslint_config(&eval.value, &eval.imports);
        assert_eq!(
            es_fact.packages,
            [
                "@eslint/eslintrc",
                "@typescript-eslint/eslint-plugin",
                "eslint-config-airbnb",
                "eslint-config-next",
                "eslint-config-prettier",
                "eslint-plugin-import",
                "eslint-plugin-react",
                "eslint-plugin-react-hooks",
            ]
        );

        let wrangler_json = serde_json::json!({
            "main": "./src/worker.ts",
            "env": {
                "staging": { "main": "src/staging-worker.ts" }
            }
        });
        assert_eq!(
            extract_wrangler_json(&wrangler_json).entries,
            ["src/staging-worker.ts", "src/worker.ts"]
        );

        let wrangler_toml = r#"
name = "my-worker"
main = "src/index.ts"

[vars]
main = "not-an-entry"

[env.production]
main = "./src/prod.ts"

[env.production.vars]
main = "src/not-a-prod-entry.ts"
"#;
        assert_eq!(
            extract_wrangler_toml(wrangler_toml).entries,
            ["src/index.ts", "src/prod.ts"]
        );

        let vercel_json = serde_json::json!({
            "buildCommand": "turbo run build && vite build",
            "installCommand": "pnpm install",
            "devCommand": "next dev"
        });
        let vercel_scripts = extract_vercel_scripts(&vercel_json);
        assert_eq!(vercel_scripts.len(), 3);
        assert_eq!(
            vercel_scripts[0],
            (
                "buildCommand".into(),
                "turbo run build && vite build".into()
            )
        );
    }

    #[test]
    fn eval_js_config_supports_named_default_ts_export_assign_object_assign_and_mutations() {
        let named_default = eval(
            "vite.config.ts",
            r#"
                const cfg = { build: { lib: { entry: './src/entry.ts' } } };
                export { cfg as default };
            "#,
        );
        assert_eq!(
            extract_vite_config(&named_default.value, &named_default.imports).entries,
            ["src/entry.ts"]
        );

        let ts_export_eq = eval(
            "webpack.config.ts",
            r#"
                const base = { entry: './src/app.ts' };
                const merged = Object.assign({}, base, {
                    module: { rules: [{ loader: 'ts-loader' }] },
                });
                export = merged;
            "#,
        );
        let wp = extract_webpack_config("webpack", &ts_export_eq.value, &ts_export_eq.imports);
        assert_eq!(wp.entries, ["src/app.ts"]);
        assert_eq!(wp.packages, ["ts-loader"]);

        let mutated = eval(
            "webpack.config.js",
            r#"
                const config = {
                    entry: './src/main.js',
                    module: { rules: [{ loader: 'css-loader' }] },
                };
                config.entry = './src/override.js';
                module.exports = config;
            "#,
        );
        let wp_mut = extract_webpack_config("webpack", &mutated.value, &mutated.imports);
        assert_eq!(wp_mut.entries, ["src/override.js"]);
        assert_eq!(wp_mut.packages, ["css-loader"]);

        let fn_call = eval(
            "vite.config.ts",
            r#"
                function makeConfig() {
                    const c = { build: { lib: { entry: './src/a.ts' } } };
                    c.build.lib.entry = './src/b.ts';
                    return c;
                }
                export default makeConfig();
            "#,
        );
        assert_eq!(
            extract_vite_config(&fn_call.value, &fn_call.imports).entries,
            ["src/b.ts"]
        );
    }

    #[test]
    fn extracts_webpack_babel_loader_provide_plugin_rollup_babel_and_eslint_parser_options() {
        let wp_src = r#"
            const path = require('node:path');
            const webpack = require('webpack');
            module.exports = {
                entry: './src/index.js',
                module: {
                    rules: [
                        {
                            test: /\.js$/,
                            use: {
                                loader: 'babel-loader',
                                options: {
                                    presets: ['@babel/env', 'react'],
                                    plugins: ['@babel/transform-runtime', ['styled-components', {}]],
                                },
                            },
                        },
                        {
                            test: /\.jsx$/,
                            loader: 'babel-loader',
                            query: { presets: ['@acme/custom'] },
                        },
                    ],
                },
                plugins: [
                    new webpack.ProvidePlugin({
                        Buffer: ['buffer', 'Buffer'],
                        $: 'jquery',
                        helper: path.resolve(__dirname, 'src/global-helper.js'),
                        raw: 'raw-loader!text-pkg/data',
                        rel: './ignored-relative.js',
                    }),
                ],
            };
        "#;
        let wp_eval = eval("webpack.config.js", wp_src);
        let wp_fact = extract_webpack_config("webpack", &wp_eval.value, &wp_eval.imports);
        assert_eq!(wp_fact.entries, ["src/global-helper.js", "src/index.js"]);
        assert_eq!(
            wp_fact.packages,
            [
                "@acme/babel-preset-custom",
                "@babel/plugin-transform-runtime",
                "@babel/preset-env",
                "babel-loader",
                "babel-plugin-styled-components",
                "babel-preset-react",
                "buffer",
                "jquery",
                "raw-loader",
                "text-pkg",
                "webpack",
            ]
        );

        let rollup_src = r#"
            import { babel, getBabelOutputPlugin } from '@rollup/plugin-babel';
            export default [
                {
                    input: 'src/index.ts',
                    plugins: [
                        babel({ presets: ['@babel/typescript'], plugins: ['lodash'] }),
                        getBabelOutputPlugin({ presets: ['@babel/env'] }),
                    ],
                },
            ];
        "#;
        let rollup_eval = eval("rollup.config.mjs", rollup_src);
        let rollup_fact = extract_rollup_config("rollup", &rollup_eval.value, &rollup_eval.imports);
        assert_eq!(rollup_fact.entries, ["src/index.ts"]);
        assert_eq!(
            rollup_fact.packages,
            [
                "@babel/preset-env",
                "@babel/preset-typescript",
                "@rollup/plugin-babel",
                "babel-plugin-lodash",
            ]
        );

        let eslint_src = r#"
            import importX from 'eslint-plugin-import-x';
            export default [
                importX.flatConfigs.typescript,
                {
                    languageOptions: {
                        parserOptions: {
                            parser: { ts: '@typescript-eslint/parser', js: 'espree' },
                            templateTokenizer: { pug: 'vue-eslint-parser-pug' },
                            babelOptions: {
                                presets: ['@babel/react'],
                                plugins: ['@babel/syntax-decorators'],
                            },
                        },
                    },
                    settings: {
                        'import/resolver': {
                            node: true,
                            webpack: { config: './webpack.config.js' },
                            disabled: false,
                        },
                    },
                },
            ];
        "#;
        let es_eval = eval("eslint.config.mjs", eslint_src);
        let es_fact = extract_eslint_config(&es_eval.value, &es_eval.imports);
        assert_eq!(
            es_fact.packages,
            [
                "@babel/plugin-syntax-decorators",
                "@babel/preset-react",
                "@typescript-eslint/parser",
                "eslint-import-resolver-typescript",
                "eslint-import-resolver-webpack",
                "eslint-plugin-import-x",
                "vue-eslint-parser-pug",
            ]
        );

        let legacy_eslint = serde_json::json!({
            "extends": ["plugin:import-x/typescript"],
            "parser": "vue-eslint-parser",
            "parserOptions": {
                "parser": "@babel/eslint-parser",
                "babelOptions": { "presets": ["@babel/env"] }
            }
        });
        let legacy_fact = extract_eslint_config(&legacy_eslint, &[]);
        assert_eq!(
            legacy_fact.packages,
            [
                "@babel/eslint-parser",
                "@babel/preset-env",
                "eslint-import-resolver-typescript",
                "eslint-plugin-import-x",
                "vue-eslint-parser",
            ]
        );
    }

    #[test]
    fn binds_local_wrapper_function_params_and_preserves_provide_plugin_provenance() {
        // Local function wrapper spreading its parameter must bind `config` before evaluating.
        let wrapper_src = r#"
            function wrap(config) {
                return { ...config, mode: 'production' };
            }
            module.exports = wrap({
                entry: './src/main.js',
                module: { rules: [{ loader: 'ts-loader' }] },
            });
        "#;
        let wrapper_eval = eval("webpack.config.js", wrapper_src);
        let wrapper_fact =
            extract_webpack_config("webpack", &wrapper_eval.value, &wrapper_eval.imports);
        assert_eq!(wrapper_fact.entries, ["src/main.js"]);
        assert!(
            wrapper_fact.packages.contains(&"ts-loader".to_string()),
            "{:?}",
            wrapper_fact.packages
        );

        // ProvidePlugin must treat bare package subpaths (e.g. `jquery/dist/jquery.js`) as
        // package facts while keeping resolved local paths (`path.resolve`, `require.resolve`)
        // as entries and ignoring bare consumer-relative `./...` paths.
        let provide_src = r#"
            const path = require('path');
            const webpack = require('webpack');
            const helper = path.resolve(__dirname, 'src/helper.js');
            module.exports = {
                plugins: [
                    new webpack.ProvidePlugin({
                        $: 'jquery/dist/jquery.js',
                        Helper: helper,
                        ReqLocal: require.resolve('./src/req-local.js'),
                        ReqPkg: require.resolve('lodash/fp.js'),
                        ConsumerRel: './consumer-relative.js',
                    }),
                ],
            };
        "#;
        let provide_eval = eval("webpack.config.js", provide_src);
        let provide_fact =
            extract_webpack_config("webpack", &provide_eval.value, &provide_eval.imports);
        assert_eq!(provide_fact.entries, ["src/helper.js", "src/req-local.js"]);
        assert!(
            provide_fact.packages.contains(&"jquery".to_string()),
            "{:?}",
            provide_fact.packages
        );
        assert!(
            provide_fact.packages.contains(&"lodash".to_string()),
            "{:?}",
            provide_fact.packages
        );

        // `extract_tsconfig` normalizes `compilerOptions.types` subpaths to owning package names.
        let ts_val = serde_json::json!({
            "compilerOptions": {
                "types": ["vitest/globals", "node", "@testing-library/jest-dom/vitest"]
            }
        });
        let ts_fact = extract_tsconfig(&ts_val);
        assert!(
            ts_fact.packages.contains(&"vitest".to_string()),
            "{ts_fact:?}"
        );
        assert!(
            !ts_fact.packages.contains(&"vitest/globals".to_string()),
            "{ts_fact:?}"
        );
        assert!(
            ts_fact.packages.contains(&"@types/node".to_string()),
            "{ts_fact:?}"
        );
        assert!(
            ts_fact
                .packages
                .contains(&"@testing-library/jest-dom".to_string()),
            "{ts_fact:?}"
        );
    }

    #[test]
    fn preserves_lexical_scope_param_defaults_and_bounds_exponential_eval() {
        // Calling a top-level helper from inside a wrapper with a same-named parameter must
        // resolve free identifiers in the helper's declaration scope, not the caller's params.
        let lexical_src = r#"
            const config = { entry: './src/root.js' };
            function readConfig() { return config; }
            function wrap(config) { return readConfig(); }
            module.exports = wrap({ entry: './src/caller.js' });
        "#;
        let lexical_eval = eval("webpack.config.js", lexical_src);
        let lexical_fact =
            extract_webpack_config("webpack", &lexical_eval.value, &lexical_eval.imports);
        assert_eq!(lexical_fact.entries, ["src/root.js"]);

        // Parameter defaults must see earlier parameters bound in the same call rather than
        // outer same-named variables.
        let default_src = r#"
            const base = { entry: './src/wrong.js' };
            function wrap(base, config = base) { return config; }
            module.exports = wrap({ entry: './src/right.js' });
        "#;
        let default_eval = eval("webpack.config.js", default_src);
        let default_fact =
            extract_webpack_config("webpack", &default_eval.value, &default_eval.imports);
        assert_eq!(default_fact.entries, ["src/right.js"]);

        // Destructuring the same property more than once in an object pattern must preserve the
        // value for subsequent bindings rather than consuming it on the first read.
        let dup_destructure_src = r#"
            function wrap({ config: first, config: selected }) {
                return selected;
            }
            module.exports = wrap({ config: { entry: './src/main.js' } });
        "#;
        let dup_eval = eval("webpack.config.js", dup_destructure_src);
        let dup_fact = extract_webpack_config("webpack", &dup_eval.value, &dup_eval.imports);
        assert_eq!(dup_fact.entries, ["src/main.js"]);

        // Exponential value doubling across top-level declarations must hit the node budget
        // cleanly without exhausting memory.
        use std::fmt::Write as _;
        let mut blowup = String::from("function pair(x) { return [x, x]; }\nconst v0 = 'leaf';\n");
        for i in 1..=25 {
            let _ = writeln!(blowup, "const v{i} = pair(v{});", i - 1);
        }
        blowup.push_str("module.exports = { entry: v25 };\n");
        let blowup_eval = eval("webpack.config.js", &blowup);
        assert!(blowup_eval.value.is_null() || blowup_eval.value.is_object());

        // Rest, unresolved object destructuring, and array destructuring parameters must shadow
        // same-named top-level variables rather than leaking outer values.
        let rest_shadow_src = r#"
            const configs = { entry: './src/wrong.js' };
            function wrap(...configs) { return configs; }
            module.exports = wrap({ entry: './src/right.js' });
        "#;
        let rest_eval = eval("webpack.config.js", rest_shadow_src);
        let rest_fact = extract_webpack_config("webpack", &rest_eval.value, &rest_eval.imports);
        assert_eq!(rest_fact.entries, ["src/right.js"]);

        let obj_shadow_src = r#"
            const entry = './src/wrong.js';
            function wrap({ entry }) { return { entry }; }
            module.exports = wrap(JSON.parse(raw));
        "#;
        let obj_eval = eval("webpack.config.js", obj_shadow_src);
        let obj_fact = extract_webpack_config("webpack", &obj_eval.value, &obj_eval.imports);
        assert!(obj_fact.entries.is_empty(), "{obj_fact:?}");

        let arr_shadow_src = r#"
            const cfg = { entry: './src/wrong.js' };
            function wrap([cfg]) { return cfg; }
            module.exports = wrap({ entry: './src/right.js' });
        "#;
        let arr_eval = eval("webpack.config.js", arr_shadow_src);
        let arr_fact = extract_webpack_config("webpack", &arr_eval.value, &arr_eval.imports);
        assert_eq!(arr_fact.entries, ["src/right.js"]);

        // A parameter that shadows a top-level function declaration must not dispatch to the
        // outer function when invoked inside the body.
        let fn_shadow_src = r#"
            function choose() {
                return { entry: './src/wrong.js' };
            }
            function wrap(choose) {
                return choose();
            }
            module.exports = wrap(() => ({ entry: './src/right.js' }));
        "#;
        let fn_shadow_eval = eval("webpack.config.js", fn_shadow_src);
        let fn_shadow_fact =
            extract_webpack_config("webpack", &fn_shadow_eval.value, &fn_shadow_eval.imports);
        assert_eq!(fn_shadow_fact.entries, ["src/right.js"]);
    }

    #[test]
    fn eval_js_config_bounds_string_doubling() {
        use std::fmt::Write as _;
        let mut doubling = String::from("const s0 = 'a';\n");
        for i in 1..=35 {
            let _ = writeln!(doubling, "const s{i} = s{} + s{};", i - 1, i - 1);
        }
        doubling.push_str("module.exports = { entry: s35 };\n");
        let res = eval("webpack.config.js", &doubling);
        assert!(res.value.get("entry").is_none() || res.value["entry"].is_null());
    }

    #[test]
    fn eval_js_config_bounds_postfix_recursion() {
        let mut non_null = String::from("const x = a");
        for _ in 0..2_000 {
            non_null.push('!');
        }
        non_null.push(';');
        let _ = eval("vite.config.ts", &non_null);

        let mut calls = String::from("module.exports = f");
        for _ in 0..2_000 {
            calls.push_str("()");
        }
        calls.push(';');
        let _ = eval("webpack.config.js", &calls);
    }

    #[test]
    fn eval_js_config_bounds_local_clones() {
        let big_elem = "x".repeat(4096);
        let mut local_clone_src = format!("const big = [\"{big_elem}\", \"{big_elem}\"];\n");
        local_clone_src.push_str("function f(x) { return [\n");
        for _ in 0..1000 {
            local_clone_src.push_str("  () => { const a = 1; return a; },\n");
        }
        local_clone_src.push_str("]; }\nmodule.exports = f(big);\n");
        let _ = eval("webpack.config.js", &local_clone_src);
    }

    #[test]
    fn extract_eslint_config_bounds_repeated_plugin_prefix() {
        let nested_plugin = format!("{}foo", "plugin:".repeat(10_000));
        let eslint_val = serde_json::json!({ "extends": nested_plugin });
        let es_fact = extract_eslint_config(&eslint_val, &[]);
        assert!(es_fact.packages.is_empty(), "{es_fact:?}");
    }

    #[test]
    fn eval_js_config_handles_export_decl_promise_resolve_provide_provenance_and_shadowing() {
        // `export const` and `export function` (`Statement::ExportDeclaration`).
        let exp_src = r#"
            export const config = { build: { lib: { entry: './src/index.ts' } } };
            export function makeEntry() { return './src/fn.ts'; }
            export default { ...config, extra: makeEntry() };
        "#;
        let exp_eval = eval("vite.config.ts", exp_src);
        let exp_fact = extract_vite_config(&exp_eval.value, &exp_eval.imports);
        assert_eq!(exp_fact.entries, ["src/index.ts"]);
        assert_eq!(exp_eval.value["extra"], "./src/fn.ts");

        // `Promise.resolve({...})` must not be eaten by `path.resolve`.
        let prom_src = r#"
            module.exports = Promise.resolve({
                entry: './src/main.ts',
                module: { rules: [{ loader: 'ts-loader' }] },
            });
        "#;
        let prom_eval = eval("webpack.config.js", prom_src);
        let prom_fact = extract_webpack_config("webpack", &prom_eval.value, &prom_eval.imports);
        assert_eq!(prom_fact.entries, ["src/main.ts"]);
        assert_eq!(prom_fact.packages, ["ts-loader"]);

        // `ProvidePlugin` provenance must not collide with unrelated `path.resolve(__dirname, 'react')`.
        let prov_src = r#"
            const path = require('node:path');
            const webpack = require('webpack');
            module.exports = {
                resolve: { alias: { react: path.resolve(__dirname, 'react') } },
                plugins: [new webpack.ProvidePlugin({ React: 'react' })],
            };
        "#;
        let prov_eval = eval("webpack.config.js", prov_src);
        let prov_fact = extract_webpack_config("webpack", &prov_eval.value, &prov_eval.imports);
        assert!(prov_fact.entries.is_empty(), "{prov_fact:?}");
        assert!(
            prov_fact.packages.contains(&"react".to_string()),
            "{prov_fact:?}"
        );

        // Dynamic local variable shadows same-named top-level binding.
        let dyn_shadow_src = r#"
            const entry = './src/wrong.js';
            function makeConfig() {
                const entry = getDynamicEntry();
                return { entry };
            }
            module.exports = makeConfig();
        "#;
        let dyn_eval = eval("webpack.config.js", dyn_shadow_src);
        let dyn_fact = extract_webpack_config("webpack", &dyn_eval.value, &dyn_eval.imports);
        assert!(dyn_fact.entries.is_empty(), "{dyn_fact:?}");

        // Wrangler TOML multiline strings, spaced headers, and `#` inside quoted env names.
        let toml = r#"
            main = """src/root.ts"""
            [vars]
            desc = """
            [env.fake]
            main = "src/fake.ts"
            """
            main = "src/var-not-entry.ts"
            [ env . "prod#1" ] # trailing comment
            main = "src/prod.ts"
        "#;
        let wrangler_fact = extract_wrangler_toml(toml);
        assert_eq!(wrangler_fact.entries, ["src/prod.ts", "src/root.ts"]);
    }

    #[test]
    fn extracts_new_export_forms_branches_and_tool_config_fields() {
        let alloc = Allocator::default();
        let eval = |name: &str, src: &str| eval_js_config(Path::new(name), src, &alloc);

        // Chained `exports = module.exports = ...`, arrow factory, and conditional reporter branches.
        let pw_src = r#"
            const makeConfig = (dir) => ({
                testDir: dir,
                expect: { toHaveScreenshot: { stylePath: './e2e/snap.css' } },
                reporter: process.env.CI ? [['github'], ['playwright-slack-reporter']] : 'playwright-custom-reporter',
            });
            exports = module.exports = makeConfig('./e2e');
        "#;
        let pw_eval = eval("playwright.config.js", pw_src);
        let pw_fact = extract_playwright_config(&pw_eval.value, &pw_eval.imports);
        assert!(
            pw_fact.entries.iter().any(|e| e == "e2e/snap.css"),
            "{pw_fact:?}"
        );
        assert!(
            pw_fact
                .packages
                .contains(&"playwright-slack-reporter".to_string())
                && pw_fact
                    .packages
                    .contains(&"playwright-custom-reporter".to_string()),
            "{pw_fact:?}"
        );

        // Jest transformer options (`babel-jest`, `@swc/jest`, `ts-jest`).
        let jest_val: Value = serde_json::json!({
            "transform": {
                "^.+\\.jsx$": ["babel-jest", { "presets": ["@babel/preset-react"] }],
                "^.+\\.mjs$": ["@swc/jest", { "jsc": { "externalHelpers": true, "experimental": { "plugins": [["swc-plugin-foo", {}]] } } }],
                "^.+\\.tsx?$": ["ts-jest", { "astTransformers": { "before": [{ "path": "<rootDir>/tools/ast.js" }] } }]
            }
        });
        let jest_fact = extract_jest_config(&jest_val, &[]);
        for pkg in [
            "babel-jest",
            "@babel/preset-react",
            "@swc/jest",
            "@swc/helpers",
            "swc-plugin-foo",
            "ts-jest",
        ] {
            assert!(
                jest_fact.packages.contains(&pkg.to_string()),
                "missing {pkg} in {jest_fact:?}"
            );
        }
        assert!(
            jest_fact.entries.contains(&"tools/ast.js".to_string()),
            "{jest_fact:?}"
        );

        // Vitest `browser.instances`, Storybook bare directory, Next.js `serverComponentsExternalPackages` & `createNextIntlPlugin`.
        let vitest_val: Value = serde_json::json!({
            "test": { "browser": { "provider": "playwright", "instances": [{ "setupFiles": ["fake-indexeddb/auto"], "include": ["src/**/*.browser.test.ts"] }] } }
        });
        let vitest_fact = extract_vitest_config(&vitest_val, &[]);
        assert!(
            vitest_fact.packages.contains(&"fake-indexeddb".to_string()),
            "{vitest_fact:?}"
        );
        assert!(
            vitest_fact
                .entries
                .contains(&"src/**/*.browser.test.ts".to_string()),
            "{vitest_fact:?}"
        );

        let sb_val: Value = serde_json::json!({ "stories": ["../src/components"] });
        let sb_fact = extract_storybook_config(&sb_val, &[]);
        assert!(
            sb_fact
                .entries
                .iter()
                .any(|e| e.starts_with("src/components/**/*.stories.")),
            "{sb_fact:?}"
        );

        let next_src = r#"
            import createNextIntlPlugin from 'next-intl/plugin';
            const withNextIntl = createNextIntlPlugin('./src/i18n/request.ts');
            export default withNextIntl({
                experimental: { serverComponentsExternalPackages: ['sharp'] },
            });
        "#;
        let next_eval = eval("next.config.mjs", next_src);
        let next_fact = extract_next_config(&next_eval.value, &next_eval.imports);
        assert!(
            next_fact.packages.contains(&"sharp".to_string()),
            "{next_fact:?}"
        );
        assert_eq!(next_eval.extra_entries, ["src/i18n/request.ts"]);

        // tsconfig `plugins[].transform` & `ts-node`, tsdown `publint`/`attw`, esbuild entryPoints.
        let ts_val: Value = serde_json::json!({
            "compilerOptions": { "plugins": [{ "transform": "typia/lib/transform" }], "importHelpers": true },
            "ts-node": { "require": ["tsconfig-paths/register"], "transpiler": "ts-node/transpilers/swc" }
        });
        let ts_fact = extract_tsconfig(&ts_val);
        for pkg in [
            "typia",
            "tslib",
            "tsconfig-paths",
            "ts-node",
            "@swc/helpers",
        ] {
            assert!(
                ts_fact.packages.contains(&pkg.to_string()),
                "missing {pkg} in {ts_fact:?}"
            );
        }

        let tsdown_fact = extract_tsdown_config(
            &serde_json::json!({ "entry": ["src/cli.ts"], "publint": true, "attw": { "profile": "esm-only" } }),
            &[],
        );
        assert_eq!(tsdown_fact.entries, ["src/cli.ts"]);
        assert_eq!(tsdown_fact.packages, ["@arethetypeswrong/core", "publint"]);

        let esbuild_fact = extract_esbuild_config(
            &serde_json::json!({ "entryPoints": [{ "in": "src/a.ts", "out": "a" }] }),
            &[],
        );
        assert_eq!(esbuild_fact.entries, ["src/a.ts"]);

        // semantic-release preset, Angular, ng-package, Nx project.json, Astro fonts, oclif.
        let sr_fact = extract_semantic_release_config(
            &serde_json::json!({
                "preset": "conventionalcommits",
                "plugins": [["@semantic-release/commit-analyzer", { "preset": "angular" }]]
            }),
            &[],
        );
        for pkg in [
            "conventional-changelog-conventionalcommits",
            "@semantic-release/commit-analyzer",
            "conventional-changelog-angular",
        ] {
            assert!(
                sr_fact.packages.contains(&pkg.to_string()),
                "missing {pkg} in {sr_fact:?}"
            );
        }

        let ng_fact = extract_angular_json(&serde_json::json!({
            "projects": { "app": { "architect": { "build": {
                "builder": "@angular-builders/custom-webpack:browser",
                "options": {
                    "customWebpackConfig": { "path": "extra-webpack.config.js" },
                    "styles": ["node_modules/bootstrap/dist/css/bootstrap.css", "src/styles.scss"]
                }
            }}}}
        }));
        assert!(
            ng_fact
                .packages
                .contains(&"@angular-builders/custom-webpack".to_string())
        );
        assert!(ng_fact.packages.contains(&"bootstrap".to_string()));
        assert!(
            ng_fact
                .entries
                .contains(&"extra-webpack.config.js".to_string())
        );

        let ng_pkg_fact = extract_ng_package_json(
            &serde_json::json!({ "lib": { "entryFile": "src/public-api.ts" }, "assets": ["node_modules/pkg-assets/a.css"] }),
        );
        assert_eq!(ng_pkg_fact.entries, ["src/public-api.ts"]);
        assert_eq!(ng_pkg_fact.packages, ["pkg-assets"]);

        let (nx_fact, nx_cmds) = extract_nx_project_json(&serde_json::json!({
            "targets": { "build": { "executor": "nx:run-commands", "options": { "commands": ["vite build"] } } }
        }));
        assert_eq!(nx_fact.packages, ["nx"]);
        assert_eq!(nx_cmds, ["vite build"]);

        let astro_fact = extract_astro_config(
            &serde_json::json!({
                "experimental": { "fonts": [{ "name": "Inter", "options": { "remote": false } }] }
            }),
            &[],
        );
        assert_eq!(astro_fact.packages, ["@fontsource/inter"]);

        let oclif_fact = extract_oclif_config(
            &serde_json::json!({ "plugins": ["@oclif/plugin-help"], "commands": "./dist/commands" }),
        );
        assert_eq!(oclif_fact.packages, ["@oclif/plugin-help"]);
        assert!(!oclif_fact.entries.is_empty());

        // Conditional scalar alternatives and transformer tuples in Jest/Vitest preserve both branches.
        let cond_jest = eval(
            "jest.config.js",
            r#"
            module.exports = {
                resolver: process.env.CI ? "./tools/resolve-ci.ts" : "./tools/resolve-dev.ts",
                testEnvironment: process.env.BROWSER ? "jsdom" : "./tools/custom-env.ts",
                reporters: [
                    process.env.CI ? ["jest-junit", {}] : ["jest-sonar", {}],
                ],
                transform: {
                    "^.+\\.tsx?$": process.env.SWC ? "@swc/jest" : "ts-jest",
                    ".*": process.env.CI
                        ? ["./tools/a.cjs", { plugins: ["babel-plugin-a"] }]
                        : ["./tools/b.cjs", {}],
                },
            };
            "#,
        );
        let cond_jest_fact = extract_jest_config(&cond_jest.value, &cond_jest.imports);
        for entry in [
            "tools/resolve-ci.ts",
            "tools/resolve-dev.ts",
            "tools/custom-env.ts",
            "tools/a.cjs",
            "tools/b.cjs",
        ] {
            assert!(
                cond_jest_fact.entries.contains(&entry.to_string()),
                "missing conditional entry {entry} in {cond_jest_fact:?}"
            );
        }
        for pkg in [
            "jest-environment-jsdom",
            "jest-junit",
            "jest-sonar",
            "@swc/jest",
            "ts-jest",
        ] {
            assert!(
                cond_jest_fact.packages.contains(&pkg.to_string()),
                "missing conditional pkg {pkg} in {cond_jest_fact:?}"
            );
        }
    }
}
