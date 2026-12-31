use grapheme_artifact::mir::{MirCompareOp, MirOwnershipMode};
use grapheme_artifact::{
    Capability, MirBlock, MirErrorDef, MirErrorField, MirFunction, MirFunctionKind, MirInst,
    MirIntentConfig, MirLifecycle, MirLoopConfig, MirLoopMergeMode, MirLoopUntil, MirMatchCase,
    MirMatchTarget, MirParam, MirProgram, MirRetryConfig, MirSpan, MirStore, MirStoreField,
    MirStoreFieldKind, MirTerminator, MirTimeoutConfig,
};
use serde_json::{Map, Value as JsonValue};
use std::collections::{HashMap, HashSet};

use crate::ast::{Cond, ForBinding, ForIterable, SExpr, Stmt, TypeRef, Value};
use crate::hir::{HirExecutable, HirExecutableKind, HirParam, HirProgram, value_to_json};

pub fn lower_from_hir(hir: &HirProgram) -> MirProgram {
    let ops: HashMap<&str, &HirExecutable> = hir
        .executable_defs
        .iter()
        .map(|d| (d.name.as_str(), d))
        .collect();
    let ref_structs: HashSet<&str> = hir
        .struct_defs
        .iter()
        .filter(|s| s.is_ref)
        .map(|s| s.name.as_str())
        .collect();
    let capability_aliases: HashSet<String> = hir
        .imports
        .iter()
        .filter(|imp| imp.path.starts_with("grapheme/"))
        .map(|imp| imp.alias.clone())
        .collect();
    let borrowed_fields: HashSet<&str> = hir
        .struct_defs
        .iter()
        .flat_map(|s| s.fields.iter())
        .filter(|f| type_ref_is_borrowed(&f.type_ref, &ref_structs))
        .map(|f| f.name.as_str())
        .collect();

    let functions = hir
        .executable_defs
        .iter()
        .map(|def| {
            let blocks = if let Some(plan) = &def.data_query {
                vec![MirBlock {
                    id: 0,
                    instructions: vec![MirInst::DataQuery {
                        plan: Box::new(plan.clone()),
                    }],
                    terminator: MirTerminator::ReturnState,
                }]
            } else if let Some(plan) = &def.data_mutation {
                vec![MirBlock {
                    id: 0,
                    instructions: vec![MirInst::DataMutation {
                        plan: Box::new(plan.clone()),
                    }],
                    terminator: MirTerminator::ReturnState,
                }]
            } else if !def.statements.is_empty() && def.pipelines.is_empty() {
                lower_statements_to_cfg_mir(
                    def,
                    &ops,
                    &ref_structs,
                    &borrowed_fields,
                    &capability_aliases,
                )
            } else {
                let mut instructions = Vec::new();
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
                vec![MirBlock {
                    id: 0,
                    instructions,
                    terminator: MirTerminator::ReturnState,
                }]
            };

            MirFunction {
                name: def.name.clone(),
                kind: lower_kind(&def.kind),
                params: lower_params(&def.params),
                retry_config: lower_retry_config(def.retry_args.as_ref()),
                timeout_config: lower_timeout_config(def.timeout_args.as_ref()),
                intent_config: lower_intent_config(def.intent_args.as_ref()),
                loop_config: lower_loop_config(def.loop_args.as_ref()),
                blocks,
                store: def.store.clone(),
                database: def.database.clone(),
                from_states: Default::default(),
                span: def.span.map(|pos| MirSpan {
                    line: pos.line,
                    column: pos.column,
                }),
                throws: def.throws.iter().map(type_ref_label).collect(),
                return_on: def.return_on.clone(),
                body: if !def.statements.is_empty() && def.pipelines.is_empty() {
                    serde_json::to_value(&def.statements).ok()
                } else {
                    None
                },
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
        databases: hir.databases.clone(),
        extensions: hir.extensions.clone(),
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

// ── Explicit Multi-Block CFG Statement MIR Lowering (RFC-0009 Hardening) ──

fn type_ref_is_borrowed(type_ref: &TypeRef, ref_structs: &HashSet<&str>) -> bool {
    match type_ref {
        TypeRef::Ref(_) => true,
        TypeRef::Named(n) => ref_structs.contains(n.as_str()),
        TypeRef::Optional(inner) => type_ref_is_borrowed(inner, ref_structs),
        TypeRef::Tuple(elems) => elems.iter().any(|e| type_ref_is_borrowed(e, ref_structs)),
        _ => false,
    }
}

#[derive(Debug, Clone)]
struct CfgEnv {
    /// Binding name -> slot id.
    slots: HashMap<String, u32>,
    /// Currently live (or maybe-live after a branch merge) owned slots that still require Drop.
    live_owned: HashSet<u32>,
    /// Currently active borrow slots (`borrow_slot -> source slots it directly references`).
    active_borrows: HashMap<u32, Vec<u32>>,
    /// Lexical scopes of `(binding_name, slot, is_borrow)`.
    scopes: Vec<Vec<(String, u32, bool)>>,
}

struct LoopTarget {
    header_bb: u32,
    exit_bb: u32,
    outer_scope_len: usize,
    break_envs: Vec<CfgEnv>,
}

struct StmtCfgBuilder<'a> {
    def: &'a HirExecutable,
    ops: &'a HashMap<&'a str, &'a HirExecutable>,
    borrowed_fields: &'a HashSet<&'a str>,
    capability_aliases: &'a HashSet<String>,
    param_count: u32,
    next_slot: u32,
    next_block: u32,
    blocks: Vec<MirBlock>,
    current_block: u32,
    current_insts: Vec<MirInst>,
    terminated: bool,
    env: CfgEnv,
    loop_targets: Vec<LoopTarget>,
}

impl<'a> StmtCfgBuilder<'a> {
    fn new(
        def: &'a HirExecutable,
        ops: &'a HashMap<&'a str, &'a HirExecutable>,
        ref_structs: &HashSet<&str>,
        borrowed_fields: &'a HashSet<&'a str>,
        capability_aliases: &'a HashSet<String>,
    ) -> Self {
        let mut slots = HashMap::new();
        let mut live_owned = HashSet::new();
        let mut next_slot = 0u32;
        for param in &def.params {
            let slot = next_slot;
            next_slot += 1;
            slots.insert(param.name.clone(), slot);
            if !type_ref_is_borrowed(&param.type_ref, ref_structs) {
                live_owned.insert(slot);
            }
        }
        Self {
            def,
            ops,
            borrowed_fields,
            capability_aliases,
            param_count: next_slot,
            next_slot,
            next_block: 1,
            blocks: Vec::new(),
            current_block: 0,
            current_insts: Vec::new(),
            terminated: false,
            env: CfgEnv {
                slots,
                live_owned,
                active_borrows: HashMap::new(),
                scopes: vec![Vec::new()],
            },
            loop_targets: Vec::new(),
        }
    }

    fn alloc_slot(&mut self) -> u32 {
        let s = self.next_slot;
        self.next_slot += 1;
        s
    }

    fn alloc_block(&mut self) -> u32 {
        let b = self.next_block;
        self.next_block += 1;
        b
    }

    fn emit(&mut self, inst: MirInst) {
        if !self.terminated {
            self.current_insts.push(inst);
        }
    }

    fn terminate(&mut self, terminator: MirTerminator) {
        if self.terminated {
            return;
        }
        let instructions = std::mem::take(&mut self.current_insts);
        self.blocks.push(MirBlock {
            id: self.current_block,
            instructions,
            terminator,
        });
        self.terminated = true;
    }

    fn start_block(&mut self, id: u32, env: CfgEnv) {
        self.current_block = id;
        self.current_insts.clear();
        self.terminated = false;
        self.env = env;
    }

    fn push_scope(&mut self) {
        self.env.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        let Some(entries) = self.env.scopes.pop() else {
            return;
        };
        // First pass (LIFO): release all active borrows declared in this scope.
        for (_, slot, is_borrow) in entries.iter().rev() {
            if *is_borrow && self.env.active_borrows.remove(slot).is_some() {
                self.emit(MirInst::ReleaseBorrow { slot: *slot });
            }
        }
        // Second pass (LIFO): release any dependent borrows and drop owned locals declared in this scope.
        for (name, slot, is_borrow) in entries.iter().rev() {
            if !*is_borrow && self.env.live_owned.remove(slot) {
                self.release_borrows_targeting(*slot);
                self.emit(MirInst::Drop { slot: *slot });
            }
            if self.env.slots.get(name) == Some(slot) {
                self.env.slots.remove(name);
            }
        }
    }

    fn pop_scopes_to(&mut self, target_len: usize) {
        while self.env.scopes.len() > target_len {
            self.pop_scope();
        }
    }

    /// Emit deterministic LIFO cleanup across ALL active scopes for early `return` or `Unwind` (`fail` / `?`).
    /// Preserves `keep_slot` (the returned value or returned param-anchored borrow) if specified.
    fn emit_all_scopes_cleanup(&mut self, keep_slot: Option<u32>) {
        // Release all active local borrows in LIFO order except `keep_slot`.
        let mut borrow_order: Vec<u32> = Vec::new();
        for scope in self.env.scopes.iter().rev() {
            for (_, slot, is_borrow) in scope.iter().rev() {
                if *is_borrow
                    && Some(*slot) != keep_slot
                    && self.env.active_borrows.contains_key(slot)
                {
                    borrow_order.push(*slot);
                }
            }
        }
        for slot in borrow_order {
            self.env.active_borrows.remove(&slot);
            self.emit(MirInst::ReleaseBorrow { slot });
        }
        // Release any remaining anonymous active borrows (other than keep_slot).
        let mut extra_borrows: Vec<u32> = self
            .env
            .active_borrows
            .keys()
            .copied()
            .filter(|s| Some(*s) != keep_slot)
            .collect();
        extra_borrows.sort_unstable_by(|a, b| b.cmp(a));
        for slot in extra_borrows {
            self.env.active_borrows.remove(&slot);
            self.emit(MirInst::ReleaseBorrow { slot });
        }
        // Drop all live owned local slots (`>= param_count`) in LIFO order except `keep_slot`.
        let mut owned_order: Vec<u32> = Vec::new();
        for scope in self.env.scopes.iter().rev() {
            for (_, slot, is_borrow) in scope.iter().rev() {
                if !*is_borrow
                    && *slot >= self.param_count
                    && Some(*slot) != keep_slot
                    && self.env.live_owned.contains(slot)
                {
                    owned_order.push(*slot);
                }
            }
        }
        for slot in owned_order {
            self.env.live_owned.remove(&slot);
            self.emit(MirInst::Drop { slot });
        }
    }

    fn release_borrows_targeting(&mut self, target_slot: u32) {
        let mut to_release: Vec<u32> = self
            .env
            .active_borrows
            .iter()
            .filter(|(_, srcs)| srcs.contains(&target_slot))
            .map(|(borrow_slot, _)| *borrow_slot)
            .collect();
        to_release.sort_unstable_by(|a, b| b.cmp(a));
        for borrow_slot in to_release {
            self.release_borrows_targeting(borrow_slot);
            if self.env.active_borrows.remove(&borrow_slot).is_some() {
                self.emit(MirInst::ReleaseBorrow { slot: borrow_slot });
            }
        }
    }

    fn is_usable_slot(&self, slot: u32) -> bool {
        slot < self.param_count
            || self.env.live_owned.contains(&slot)
            || self.env.active_borrows.contains_key(&slot)
    }

    fn lower_stmts(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(stmt);
        }
    }

    fn lower_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let { name, expr, .. } => {
                let dst = self.alloc_slot();
                let is_borrow = self.lower_bind_expr(dst, expr);
                if self.terminated {
                    return;
                }
                self.env.slots.insert(name.clone(), dst);
                if let Some(scope) = self.env.scopes.last_mut() {
                    scope.push((name.clone(), dst, is_borrow));
                }
            }
            Stmt::LetTuple { names, expr, .. } => {
                self.lower_expr_effects(expr);
                if self.terminated {
                    return;
                }
                for name in names {
                    if name != "_" {
                        let dst = self.alloc_slot();
                        self.emit(MirInst::SlotInit { slot: dst });
                        self.env.live_owned.insert(dst);
                        self.env.slots.insert(name.clone(), dst);
                        if let Some(scope) = self.env.scopes.last_mut() {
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
                    && let Some(&target_slot) = self.env.slots.get(target)
                {
                    let val_slot = self.alloc_slot();
                    let val_is_borrow = self.lower_bind_expr(val_slot, expr);
                    if self.terminated {
                        return;
                    }
                    self.release_borrows_targeting(target_slot);
                    if self.env.active_borrows.remove(&target_slot).is_some() {
                        self.emit(MirInst::ReleaseBorrow { slot: target_slot });
                    }
                    if self.env.live_owned.remove(&target_slot) {
                        self.emit(MirInst::Drop { slot: target_slot });
                    }
                    if val_is_borrow {
                        let srcs = self
                            .env
                            .active_borrows
                            .remove(&val_slot)
                            .unwrap_or_default();
                        self.emit(MirInst::ReleaseBorrow { slot: val_slot });
                        if srcs.len() == 1 {
                            self.emit(MirInst::Borrow {
                                dst: target_slot,
                                src: srcs[0],
                                mode: MirOwnershipMode::Read,
                                path: vec![],
                            });
                            self.env.active_borrows.insert(target_slot, srcs);
                        } else if !srcs.is_empty() {
                            self.emit(MirInst::AggregateBorrow {
                                dst: target_slot,
                                sources: srcs.clone(),
                            });
                            self.env.active_borrows.insert(target_slot, srcs);
                        } else {
                            self.emit(MirInst::SlotInit { slot: target_slot });
                            self.env.live_owned.insert(target_slot);
                        }
                    } else {
                        self.env.live_owned.remove(&val_slot);
                        self.emit(MirInst::Move {
                            dst: target_slot,
                            src: val_slot,
                        });
                        self.env.live_owned.insert(target_slot);
                    }
                } else {
                    self.lower_expr_effects(expr);
                }
            }
            Stmt::While {
                cond, max, body, ..
            } => {
                if let Some(m) = max {
                    self.lower_expr_effects(m);
                    if self.terminated {
                        return;
                    }
                }
                let header_bb = self.alloc_block();
                let body_bb = self.alloc_block();
                let exit_bb = self.alloc_block();

                let pre_env = self.env.clone();
                self.terminate(MirTerminator::Goto { target: header_bb });

                // Loop header: evaluate condition and branch to body or exit.
                self.start_block(header_bb, pre_env);
                self.lower_expr_effects(cond);
                let after_cond_env = self.env.clone();
                self.terminate(MirTerminator::Branch {
                    then_block: body_bb,
                    else_block: exit_bb,
                });

                // Loop body: run in inner scope, clean up loop-local slots, jump back to header.
                self.start_block(body_bb, after_cond_env.clone());
                let outer_scope_len = self.env.scopes.len();
                self.loop_targets.push(LoopTarget {
                    header_bb,
                    exit_bb,
                    outer_scope_len,
                    break_envs: Vec::new(),
                });
                self.push_scope();
                self.lower_stmts(body);
                if !self.terminated {
                    self.pop_scope();
                    self.terminate(MirTerminator::Goto { target: header_bb });
                }
                let target = self.loop_targets.pop().unwrap();

                // Loop exit block: merge header fallthrough with any `break` paths.
                let mut exit_env = after_cond_env;
                for b_env in &target.break_envs {
                    exit_env = merge_cfg_envs(&exit_env, b_env);
                }
                self.start_block(exit_bb, exit_env);
            }
            Stmt::Loop { max, body, .. } => {
                if let Some(m) = max {
                    self.lower_expr_effects(m);
                    if self.terminated {
                        return;
                    }
                }
                let header_bb = self.alloc_block();
                let body_bb = self.alloc_block();
                let exit_bb = self.alloc_block();

                let pre_env = self.env.clone();
                self.terminate(MirTerminator::Goto { target: header_bb });

                // Header: bounded `@max(n) loop` may exit via cap; unbounded `loop` always enters body.
                self.start_block(header_bb, pre_env.clone());
                if max.is_some() {
                    self.terminate(MirTerminator::Branch {
                        then_block: body_bb,
                        else_block: exit_bb,
                    });
                } else {
                    self.terminate(MirTerminator::Goto { target: body_bb });
                }

                // Loop body
                self.start_block(body_bb, pre_env.clone());
                let outer_scope_len = self.env.scopes.len();
                self.loop_targets.push(LoopTarget {
                    header_bb,
                    exit_bb,
                    outer_scope_len,
                    break_envs: Vec::new(),
                });
                self.push_scope();
                self.lower_stmts(body);
                if !self.terminated {
                    self.pop_scope();
                    self.terminate(MirTerminator::Goto { target: header_bb });
                }
                let target = self.loop_targets.pop().unwrap();

                if max.is_some() {
                    let mut exit_env = pre_env;
                    for b_env in &target.break_envs {
                        exit_env = merge_cfg_envs(&exit_env, b_env);
                    }
                    self.start_block(exit_bb, exit_env);
                } else if let Some(first) = target.break_envs.first() {
                    let mut exit_env = first.clone();
                    for b_env in &target.break_envs[1..] {
                        exit_env = merge_cfg_envs(&exit_env, b_env);
                    }
                    self.start_block(exit_bb, exit_env);
                } else {
                    self.terminated = true;
                }
            }
            Stmt::For {
                binding,
                iterable,
                body,
                ..
            } => {
                // Dedicated outer scope holding the collection iterator borrow (if any)
                // so both normal loop exhaustion and `break` release it cleanly at `exit_bb`.
                self.push_scope();
                let iter_borrow_src: Option<u32> = match iterable {
                    ForIterable::Range { start, end, .. } => {
                        self.lower_expr_effects(start);
                        if self.terminated {
                            return;
                        }
                        self.lower_expr_effects(end);
                        if self.terminated {
                            return;
                        }
                        None
                    }
                    ForIterable::Collection(e) => {
                        self.lower_expr_effects(e);
                        if self.terminated {
                            return;
                        }
                        if let Some(place) = crate::ownership::extract_place(e)
                            && let Some(&src_slot) = self.env.slots.get(&place.root)
                        {
                            let iter_slot = self.alloc_slot();
                            self.emit(MirInst::Borrow {
                                dst: iter_slot,
                                src: src_slot,
                                mode: MirOwnershipMode::Read,
                                path: place.fields,
                            });
                            self.env.active_borrows.insert(iter_slot, vec![src_slot]);
                            if let Some(scope) = self.env.scopes.last_mut() {
                                scope.push((format!("__for_iter_{iter_slot}"), iter_slot, true));
                            }
                            Some(src_slot)
                        } else {
                            None
                        }
                    }
                };

                let header_bb = self.alloc_block();
                let body_bb = self.alloc_block();
                let exit_bb = self.alloc_block();

                let pre_header_env = self.env.clone();
                self.terminate(MirTerminator::Goto { target: header_bb });

                // Header: branch to body while elements remain, else exit.
                self.start_block(header_bb, pre_header_env.clone());
                self.terminate(MirTerminator::Branch {
                    then_block: body_bb,
                    else_block: exit_bb,
                });

                // Body block
                self.start_block(body_bb, pre_header_env.clone());
                let outer_scope_len = self.env.scopes.len();
                self.loop_targets.push(LoopTarget {
                    header_bb,
                    exit_bb,
                    outer_scope_len,
                    break_envs: Vec::new(),
                });
                self.push_scope();
                match binding {
                    ForBinding::Single(name) => {
                        if name != "_" {
                            let s = self.alloc_slot();
                            self.emit(MirInst::SlotInit { slot: s });
                            self.env.live_owned.insert(s);
                            self.env.slots.insert(name.clone(), s);
                            if let Some(scope) = self.env.scopes.last_mut() {
                                scope.push((name.clone(), s, false));
                            }
                        }
                    }
                    ForBinding::Ref(name) => {
                        if name != "_" {
                            let s = self.alloc_slot();
                            if let Some(src_slot) = iter_borrow_src {
                                self.emit(MirInst::Borrow {
                                    dst: s,
                                    src: src_slot,
                                    mode: MirOwnershipMode::Read,
                                    path: vec![],
                                });
                                self.env.active_borrows.insert(s, vec![src_slot]);
                                self.env.slots.insert(name.clone(), s);
                                if let Some(scope) = self.env.scopes.last_mut() {
                                    scope.push((name.clone(), s, true));
                                }
                            } else {
                                self.emit(MirInst::SlotInit { slot: s });
                                self.env.live_owned.insert(s);
                                self.env.slots.insert(name.clone(), s);
                                if let Some(scope) = self.env.scopes.last_mut() {
                                    scope.push((name.clone(), s, false));
                                }
                            }
                        }
                    }
                    ForBinding::Indexed { item, index } => {
                        for name in [item, index] {
                            if name != "_" {
                                let s = self.alloc_slot();
                                self.emit(MirInst::SlotInit { slot: s });
                                self.env.live_owned.insert(s);
                                self.env.slots.insert(name.clone(), s);
                                if let Some(scope) = self.env.scopes.last_mut() {
                                    scope.push((name.clone(), s, false));
                                }
                            }
                        }
                    }
                    ForBinding::Tuple(names) => {
                        for name in names {
                            if name != "_" {
                                let s = self.alloc_slot();
                                self.emit(MirInst::SlotInit { slot: s });
                                self.env.live_owned.insert(s);
                                self.env.slots.insert(name.clone(), s);
                                if let Some(scope) = self.env.scopes.last_mut() {
                                    scope.push((name.clone(), s, false));
                                }
                            }
                        }
                    }
                }
                self.lower_stmts(body);
                if !self.terminated {
                    self.pop_scope();
                    self.terminate(MirTerminator::Goto { target: header_bb });
                }
                let target = self.loop_targets.pop().unwrap();

                let mut exit_env = pre_header_env;
                for b_env in &target.break_envs {
                    exit_env = merge_cfg_envs(&exit_env, b_env);
                }
                self.start_block(exit_bb, exit_env);
                // Release the collection iterator borrow once after exiting the loop.
                self.pop_scope();
            }
            Stmt::Break { .. } => {
                if let Some((exit_bb, outer_scope_len)) = self
                    .loop_targets
                    .last()
                    .map(|t| (t.exit_bb, t.outer_scope_len))
                {
                    self.pop_scopes_to(outer_scope_len);
                    let snap = self.env.clone();
                    if let Some(target) = self.loop_targets.last_mut() {
                        target.break_envs.push(snap);
                    }
                    self.terminate(MirTerminator::Goto { target: exit_bb });
                }
            }
            Stmt::Continue { .. } => {
                if let Some((header_bb, outer_scope_len)) = self
                    .loop_targets
                    .last()
                    .map(|t| (t.header_bb, t.outer_scope_len))
                {
                    self.pop_scopes_to(outer_scope_len);
                    self.terminate(MirTerminator::Goto { target: header_bb });
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                let mut then_binding: Option<String> = None;
                match cond {
                    Cond::Expr(e) | Cond::IsNone { expr: e } => self.lower_expr_effects(e),
                    Cond::Is { expr, binding, .. } => {
                        self.lower_expr_effects(expr);
                        then_binding = Some(binding.clone());
                    }
                }
                if self.terminated {
                    return;
                }

                let then_bb = self.alloc_block();
                let else_bb = self.alloc_block();
                let merge_bb = self.alloc_block();
                let before_env = self.env.clone();

                self.terminate(MirTerminator::Branch {
                    then_block: then_bb,
                    else_block: else_bb,
                });

                // Then block
                self.start_block(then_bb, before_env.clone());
                self.push_scope();
                if let Some(binding) = then_binding {
                    let s = self.alloc_slot();
                    self.emit(MirInst::SlotInit { slot: s });
                    self.env.live_owned.insert(s);
                    self.env.slots.insert(binding.clone(), s);
                    if let Some(scope) = self.env.scopes.last_mut() {
                        scope.push((binding, s, false));
                    }
                }
                self.lower_stmts(then_body);
                let then_out = if !self.terminated {
                    self.pop_scope();
                    let out = self.env.clone();
                    self.terminate(MirTerminator::Goto { target: merge_bb });
                    Some(out)
                } else {
                    None
                };

                // Else block
                self.start_block(else_bb, before_env);
                let else_out = if let Some(eb) = else_body {
                    self.push_scope();
                    self.lower_stmts(eb);
                    if !self.terminated {
                        self.pop_scope();
                        let out = self.env.clone();
                        self.terminate(MirTerminator::Goto { target: merge_bb });
                        Some(out)
                    } else {
                        None
                    }
                } else {
                    let out = self.env.clone();
                    self.terminate(MirTerminator::Goto { target: merge_bb });
                    Some(out)
                };

                match (then_out, else_out) {
                    (Some(a), Some(b)) => {
                        self.start_block(merge_bb, merge_cfg_envs(&a, &b));
                    }
                    (Some(only), None) | (None, Some(only)) => {
                        self.start_block(merge_bb, only);
                    }
                    (None, None) => {
                        // Both branches diverged; current path is terminated.
                        self.terminated = true;
                    }
                }
            }
            Stmt::Match {
                scrutinee, arms, ..
            } => {
                self.lower_expr_effects(scrutinee);
                if self.terminated || arms.is_empty() {
                    return;
                }
                let arm_bbs: Vec<u32> = (0..arms.len()).map(|_| self.alloc_block()).collect();
                let merge_bb = self.alloc_block();
                let before_env = self.env.clone();

                self.terminate(MirTerminator::Switch {
                    targets: arm_bbs.clone(),
                });

                let mut reaching: Vec<CfgEnv> = Vec::new();
                for (arm, bb) in arms.iter().zip(arm_bbs) {
                    self.start_block(bb, before_env.clone());
                    self.push_scope();
                    if let Some(e) = &arm.expr {
                        self.lower_expr_effects(e);
                    }
                    if let Some(b) = &arm.block {
                        self.lower_stmts(b);
                    }
                    if !self.terminated {
                        self.pop_scope();
                        reaching.push(self.env.clone());
                        self.terminate(MirTerminator::Goto { target: merge_bb });
                    }
                }

                if let Some(first) = reaching.first() {
                    let mut merged = first.clone();
                    for next in &reaching[1..] {
                        merged = merge_cfg_envs(&merged, next);
                    }
                    self.start_block(merge_bb, merged);
                } else {
                    self.terminated = true;
                }
            }
            Stmt::Return { expr, .. } => {
                let ret_slot = if let Some(e) = expr {
                    let dst = self.alloc_slot();
                    let is_borrow = self.lower_bind_expr(dst, e);
                    if self.terminated {
                        return;
                    }
                    // Keep `dst` alive across cleanup only if it is a returned borrow or returned owned value.
                    if !is_borrow {
                        self.env.live_owned.insert(dst);
                    }
                    Some(dst)
                } else {
                    None
                };
                self.emit_all_scopes_cleanup(ret_slot);
                self.terminate(MirTerminator::Return { slot: ret_slot });
            }
            Stmt::Fail { fields, .. } => {
                for (_, e) in fields {
                    self.lower_expr_effects(e);
                    if self.terminated {
                        return;
                    }
                }
                self.emit_all_scopes_cleanup(None);
                self.terminate(MirTerminator::Unwind);
            }
            Stmt::Assert { cond, .. } => self.lower_expr_effects(cond),
            Stmt::Expr { expr, .. } => self.lower_expr_effects(expr),
        }
    }

    /// Lower an expression bound directly to `dst`. Returns `true` if `dst` is an active borrow slot.
    fn lower_bind_expr(&mut self, dst: u32, expr: &SExpr) -> bool {
        match expr {
            SExpr::Move(inner) => {
                if let SExpr::Name(src_name) = inner.as_ref()
                    && let Some(&src_slot) = self.env.slots.get(src_name)
                    && self.env.live_owned.contains(&src_slot)
                {
                    self.release_borrows_targeting(src_slot);
                    self.env.live_owned.remove(&src_slot);
                    self.emit(MirInst::Move { dst, src: src_slot });
                    self.env.live_owned.insert(dst);
                    return false;
                }
                self.emit(MirInst::SlotInit { slot: dst });
                self.env.live_owned.insert(dst);
                false
            }
            SExpr::Ref(inner) => {
                if let Some(place) = crate::ownership::extract_place(inner)
                    && let Some(&src_slot) = self.env.slots.get(&place.root)
                    && self.is_usable_slot(src_slot)
                {
                    self.emit(MirInst::Borrow {
                        dst,
                        src: src_slot,
                        mode: MirOwnershipMode::Read,
                        path: place.fields,
                    });
                    self.env.active_borrows.insert(dst, vec![src_slot]);
                    return true;
                }
                self.lower_expr_effects(inner);
                self.emit(MirInst::SlotInit { slot: dst });
                self.env.live_owned.insert(dst);
                false
            }
            SExpr::Name(src_name) => {
                if let Some(&src_slot) = self.env.slots.get(src_name) {
                    if self.env.active_borrows.contains_key(&src_slot)
                        || (src_slot < self.param_count
                            && self.def.params.get(src_slot as usize).is_some_and(|p| {
                                matches!(p.type_ref, TypeRef::Ref(_))
                                    || !self.env.live_owned.contains(&src_slot)
                            }))
                    {
                        self.emit(MirInst::Borrow {
                            dst,
                            src: src_slot,
                            mode: MirOwnershipMode::Read,
                            path: vec![],
                        });
                        self.env.active_borrows.insert(dst, vec![src_slot]);
                        return true;
                    }
                    if self.env.live_owned.contains(&src_slot) {
                        self.emit(MirInst::Copy { dst, src: src_slot });
                        self.env.live_owned.insert(dst);
                        return false;
                    }
                }
                self.emit(MirInst::SlotInit { slot: dst });
                self.env.live_owned.insert(dst);
                false
            }
            SExpr::Field { base, field } => {
                if self.borrowed_fields.contains(field.as_str())
                    && let Some(place) = crate::ownership::extract_place(expr)
                    && let Some(&src_slot) = self.env.slots.get(&place.root)
                    && self.is_usable_slot(src_slot)
                {
                    self.emit(MirInst::Borrow {
                        dst,
                        src: src_slot,
                        mode: MirOwnershipMode::Read,
                        path: place.fields,
                    });
                    self.env.active_borrows.insert(dst, vec![src_slot]);
                    return true;
                }
                self.lower_expr_effects(base);
                self.emit(MirInst::SlotInit { slot: dst });
                self.env.live_owned.insert(dst);
                false
            }
            SExpr::Struct { fields, .. } => {
                let mut borrow_sources = Vec::new();
                for (_, val_expr) in fields {
                    if let Some(src) = self.extract_borrow_source_slot(val_expr) {
                        if !borrow_sources.contains(&src) {
                            borrow_sources.push(src);
                        }
                    } else {
                        self.lower_expr_effects(val_expr);
                    }
                }
                if !borrow_sources.is_empty() {
                    if borrow_sources.len() == 1 {
                        self.emit(MirInst::Borrow {
                            dst,
                            src: borrow_sources[0],
                            mode: MirOwnershipMode::Read,
                            path: vec![],
                        });
                    } else {
                        self.emit(MirInst::AggregateBorrow {
                            dst,
                            sources: borrow_sources.clone(),
                        });
                    }
                    self.env.active_borrows.insert(dst, borrow_sources);
                    return true;
                }
                self.emit(MirInst::SlotInit { slot: dst });
                self.env.live_owned.insert(dst);
                false
            }
            SExpr::MethodCall {
                receiver,
                method,
                args,
            } if method == "slice_ref" => {
                for (_, a) in args {
                    self.lower_expr_effects(a);
                }
                if let Some(place) = crate::ownership::extract_place(receiver)
                    && let Some(&src_slot) = self.env.slots.get(&place.root)
                    && self.is_usable_slot(src_slot)
                {
                    self.emit(MirInst::Borrow {
                        dst,
                        src: src_slot,
                        mode: MirOwnershipMode::Read,
                        path: place.fields,
                    });
                    self.env.active_borrows.insert(dst, vec![src_slot]);
                    return true;
                }
                self.lower_expr_effects(receiver);
                self.emit(MirInst::SlotInit { slot: dst });
                self.env.live_owned.insert(dst);
                false
            }
            SExpr::Call {
                module: None,
                name,
                args,
                ..
            } => {
                let anchor_slots = self.lower_call_args_and_anchors(name, args);
                if !anchor_slots.is_empty() {
                    if anchor_slots.len() == 1 {
                        self.emit(MirInst::Borrow {
                            dst,
                            src: anchor_slots[0],
                            mode: MirOwnershipMode::Read,
                            path: vec![],
                        });
                    } else {
                        self.emit(MirInst::AggregateBorrow {
                            dst,
                            sources: anchor_slots.clone(),
                        });
                    }
                    self.env.active_borrows.insert(dst, anchor_slots);
                    return true;
                }
                self.emit(MirInst::SlotInit { slot: dst });
                self.env.live_owned.insert(dst);
                false
            }
            _ => {
                self.lower_expr_effects(expr);
                self.emit(MirInst::SlotInit { slot: dst });
                self.env.live_owned.insert(dst);
                false
            }
        }
    }

    /// Extract a borrow-source slot when an expression constructs a borrowed field (`ref x`, `slice`, `lex.source`).
    fn extract_borrow_source_slot(&mut self, expr: &SExpr) -> Option<u32> {
        match expr {
            SExpr::Ref(inner) => {
                let place = crate::ownership::extract_place(inner)?;
                let &src_slot = self.env.slots.get(&place.root)?;
                self.is_usable_slot(src_slot).then_some(src_slot)
            }
            SExpr::Name(name) => {
                let &src_slot = self.env.slots.get(name)?;
                if self.env.active_borrows.contains_key(&src_slot)
                    || (src_slot < self.param_count && !self.env.live_owned.contains(&src_slot))
                {
                    Some(src_slot)
                } else {
                    None
                }
            }
            SExpr::Field { field, .. } if self.borrowed_fields.contains(field.as_str()) => {
                let place = crate::ownership::extract_place(expr)?;
                let &src_slot = self.env.slots.get(&place.root)?;
                self.is_usable_slot(src_slot).then_some(src_slot)
            }
            SExpr::MethodCall {
                receiver,
                method,
                args,
            } if method == "slice_ref" => {
                for (_, a) in args {
                    self.lower_expr_effects(a);
                }
                let place = crate::ownership::extract_place(receiver)?;
                let &src_slot = self.env.slots.get(&place.root)?;
                self.is_usable_slot(src_slot).then_some(src_slot)
            }
            _ => None,
        }
    }

    /// Lower call arguments (emitting call-site `Mut` borrows and releasing them after the call),
    /// returning the source slots corresponding to the callee's `return_on` anchors (if any).
    fn lower_call_args_and_anchors(&mut self, name: &str, args: &[(String, SExpr)]) -> Vec<u32> {
        let callee = self.ops.get(name).copied();
        let mut mut_borrows = Vec::new();
        let mut anchor_slots = Vec::new();
        // Phase 1: evaluate non-`mut` value/read arguments first (two-phase borrow order),
        // so calls like `self.RecordError(message: self.Peek().lexeme)` complete and release
        // their temporary `ref self` borrows before activating the outer `mut self` borrow.
        for (arg_name, arg) in args {
            if matches!(arg, SExpr::MutArg(_)) {
                continue;
            }
            let is_anchor = callee.is_some_and(|c| c.return_on.contains(arg_name));
            if is_anchor {
                let unwrapped = match arg {
                    SExpr::Ref(inner) => inner.as_ref(),
                    other => other,
                };
                if let Some(place) = crate::ownership::extract_place(unwrapped)
                    && let Some(&src_slot) = self.env.slots.get(&place.root)
                    && self.is_usable_slot(src_slot)
                    && !anchor_slots.contains(&src_slot)
                {
                    anchor_slots.push(src_slot);
                }
            }
            self.lower_expr_effects(arg);
        }
        // Phase 2: activate exclusive `Mut` borrows for `mut` arguments.
        for (arg_name, arg) in args {
            let is_anchor = callee.is_some_and(|c| c.return_on.contains(arg_name));
            if let SExpr::MutArg(inner) = arg
                && let Some(place) = crate::ownership::extract_place(inner)
                && let Some(&src_slot) = self.env.slots.get(&place.root)
                && self.is_usable_slot(src_slot)
            {
                self.release_borrows_targeting(src_slot);
                let tmp = self.alloc_slot();
                self.emit(MirInst::Borrow {
                    dst: tmp,
                    src: src_slot,
                    mode: MirOwnershipMode::Mut,
                    path: place.fields,
                });
                mut_borrows.push(tmp);
                if is_anchor && !anchor_slots.contains(&src_slot) {
                    anchor_slots.push(src_slot);
                }
            }
        }
        for tmp in mut_borrows.into_iter().rev() {
            self.emit(MirInst::ReleaseBorrow { slot: tmp });
        }
        anchor_slots
    }

    fn lower_expr_effects(&mut self, expr: &SExpr) {
        if self.terminated {
            return;
        }
        match expr {
            SExpr::Value(_) | SExpr::Name(_) | SExpr::VariantUnit { .. } => {}
            SExpr::Question(inner) => {
                // Lower inner expression, then branch to an explicit Unwind cleanup block on error!
                self.lower_expr_effects(inner);
                if self.terminated {
                    return;
                }
                let ok_bb = self.alloc_block();
                let unwind_bb = self.alloc_block();
                let snapshot = self.env.clone();
                self.terminate(MirTerminator::Branch {
                    then_block: ok_bb,
                    else_block: unwind_bb,
                });
                self.start_block(unwind_bb, snapshot.clone());
                self.emit_all_scopes_cleanup(None);
                self.terminate(MirTerminator::Unwind);
                self.start_block(ok_bb, snapshot);
            }
            SExpr::Move(inner) => {
                if let SExpr::Name(src_name) = inner.as_ref()
                    && let Some(&src_slot) = self.env.slots.get(src_name)
                    && self.env.live_owned.contains(&src_slot)
                {
                    self.release_borrows_targeting(src_slot);
                    let tmp = self.alloc_slot();
                    self.env.live_owned.remove(&src_slot);
                    self.emit(MirInst::Move {
                        dst: tmp,
                        src: src_slot,
                    });
                    self.emit(MirInst::Drop { slot: tmp });
                }
            }
            SExpr::Ref(inner) => {
                if let Some(place) = crate::ownership::extract_place(inner)
                    && let Some(&src_slot) = self.env.slots.get(&place.root)
                    && self.is_usable_slot(src_slot)
                {
                    let tmp = self.alloc_slot();
                    self.emit(MirInst::Borrow {
                        dst: tmp,
                        src: src_slot,
                        mode: MirOwnershipMode::Read,
                        path: place.fields,
                    });
                    self.emit(MirInst::ReleaseBorrow { slot: tmp });
                } else {
                    self.lower_expr_effects(inner);
                }
            }
            SExpr::MutArg(inner) => {
                if let Some(place) = crate::ownership::extract_place(inner)
                    && let Some(&src_slot) = self.env.slots.get(&place.root)
                    && self.is_usable_slot(src_slot)
                {
                    self.release_borrows_targeting(src_slot);
                    let tmp = self.alloc_slot();
                    self.emit(MirInst::Borrow {
                        dst: tmp,
                        src: src_slot,
                        mode: MirOwnershipMode::Mut,
                        path: place.fields,
                    });
                    self.emit(MirInst::ReleaseBorrow { slot: tmp });
                } else {
                    self.lower_expr_effects(inner);
                }
            }
            SExpr::Call {
                module, name, args, ..
            } => {
                if module.is_none() {
                    let _ = self.lower_call_args_and_anchors(name, args);
                } else {
                    for (_, a) in args {
                        self.lower_expr_effects(a);
                    }
                    if let Some(module_name) = module.as_deref()
                        && !matches!(module_name, "char" | "bytes" | "str")
                    {
                        self.emit(MirInst::Call {
                            module: Some(module_name.to_string()),
                            op: name.clone(),
                            capability: Capability::from_module_op(module_name, name),
                            arg_count: args.len() as u16,
                            args: stmt_call_args_json(args),
                            stores_state: true,
                        });
                    }
                }
            }
            SExpr::Field { base, .. }
            | SExpr::TupleIndex { tuple: base, .. }
            | SExpr::Unary(_, base)
            | SExpr::Cast { expr: base, .. } => self.lower_expr_effects(base),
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
            SExpr::MethodCall {
                receiver,
                method,
                args,
            } => {
                self.lower_expr_effects(receiver);
                for (_, a) in args {
                    self.lower_expr_effects(a);
                }
                if let SExpr::Name(mod_name) = receiver.as_ref()
                    && self.capability_aliases.contains(mod_name)
                    && !self.env.slots.contains_key(mod_name)
                {
                    let named_args: Vec<(String, SExpr)> = args
                        .iter()
                        .filter_map(|(name, expr)| name.as_ref().map(|n| (n.clone(), expr.clone())))
                        .collect();
                    self.emit(MirInst::Call {
                        module: Some(mod_name.clone()),
                        op: method.clone(),
                        capability: Capability::from_module_op(mod_name, method),
                        arg_count: named_args.len() as u16,
                        args: stmt_call_args_json(&named_args),
                        stores_state: true,
                    });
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
            SExpr::Pipe { left, right } => {
                self.lower_expr_effects(left);
                self.lower_expr_effects(right);
            }
        }
    }

    fn finish(mut self) -> Vec<MirBlock> {
        if !self.terminated {
            self.pop_scope();
            self.terminate(MirTerminator::ReturnState);
        }
        self.blocks.sort_by_key(|b| b.id);
        self.blocks
    }
}

/// Merge two reaching CFG environments at a join block:
/// a slot stays in `live_owned` if live on EITHER path so scope exit emits a conditional Drop
/// (preventing leaks on the path where it was NOT moved).
fn merge_cfg_envs(a: &CfgEnv, b: &CfgEnv) -> CfgEnv {
    let mut out = a.clone();
    for &slot in &b.live_owned {
        out.live_owned.insert(slot);
    }
    for (&borrow_slot, srcs) in &b.active_borrows {
        let entry = out.active_borrows.entry(borrow_slot).or_default();
        for &s in srcs {
            if !entry.contains(&s) {
                entry.push(s);
            }
        }
    }
    out
}

fn lower_statements_to_cfg_mir(
    def: &HirExecutable,
    ops: &HashMap<&str, &HirExecutable>,
    ref_structs: &HashSet<&str>,
    borrowed_fields: &HashSet<&str>,
    capability_aliases: &HashSet<String>,
) -> Vec<MirBlock> {
    let mut builder =
        StmtCfgBuilder::new(def, ops, ref_structs, borrowed_fields, capability_aliases);
    builder.lower_stmts(&def.statements);
    builder.finish()
}

fn stmt_call_args_json(args: &[(String, SExpr)]) -> JsonValue {
    let mut map = Map::new();
    for (name, expr) in args {
        map.insert(name.clone(), sexpr_to_mir_json(expr));
    }
    JsonValue::Object(map)
}

fn sexpr_to_mir_json(expr: &SExpr) -> JsonValue {
    match expr {
        SExpr::Value(value) => value_to_json(value),
        SExpr::Name(name) => {
            let mut object = Map::new();
            object.insert("$var".to_string(), JsonValue::from(name.clone()));
            JsonValue::Object(object)
        }
        SExpr::List(items) => JsonValue::Array(items.iter().map(sexpr_to_mir_json).collect()),
        SExpr::Object(fields) => {
            let mut map = Map::new();
            for (name, value) in fields {
                map.insert(name.clone(), sexpr_to_mir_json(value));
            }
            JsonValue::Object(map)
        }
        SExpr::Map { entries, .. } => {
            let mut map = Map::new();
            for (key, value) in entries {
                if let SExpr::Value(Value::String(name)) = key {
                    map.insert(name.clone(), sexpr_to_mir_json(value));
                }
            }
            JsonValue::Object(map)
        }
        SExpr::Struct { fields, .. } => {
            let mut map = Map::new();
            for (name, value) in fields {
                map.insert(name.clone(), sexpr_to_mir_json(value));
            }
            JsonValue::Object(map)
        }
        SExpr::Move(inner) | SExpr::Ref(inner) | SExpr::Question(inner) => sexpr_to_mir_json(inner),
        _ => JsonValue::Null,
    }
}
