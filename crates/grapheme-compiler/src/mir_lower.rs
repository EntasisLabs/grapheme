use grapheme_artifact::mir::{MirCompareOp, MirOwnershipMode};
use grapheme_artifact::{
    MirBlock, MirErrorDef, MirErrorField, MirFunction, MirFunctionKind, MirInst, MirIntentConfig,
    MirLifecycle, MirLoopConfig, MirLoopMergeMode, MirLoopUntil, MirMatchCase, MirMatchTarget,
    MirParam, MirProgram, MirRetryConfig, MirSpan, MirStore, MirStoreField, MirStoreFieldKind,
    MirTerminator, MirTimeoutConfig,
};
use serde_json::Value as JsonValue;
use std::collections::{HashMap, HashSet};

use crate::ast::{Cond, SExpr, Stmt, TypeRef};
use crate::hir::{HirExecutable, HirExecutableKind, HirParam, HirProgram};

pub fn lower_from_hir(hir: &HirProgram) -> MirProgram {
    let functions = hir
        .executable_defs
        .iter()
        .map(|def| {
            let mut instructions = Vec::new();

            if !def.statements.is_empty() && def.pipelines.is_empty() {
                lower_statements_to_mir(def, &mut instructions);
            } else {
                for pipeline in &def.pipelines {
                    for step in &pipeline.steps {
                        if let Some(branch_inst) = lower_flow_branch(step, def.recursive_max_depth)
                        {
                            instructions.push(branch_inst);
                            continue;
                        }

                        if let Some(match_inst) = lower_flow_match(step, def.recursive_max_depth) {
                            instructions.push(match_inst);
                            continue;
                        }

                        if let Some(using_inst) = lower_using_step(step) {
                            instructions.push(using_inst);
                            continue;
                        }

                        instructions.push(MirInst::Call {
                            module: step.module.clone(),
                            op: step.op.clone(),
                            capability: step.capability.clone(),
                            arg_count: step.arg_count as u16,
                            args: step.args.clone(),
                            stores_state: true,
                        });
                    }
                }
            }

            let block = MirBlock {
                id: 0,
                instructions,
                terminator: MirTerminator::ReturnState,
            };

            MirFunction {
                name: def.name.clone(),
                kind: lower_kind(&def.kind),
                params: lower_params(&def.params),
                retry_config: lower_retry_config(def.retry_args.as_ref()),
                timeout_config: lower_timeout_config(def.timeout_args.as_ref()),
                intent_config: lower_intent_config(def.intent_args.as_ref()),
                loop_config: lower_loop_config(def.loop_args.as_ref()),
                blocks: vec![block],
                store: def.store.clone(),
                from_states: Default::default(),
                span: def.span.map(|pos| MirSpan {
                    line: pos.line,
                    column: pos.column,
                }),
                throws: def.throws.iter().map(type_ref_label).collect(),
                return_on: def.return_on.clone(),
            }
        })
        .collect();

    let mut program = MirProgram {
        functions,
        capabilities: hir.capabilities.clone(),
        stores: hir.stores.iter().map(|s| lower_store(hir, s)).collect(),
        views: hir.views.clone(),
        ui_glyphs: hir.ui_glyphs.clone(),
        consts: hir.consts.clone(),
        themes: hir.themes.clone(),
        named_styles: hir.named_styles.clone(),
        errors: hir
            .error_defs
            .iter()
            .map(|error| MirErrorDef {
                name: error.name.clone(),
                fields: error
                    .fields
                    .iter()
                    .map(|field| MirErrorField {
                        name: field.name.clone(),
                        type_name: type_ref_label(&field.type_ref),
                    })
                    .collect(),
            })
            .collect(),
    };
    crate::edges::infer_from_states(&mut program, &hir.enum_defs);
    program
}

fn lower_store(hir: &HirProgram, store: &crate::hir::HirStore) -> MirStore {
    use crate::ast::StoreFieldKind;
    MirStore {
        name: store.name.clone(),
        fields: store
            .fields
            .iter()
            .map(|f| MirStoreField {
                name: f.name.clone(),
                kind: match f.kind {
                    StoreFieldKind::Plain => MirStoreFieldKind::Plain,
                    StoreFieldKind::Const => MirStoreFieldKind::Const,
                    StoreFieldKind::Transient => MirStoreFieldKind::Transient,
                    StoreFieldKind::Derive => MirStoreFieldKind::Derive,
                },
                type_name: type_ref_label(&f.type_ref),
                value: f.value.clone(),
                lifecycle: f.lifecycle.as_ref().and_then(|name| {
                    let machine = hir.state_machines.iter().find(|m| &m.name == name)?;
                    Some(MirLifecycle {
                        machine: name.clone(),
                        transitions: machine
                            .transitions
                            .iter()
                            .map(|t| (t.from.clone(), t.to.clone()))
                            .collect(),
                        terminals: machine.terminals.clone(),
                    })
                }),
            })
            .collect(),
    }
}

fn lower_loop_config(loop_args: Option<&JsonValue>) -> Option<MirLoopConfig> {
    let args = loop_args?.as_object()?;
    let max = args
        .get("max")
        .and_then(|value| value.as_u64())
        .map(|value| value as u32);
    let each = args.get("each").and_then(loop_each_selector_value);

    let until = args.get("until").and_then(|value| {
        let object = value.as_object()?;
        let field = object.get("field")?.as_str()?.to_string();
        let eq = object.get("eq")?.clone();

        Some(MirLoopUntil { field, eq })
    });

    Some(MirLoopConfig {
        max,
        each,
        until,
        merge: lower_loop_merge_mode(args.get("merge")),
    })
}

fn loop_each_selector_value(value: &JsonValue) -> Option<String> {
    if let Some(selector) = value.as_str() {
        return Some(selector.to_string());
    }

    value
        .as_object()
        .and_then(|obj| obj.get("$var"))
        .and_then(|v| v.as_str())
        .map(|v| format!("${v}"))
}

fn lower_retry_config(retry_args: Option<&JsonValue>) -> Option<MirRetryConfig> {
    let args = retry_args?.as_object()?;
    let max = args.get("max")?.as_u64()? as u32;
    let on_fail = branch_target_from_value(args.get("on_fail")?)?;
    let backoff_ms = args
        .get("backoff_ms")
        .and_then(|value| value.as_u64())
        .map(|value| value as u32);

    Some(MirRetryConfig {
        max,
        backoff_ms,
        on_fail,
    })
}

fn lower_timeout_config(timeout_args: Option<&JsonValue>) -> Option<MirTimeoutConfig> {
    let args = timeout_args?.as_object()?;
    let ms = args.get("ms")?.as_u64()? as u32;
    let on_timeout = branch_target_from_value(args.get("on_timeout")?)?;

    Some(MirTimeoutConfig { ms, on_timeout })
}

fn lower_intent_config(intent_args: Option<&JsonValue>) -> Option<MirIntentConfig> {
    let args = intent_args?.as_object()?;

    let goal = args
        .get("goal")
        .and_then(|v| v.as_str())
        .map(|v| v.to_string());

    let risk = args.get("risk").and_then(intent_value_as_string);

    if goal.is_none() && risk.is_none() {
        return None;
    }

    Some(MirIntentConfig { goal, risk })
}

fn intent_value_as_string(value: &JsonValue) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_string());
    }

    value
        .as_object()
        .and_then(|obj| obj.get("$symbol"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn lower_loop_merge_mode(value: Option<&JsonValue>) -> MirLoopMergeMode {
    match value.and_then(|v| v.as_str()) {
        Some("append") => MirLoopMergeMode::Append,
        Some("reduce") => MirLoopMergeMode::Reduce,
        Some("none") => MirLoopMergeMode::None,
        _ => MirLoopMergeMode::Replace,
    }
}

fn lower_flow_branch(
    step: &crate::hir::HirStep,
    recursive_max_depth: Option<u32>,
) -> Option<MirInst> {
    let module = step.module.as_deref()?;
    if !module.eq_ignore_ascii_case("flow") || step.op != "branch" {
        return None;
    }

    let args = step.args.as_object()?;
    let when = args.get("when")?.as_object()?;
    let (field, cmp, value) = lower_flow_branch_when(when)?;
    let then_target = branch_target_from_value(args.get("then")?)?;
    let else_target = args.get("else").and_then(branch_target_from_value);

    let max_depth = args
        .get("max_depth")
        .and_then(|v| v.as_i64())
        .and_then(|v| if v >= 1 { Some(v as u32) } else { None })
        .or(recursive_max_depth);

    Some(MirInst::BranchCall {
        field,
        cmp,
        value,
        then_target,
        else_target,
        max_depth,
    })
}

fn lower_flow_match(
    step: &crate::hir::HirStep,
    recursive_max_depth: Option<u32>,
) -> Option<MirInst> {
    let module = step.module.as_deref()?;
    if !module.eq_ignore_ascii_case("flow") || step.op != "match" {
        return None;
    }

    let args = step.args.as_object()?;
    let field = args.get("field")?.as_str()?.to_string();
    let cases = args
        .get("cases")?
        .as_array()?
        .iter()
        .map(lower_match_case)
        .collect::<Option<Vec<_>>>()?;
    let default_target = lower_match_target(args.get("default")?)?;

    let max_depth = args
        .get("max_depth")
        .and_then(|v| v.as_i64())
        .and_then(|v| if v >= 1 { Some(v as u32) } else { None })
        .or(recursive_max_depth);

    Some(MirInst::MatchCall {
        field,
        cases,
        default_target,
        max_depth,
    })
}

fn lower_match_case(value: &JsonValue) -> Option<MirMatchCase> {
    let object = value.as_object()?;
    let eq = normalize_compare_value(object.get("eq")?);
    let then_target = lower_match_target(object.get("then")?)?;
    Some(MirMatchCase { eq, then_target })
}

fn lower_match_target(value: &JsonValue) -> Option<MirMatchTarget> {
    if let Some(target) = branch_target_from_value(value) {
        return Some(MirMatchTarget::Target(target));
    }

    let object = value.as_object()?;
    let nested = object.get("$match")?.as_object()?;
    let field = nested.get("field")?.as_str()?.to_string();
    let cases = nested
        .get("cases")?
        .as_array()?
        .iter()
        .map(lower_match_case)
        .collect::<Option<Vec<_>>>()?;
    let default_target = Box::new(lower_match_target(nested.get("default")?)?);

    Some(MirMatchTarget::Nested {
        field,
        cases,
        default_target,
    })
}

fn lower_flow_branch_when(
    when: &serde_json::Map<String, JsonValue>,
) -> Option<(String, MirCompareOp, JsonValue)> {
    let field = when.get("field")?.as_str()?.to_string();

    if let Some(value) = when.get("eq") {
        return Some((field, MirCompareOp::Eq, normalize_compare_value(value)));
    }
    if let Some(value) = when.get("gt") {
        return Some((field, MirCompareOp::Gt, normalize_compare_value(value)));
    }
    if let Some(value) = when.get("gte") {
        return Some((field, MirCompareOp::Gte, normalize_compare_value(value)));
    }
    if let Some(value) = when.get("lt") {
        return Some((field, MirCompareOp::Lt, normalize_compare_value(value)));
    }
    if let Some(value) = when.get("lte") {
        return Some((field, MirCompareOp::Lte, normalize_compare_value(value)));
    }

    None
}

fn normalize_compare_value(value: &JsonValue) -> JsonValue {
    if let Some(symbol) = value
        .as_object()
        .and_then(|obj| obj.get("$symbol"))
        .and_then(|v| v.as_str())
    {
        return JsonValue::String(symbol.to_string());
    }

    value.clone()
}

fn branch_target_from_value(value: &JsonValue) -> Option<String> {
    if let Some(target) = value.as_str() {
        return Some(target.to_string());
    }

    let object = value.as_object()?;
    let symbol = object.get("$symbol")?.as_str()?;
    if symbol == "return" {
        return Some("$return".to_string());
    }

    Some(symbol.to_string())
}

fn lower_using_step(step: &crate::hir::HirStep) -> Option<MirInst> {
    let module = step.module.as_deref()?;
    if !module.eq_ignore_ascii_case("runtime") {
        return None;
    }

    let args = step.args.as_object()?;
    match step.op.as_str() {
        "using_enter" => {
            let scope_id = args.get("scope_id")?.as_u64()? as u32;
            let activations = args
                .get("activations")?
                .as_array()?
                .iter()
                .filter_map(|value| {
                    let object = value.as_object()?;
                    Some(grapheme_artifact::mir::MirTagActivation {
                        tag: object.get("tag")?.as_str()?.to_string(),
                        handle: object
                            .get("handle")
                            .and_then(|v| v.as_str())
                            .map(|v| v.to_string()),
                        mutability: object
                            .get("mutability")
                            .and_then(|v| v.as_str())
                            .map(|v| v.to_string()),
                        fields: object
                            .get("fields")
                            .cloned()
                            .unwrap_or(JsonValue::Object(Default::default())),
                    })
                })
                .collect::<Vec<_>>();
            Some(MirInst::UsingEnter {
                scope_id,
                activations,
            })
        }
        "using_exit" => {
            let scope_id = args.get("scope_id")?.as_u64()? as u32;
            Some(MirInst::UsingExit { scope_id })
        }
        _ => None,
    }
}

fn lower_kind(kind: &HirExecutableKind) -> MirFunctionKind {
    match kind {
        HirExecutableKind::Query => MirFunctionKind::Query,
        HirExecutableKind::Mutation => MirFunctionKind::Mutation,
        HirExecutableKind::Task => MirFunctionKind::Task,
        HirExecutableKind::Subscription => MirFunctionKind::Subscription,
        HirExecutableKind::Fragment => MirFunctionKind::Fragment,
    }
}

fn lower_params(params: &[HirParam]) -> Vec<MirParam> {
    params
        .iter()
        .map(|param| MirParam {
            name: param.name.clone(),
            type_name: Some(type_ref_label(&param.type_ref)),
            default: param.default.clone(),
            required: param.required,
            is_mut: param.is_mut,
            is_ref: matches!(param.type_ref, TypeRef::Ref(_)),
        })
        .collect()
}

fn type_ref_label(type_ref: &TypeRef) -> String {
    crate::types::type_ref_label(type_ref)
}

// ── Statement-Body Ownership MIR Lowering (RFC-0009 §5) ───────

struct StmtMirLowerer<'a> {
    out: &'a mut Vec<MirInst>,
    next_slot: u32,
    /// Binding name -> slot id.
    slots: HashMap<String, u32>,
    /// Currently live (owned, initialized, not moved/dropped) slots.
    live_owned: HashSet<u32>,
    /// Currently active borrow slots (`borrow_slot -> target_slot`).
    active_borrows: HashMap<u32, u32>,
    /// Lexical scopes of `(binding_name, slot, is_borrow)`.
    scopes: Vec<Vec<(String, u32, bool)>>,
}

impl<'a> StmtMirLowerer<'a> {
    fn new(def: &HirExecutable, out: &'a mut Vec<MirInst>) -> Self {
        let mut slots = HashMap::new();
        let mut live_owned = HashSet::new();
        let mut next_slot = 0u32;
        for param in &def.params {
            let slot = next_slot;
            next_slot += 1;
            slots.insert(param.name.clone(), slot);
            if !matches!(param.type_ref, TypeRef::Ref(_)) {
                live_owned.insert(slot);
            }
        }
        Self {
            out,
            next_slot,
            slots,
            live_owned,
            active_borrows: HashMap::new(),
            scopes: vec![Vec::new()],
        }
    }

    fn alloc_slot(&mut self) -> u32 {
        let s = self.next_slot;
        self.next_slot += 1;
        s
    }

    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        let Some(entries) = self.scopes.pop() else {
            return;
        };
        // Release active borrows first (LIFO), then drop live owned locals (LIFO).
        for (name, slot, is_borrow) in entries.iter().rev() {
            if *is_borrow && self.active_borrows.remove(slot).is_some() {
                self.out.push(MirInst::ReleaseBorrow { slot: *slot });
            }
            if !*is_borrow && self.live_owned.remove(slot) {
                self.release_borrows_targeting(*slot);
                self.out.push(MirInst::Drop { slot: *slot });
            }
            if self.slots.get(name) == Some(slot) {
                self.slots.remove(name);
            }
        }
    }

    fn release_borrows_targeting(&mut self, target_slot: u32) {
        let mut to_release: Vec<u32> = self
            .active_borrows
            .iter()
            .filter(|(_, src)| **src == target_slot)
            .map(|(borrow_slot, _)| *borrow_slot)
            .collect();
        to_release.sort_unstable_by(|a, b| b.cmp(a));
        for borrow_slot in to_release {
            self.active_borrows.remove(&borrow_slot);
            self.out.push(MirInst::ReleaseBorrow { slot: borrow_slot });
        }
    }

    fn lower_stmts(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            self.lower_stmt(stmt);
        }
    }

    fn lower_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let { name, expr, .. } => {
                let dst = self.alloc_slot();
                let is_borrow = self.lower_bind_expr(dst, expr);
                self.slots.insert(name.clone(), dst);
                if let Some(scope) = self.scopes.last_mut() {
                    scope.push((name.clone(), dst, is_borrow));
                }
            }
            Stmt::LetTuple { names, expr, .. } => {
                self.lower_expr_effects(expr);
                for name in names {
                    if name != "_" {
                        let dst = self.alloc_slot();
                        self.out.push(MirInst::SlotInit { slot: dst });
                        self.live_owned.insert(dst);
                        self.slots.insert(name.clone(), dst);
                        if let Some(scope) = self.scopes.last_mut() {
                            scope.push((name.clone(), dst, false));
                        }
                    }
                }
            }
            Stmt::Assign {
                target,
                fields,
                expr,
                ..
            } => {
                if fields.is_empty()
                    && let Some(&target_slot) = self.slots.get(target)
                {
                    // Release any borrows on the overwritten target and drop its prior value.
                    self.release_borrows_targeting(target_slot);
                    if self.live_owned.remove(&target_slot) {
                        self.out.push(MirInst::Drop { slot: target_slot });
                    }
                    self.lower_bind_expr(target_slot, expr);
                } else {
                    self.lower_expr_effects(expr);
                }
            }
            Stmt::While { cond, body, .. } => {
                self.lower_expr_effects(cond);
                self.push_scope();
                self.lower_stmts(body);
                self.pop_scope();
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                match cond {
                    Cond::Expr(e) | Cond::Is { expr: e, .. } | Cond::IsNone { expr: e } => {
                        self.lower_expr_effects(e);
                    }
                }
                self.push_scope();
                self.lower_stmts(then_body);
                self.pop_scope();
                if let Some(eb) = else_body {
                    self.push_scope();
                    self.lower_stmts(eb);
                    self.pop_scope();
                }
            }
            Stmt::Match {
                scrutinee, arms, ..
            } => {
                self.lower_expr_effects(scrutinee);
                for arm in arms {
                    self.push_scope();
                    if let Some(e) = &arm.expr {
                        self.lower_expr_effects(e);
                    }
                    if let Some(b) = &arm.block {
                        self.lower_stmts(b);
                    }
                    self.pop_scope();
                }
            }
            Stmt::Return { expr, .. } => {
                if let Some(e) = expr {
                    self.lower_expr_effects(e);
                }
            }
            Stmt::Fail { fields, .. } => {
                for (_, e) in fields {
                    self.lower_expr_effects(e);
                }
            }
            Stmt::Assert { cond, .. } => self.lower_expr_effects(cond),
            Stmt::Expr { expr, .. } => self.lower_expr_effects(expr),
        }
    }

    /// Lower an expression bound directly to `dst`. Returns `true` if `dst` is a borrow slot.
    fn lower_bind_expr(&mut self, dst: u32, expr: &SExpr) -> bool {
        match expr {
            SExpr::Move(inner) => {
                if let SExpr::Name(src_name) = inner.as_ref()
                    && let Some(&src_slot) = self.slots.get(src_name)
                    && self.live_owned.contains(&src_slot)
                {
                    self.release_borrows_targeting(src_slot);
                    self.live_owned.remove(&src_slot);
                    self.out.push(MirInst::Move { dst, src: src_slot });
                    self.live_owned.insert(dst);
                    return false;
                }
                self.out.push(MirInst::SlotInit { slot: dst });
                self.live_owned.insert(dst);
                false
            }
            SExpr::Ref(inner) => {
                if let Some(place) = crate::ownership::extract_place(inner)
                    && let Some(&src_slot) = self.slots.get(&place.root)
                    && (self.live_owned.contains(&src_slot)
                        || self.active_borrows.contains_key(&src_slot))
                {
                    self.out.push(MirInst::Borrow {
                        dst,
                        src: src_slot,
                        mode: MirOwnershipMode::Read,
                        path: place.fields,
                    });
                    self.active_borrows.insert(dst, src_slot);
                    return true;
                }
                self.lower_expr_effects(inner);
                self.out.push(MirInst::SlotInit { slot: dst });
                self.live_owned.insert(dst);
                false
            }
            SExpr::Name(src_name) => {
                if let Some(&src_slot) = self.slots.get(src_name)
                    && self.live_owned.contains(&src_slot)
                {
                    self.out.push(MirInst::Copy { dst, src: src_slot });
                    self.live_owned.insert(dst);
                    return false;
                }
                self.out.push(MirInst::SlotInit { slot: dst });
                self.live_owned.insert(dst);
                false
            }
            _ => {
                self.lower_expr_effects(expr);
                self.out.push(MirInst::SlotInit { slot: dst });
                self.live_owned.insert(dst);
                false
            }
        }
    }

    fn lower_expr_effects(&mut self, expr: &SExpr) {
        match expr {
            SExpr::Value(_) | SExpr::Name(_) => {}
            SExpr::Move(inner) => {
                if let SExpr::Name(src_name) = inner.as_ref()
                    && let Some(&src_slot) = self.slots.get(src_name)
                    && self.live_owned.contains(&src_slot)
                {
                    self.release_borrows_targeting(src_slot);
                    let tmp = self.alloc_slot();
                    self.live_owned.remove(&src_slot);
                    self.out.push(MirInst::Move {
                        dst: tmp,
                        src: src_slot,
                    });
                    self.out.push(MirInst::Drop { slot: tmp });
                }
            }
            SExpr::Ref(inner) => {
                if let Some(place) = crate::ownership::extract_place(inner)
                    && let Some(&src_slot) = self.slots.get(&place.root)
                    && (self.live_owned.contains(&src_slot)
                        || self.active_borrows.contains_key(&src_slot))
                {
                    let tmp = self.alloc_slot();
                    self.out.push(MirInst::Borrow {
                        dst: tmp,
                        src: src_slot,
                        mode: MirOwnershipMode::Read,
                        path: place.fields,
                    });
                    self.out.push(MirInst::ReleaseBorrow { slot: tmp });
                } else {
                    self.lower_expr_effects(inner);
                }
            }
            SExpr::MutArg(inner) => {
                if let Some(place) = crate::ownership::extract_place(inner)
                    && let Some(&src_slot) = self.slots.get(&place.root)
                    && self.live_owned.contains(&src_slot)
                {
                    self.release_borrows_targeting(src_slot);
                    let tmp = self.alloc_slot();
                    self.out.push(MirInst::Borrow {
                        dst: tmp,
                        src: src_slot,
                        mode: MirOwnershipMode::Mut,
                        path: place.fields,
                    });
                    self.out.push(MirInst::ReleaseBorrow { slot: tmp });
                } else {
                    self.lower_expr_effects(inner);
                }
            }
            SExpr::Call { args, .. } => {
                // Emit all call-site Mut borrows together so aliasing is visible in MIR,
                // then release them immediately after the call.
                let mut mut_borrows = Vec::new();
                for (_, arg) in args {
                    if let SExpr::MutArg(inner) = arg
                        && let Some(place) = crate::ownership::extract_place(inner)
                        && let Some(&src_slot) = self.slots.get(&place.root)
                        && self.live_owned.contains(&src_slot)
                    {
                        self.release_borrows_targeting(src_slot);
                        let tmp = self.alloc_slot();
                        self.out.push(MirInst::Borrow {
                            dst: tmp,
                            src: src_slot,
                            mode: MirOwnershipMode::Mut,
                            path: place.fields,
                        });
                        mut_borrows.push(tmp);
                    } else {
                        self.lower_expr_effects(arg);
                    }
                }
                for tmp in mut_borrows.into_iter().rev() {
                    self.out.push(MirInst::ReleaseBorrow { slot: tmp });
                }
            }
            SExpr::Field { base, .. }
            | SExpr::TupleIndex { tuple: base, .. }
            | SExpr::Question(base)
            | SExpr::Unary(_, base) => self.lower_expr_effects(base),
            SExpr::Binary(_, l, r) => {
                self.lower_expr_effects(l);
                self.lower_expr_effects(r);
            }
            SExpr::Struct { fields, .. } | SExpr::Object(fields) => {
                for (_, v) in fields {
                    self.lower_expr_effects(v);
                }
            }
            SExpr::VariantTuple { args, .. }
            | SExpr::Tuple(args)
            | SExpr::List(args)
            | SExpr::Set { items: args, .. } => {
                for a in args {
                    self.lower_expr_effects(a);
                }
            }
            SExpr::Map { entries, .. } => {
                for (k, v) in entries {
                    self.lower_expr_effects(k);
                    self.lower_expr_effects(v);
                }
            }
            SExpr::MethodCall { receiver, args, .. } => {
                self.lower_expr_effects(receiver);
                for (_, a) in args {
                    self.lower_expr_effects(a);
                }
            }
            SExpr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.lower_expr_effects(cond);
                self.lower_expr_effects(then_expr);
                self.lower_expr_effects(else_expr);
            }
            SExpr::Match { scrutinee, arms } => {
                self.lower_expr_effects(scrutinee);
                for arm in arms {
                    if let Some(e) = &arm.expr {
                        self.lower_expr_effects(e);
                    }
                    if let Some(b) = &arm.block {
                        self.push_scope();
                        self.lower_stmts(b);
                        self.pop_scope();
                    }
                }
            }
        }
    }
}

fn lower_statements_to_mir(def: &HirExecutable, out: &mut Vec<MirInst>) {
    let mut lowerer = StmtMirLowerer::new(def, out);
    lowerer.lower_stmts(&def.statements);
    lowerer.pop_scope();
}
