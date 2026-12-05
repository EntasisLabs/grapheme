//! Executes store queries, mutations, and tasks against [`StoreValue`]s.
//!
//! Straight-line `apply` / `transition`, `core.value`, `core.echo`, `if`, and
//! `match` stay on the typed lane. A call the runtime must dispatch (a
//! capability, a loop, a retry) is left to the JSON engine by
//! [`can_execute_typed`] returning false.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use grapheme_artifact::mir::{MirCompareOp, MirMatchTarget};
use grapheme_artifact::{Capability, CapabilityPolicy, MirFunction, MirFunctionKind, MirInst};
use serde_json::Value as JsonValue;

use crate::eval_tree::StringInterner;
use crate::fuel::{FuelBudget, FuelExhausted, FuelMeter, FuelSpan};
use crate::host::{CapabilityCall, CapabilityHost, HostCallError};
use crate::store_value::{StoreFields, StoreValue, TemplateScope, resolve_template};

/// Failure of a typed store run. Fuel stays a typed error so the session can
/// surface it without parsing a message.
pub(crate) enum ExecFailure {
    Fuel(FuelExhausted),
    Other(String),
}

impl From<String> for ExecFailure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// `(field, old, new)` in JSON, for lifecycle checks and revision diffs.
pub(crate) type FieldWrite = (String, JsonValue, JsonValue);

pub(crate) struct ExecOutput {
    pub(crate) lane: StoreFields,
    pub(crate) current: StoreValue,
    pub(crate) writes: Vec<FieldWrite>,
}

struct Txn {
    lane: StoreFields,
    current: StoreValue,
    writes: Vec<FieldWrite>,
}

/// True when every reachable instruction reads and writes the typed lane.
pub(crate) fn can_execute_typed(functions: &[MirFunction], entry: &str) -> bool {
    let index = function_index(functions);
    let mut seen = HashSet::new();
    scan(entry, functions, &index, &mut seen)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute(
    functions: &[MirFunction],
    entry: &str,
    lane: StoreFields,
    args: Option<&JsonValue>,
    intern: &RefCell<Arc<StringInterner>>,
    policy: &CapabilityPolicy,
    host: &mut dyn CapabilityHost,
    mut on_commit: impl FnMut(&StoreFields, &[FieldWrite]) -> Result<(), String>,
    mut validate: impl FnMut(&[FieldWrite]) -> Result<(), String>,
    fenced: &dyn Fn() -> bool,
    fuel: FuelBudget,
) -> Result<ExecOutput, ExecFailure> {
    let index = function_index(functions);
    let entry_idx = index
        .get(entry)
        .copied()
        .ok_or_else(|| format!("call target '{entry}' not found in artifact MIR"))?;
    let kind = functions[entry_idx].kind.clone();
    let is_task = matches!(kind, MirFunctionKind::Task);
    let locals = with_intern(intern, |intern| {
        bind_json(
            &functions[entry_idx].params,
            args.unwrap_or(&JsonValue::Null),
            entry,
            intern,
        )
    })?;
    let mut vm = Vm {
        functions,
        index,
        policy,
        is_task,
        lane,
        current: StoreValue::Null,
        writes: Vec::new(),
        frames: Vec::new(),
        steps: 0,
        depth: 0,
        fuel: FuelMeter::start(fuel),
    };
    vm.call_function(
        entry,
        locals,
        16,
        host,
        intern,
        &mut on_commit,
        &mut validate,
        fenced,
    )?;
    Ok(ExecOutput {
        lane: vm.lane,
        current: vm.current,
        writes: vm.writes,
    })
}

struct Vm<'a> {
    functions: &'a [MirFunction],
    index: HashMap<String, usize>,
    policy: &'a CapabilityPolicy,
    is_task: bool,
    lane: StoreFields,
    current: StoreValue,
    writes: Vec<FieldWrite>,
    frames: Vec<Txn>,
    steps: usize,
    depth: usize,
    fuel: FuelMeter,
}

impl<'a> Vm<'a> {
    #[allow(clippy::too_many_arguments)]
    fn call_function(
        &mut self,
        name: &str,
        locals: BTreeMap<String, StoreValue>,
        max_depth: usize,
        host: &mut dyn CapabilityHost,
        intern: &RefCell<Arc<StringInterner>>,
        on_commit: &mut impl FnMut(&StoreFields, &[FieldWrite]) -> Result<(), String>,
        validate: &mut impl FnMut(&[FieldWrite]) -> Result<(), String>,
        fenced: &dyn Fn() -> bool,
    ) -> Result<(), ExecFailure> {
        let Some(idx) = self.index.get(name).copied() else {
            return Err(format!("call target '{name}' not found in artifact MIR").into());
        };
        self.fuel
            .charge(FuelSpan::from_mir(self.functions[idx].span))
            .map_err(ExecFailure::Fuel)?;
        if self.depth + 1 > max_depth {
            return Err(format!(
                "max call depth exceeded while invoking '{name}': depth {} > max_depth {max_depth}",
                self.depth + 1
            )
            .into());
        }
        let kind = self.functions[idx].kind.clone();
        let opening_mutation = self.is_task && matches!(kind, MirFunctionKind::Mutation);
        if opening_mutation {
            self.frames.push(Txn {
                lane: self.lane.clone(),
                current: self.current.clone(),
                writes: Vec::new(),
            });
        }
        self.depth += 1;
        let result = self.run_body(
            idx, &locals, max_depth, host, intern, on_commit, validate, fenced,
        );
        self.depth -= 1;
        if opening_mutation {
            let frame = self.frames.pop().expect("mutation frame");
            if result.is_err() {
                self.lane = frame.lane;
                self.current = frame.current;
                return result;
            }
            if self.frames.is_empty() {
                if fenced() {
                    return Err("cancelled".to_string().into());
                }
                if !frame.writes.is_empty() {
                    on_commit(&self.lane, &frame.writes)?;
                }
            } else if let Some(parent) = self.frames.last_mut() {
                parent.writes.extend(frame.writes);
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn run_body(
        &mut self,
        idx: usize,
        locals: &BTreeMap<String, StoreValue>,
        limit: usize,
        host: &mut dyn CapabilityHost,
        intern: &RefCell<Arc<StringInterner>>,
        on_commit: &mut impl FnMut(&StoreFields, &[FieldWrite]) -> Result<(), String>,
        validate: &mut impl FnMut(&[FieldWrite]) -> Result<(), String>,
        fenced: &dyn Fn() -> bool,
    ) -> Result<(), ExecFailure> {
        // Clone the instruction list so the function borrow ends before recursion.
        let blocks: Vec<Vec<MirInst>> = self.functions[idx]
            .blocks
            .iter()
            .map(|block| block.instructions.clone())
            .collect();
        for block in &blocks {
            for inst in block {
                self.steps += 1;
                if self.steps > 100_000 {
                    return Err("runtime step budget exhausted".to_string().into());
                }
                match inst {
                    MirInst::Call {
                        module,
                        op,
                        capability,
                        arg_count,
                        args,
                        ..
                    } => {
                        if !self.policy.is_allowed(capability) {
                            let message =
                                format!("capability '{}' denied by runtime policy", capability.0);
                            host.refuse_call(module.as_deref(), op, args, &message);
                            return Err(message.into());
                        }
                        self.exec_call(
                            module.as_deref(),
                            op,
                            capability,
                            *arg_count,
                            args,
                            locals,
                            limit,
                            host,
                            intern,
                            on_commit,
                            validate,
                            fenced,
                        )?;
                    }
                    MirInst::BranchCall {
                        field,
                        cmp,
                        value,
                        then_target,
                        else_target,
                        max_depth,
                    } => {
                        let take_then = with_intern(intern, |intern| {
                            let scope = scope_of(&self.lane, &self.current, locals);
                            let expected = resolve_template(value, &scope, intern);
                            if is_expr_error(&expected, intern) {
                                return Err(expected
                                    .first_error(intern)
                                    .unwrap_or("expression error")
                                    .to_string());
                            }
                            let current = select_field(field, &scope, intern);
                            Ok(current
                                .is_some_and(|current| branch_compare(&current, cmp, &expected)))
                        })?;
                        let target = if take_then {
                            Some(then_target.as_str())
                        } else {
                            else_target.as_deref()
                        };
                        if let Some(target) = target {
                            if target == "$return" {
                                return Ok(());
                            }
                            let depth = (*max_depth).map(|value| value as usize).unwrap_or(limit);
                            self.call_function(
                                target,
                                BTreeMap::new(),
                                depth,
                                host,
                                intern,
                                on_commit,
                                validate,
                                fenced,
                            )?;
                        }
                    }
                    MirInst::MatchCall {
                        field,
                        cases,
                        default_target,
                        max_depth,
                    } => {
                        let target = with_intern(intern, |intern| {
                            let scope = scope_of(&self.lane, &self.current, locals);
                            resolve_match(field, cases, default_target, &scope, intern)
                        })?;
                        if target == "$return" {
                            return Ok(());
                        }
                        let depth = (*max_depth).map(|value| value as usize).unwrap_or(limit);
                        self.call_function(
                            &target,
                            BTreeMap::new(),
                            depth,
                            host,
                            intern,
                            on_commit,
                            validate,
                            fenced,
                        )?;
                    }
                    MirInst::UsingEnter { .. } | MirInst::UsingExit { .. } => {
                        return Err("typed store execution does not run using-scopes"
                            .to_string()
                            .into());
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_call(
        &mut self,
        module: Option<&str>,
        op: &str,
        capability: &Capability,
        arg_count: u16,
        args: &JsonValue,
        locals: &BTreeMap<String, StoreValue>,
        limit: usize,
        host: &mut dyn CapabilityHost,
        intern: &RefCell<Arc<StringInterner>>,
        on_commit: &mut impl FnMut(&StoreFields, &[FieldWrite]) -> Result<(), String>,
        validate: &mut impl FnMut(&[FieldWrite]) -> Result<(), String>,
        fenced: &dyn Fn() -> bool,
    ) -> Result<(), ExecFailure> {
        if module.is_some_and(|module| module.eq_ignore_ascii_case("call")) {
            let resolved = with_intern(intern, |intern| {
                let scope = scope_of(&self.lane, &self.current, locals);
                let resolved = resolve_template(args, &scope, intern);
                if let Some(message) = resolved.first_error(intern) {
                    return Err(message.to_string());
                }
                Ok(resolved)
            })?;
            let callee = self
                .index
                .get(op)
                .copied()
                .ok_or_else(|| format!("call target '{op}' not found in artifact MIR"))?;
            let (bound, depth) = with_intern(intern, |intern| {
                let bound = bind_record(&self.functions[callee].params, &resolved, op, intern)?;
                let depth = call_depth_of(&resolved, intern, limit)?;
                Ok::<_, String>((bound, depth))
            })?;
            return self.call_function(op, bound, depth, host, intern, on_commit, validate, fenced);
        }

        let resolved = with_intern(intern, |intern| {
            let scope = scope_of(&self.lane, &self.current, locals);
            let resolved = resolve_template(args, &scope, intern);
            if let Some(message) = resolved.first_error(intern) {
                return Err(message.to_string());
            }
            Ok(resolved)
        })?;

        if module == Some("core") && op == "set_fields" {
            return self.apply_fields(&resolved, intern, on_commit, validate, fenced);
        }

        let json_args = with_intern(intern, |intern| resolved.to_json(intern));
        let call = CapabilityCall {
            module: module.map(str::to_string),
            op: op.to_string(),
            capability: capability.0.clone(),
            arg_count,
            args: json_args,
            step_index: self.steps,
        };
        let output = host.call(&call).map_err(|err| match err {
            HostCallError::Retryable(message) | HostCallError::Fatal(message) => message,
        })?;
        self.current = with_intern(intern, |intern| StoreValue::from_json(&output, intern));
        Ok(())
    }

    fn apply_fields(
        &mut self,
        args: &StoreValue,
        intern: &RefCell<Arc<StringInterner>>,
        on_commit: &mut impl FnMut(&StoreFields, &[FieldWrite]) -> Result<(), String>,
        validate: &mut impl FnMut(&[FieldWrite]) -> Result<(), String>,
        fenced: &dyn Fn() -> bool,
    ) -> Result<(), ExecFailure> {
        let writes = with_intern(intern, |intern| field_writes(&self.lane, args, intern));
        validate(&writes)?;
        with_intern(intern, |intern| {
            if let Some(StoreValue::Record(record)) = record_field(args, intern, "fields") {
                for (name, value) in &record.fields {
                    self.lane
                        .insert(intern.resolve(*name).to_string(), value.clone());
                }
            }
            self.current = self.lane.to_record(intern);
        });
        self.writes.extend(writes.iter().cloned());
        if let Some(frame) = self.frames.last_mut() {
            frame.writes.extend(writes);
            return Ok(());
        }
        if self.is_task && !writes.is_empty() {
            if fenced() {
                return Err("cancelled".to_string().into());
            }
            on_commit(&self.lane, &writes)?;
        }
        Ok(())
    }
}

fn field_writes(lane: &StoreFields, args: &StoreValue, intern: &StringInterner) -> Vec<FieldWrite> {
    let Some(StoreValue::Record(record)) = record_field(args, intern, "fields") else {
        return Vec::new();
    };
    let mut writes = Vec::with_capacity(record.fields.len());
    for (name, value) in &record.fields {
        let name = intern.resolve(*name).to_string();
        let old = lane
            .get(&name)
            .cloned()
            .unwrap_or(StoreValue::Null)
            .to_json(intern);
        writes.push((name, old, value.to_json(intern)));
    }
    writes
}

fn record_field<'a>(
    value: &'a StoreValue,
    intern: &StringInterner,
    name: &str,
) -> Option<&'a StoreValue> {
    value.walk(intern, name)
}

fn scope_of<'a>(
    lane: &'a StoreFields,
    current: &'a StoreValue,
    locals: &'a BTreeMap<String, StoreValue>,
) -> TemplateScope<'a> {
    TemplateScope {
        state: lane,
        current,
        locals,
    }
}

fn select_field(
    field: &str,
    scope: &TemplateScope<'_>,
    intern: &StringInterner,
) -> Option<StoreValue> {
    if let Some(path) = field.strip_prefix("state.") {
        return scope.state.select(intern, path);
    }
    if let Some(path) = field.strip_prefix("current.") {
        return scope.current.select(intern, path);
    }
    if field.starts_with("item.")
        || field.starts_with("loop.")
        || field == "item"
        || field == "loop"
    {
        return None;
    }
    scope.current.select(intern, field)
}

fn branch_compare(current: &StoreValue, cmp: &MirCompareOp, expected: &StoreValue) -> bool {
    match cmp {
        MirCompareOp::Eq => current.json_eq(expected),
        MirCompareOp::Gt => cmp_f64(current, expected, |left, right| left > right),
        MirCompareOp::Gte => cmp_f64(current, expected, |left, right| left >= right),
        MirCompareOp::Lt => cmp_f64(current, expected, |left, right| left < right),
        MirCompareOp::Lte => cmp_f64(current, expected, |left, right| left <= right),
    }
}

fn cmp_f64(left: &StoreValue, right: &StoreValue, pred: impl Fn(f64, f64) -> bool) -> bool {
    match (left.as_f64(), right.as_f64()) {
        (Some(left), Some(right)) => pred(left, right),
        _ => false,
    }
}

fn resolve_match(
    field: &str,
    cases: &[grapheme_artifact::MirMatchCase],
    default_target: &MirMatchTarget,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
) -> Result<String, String> {
    let current = select_field(field, scope, intern);
    if let Some(current) = current {
        for case in cases {
            let expected = resolve_template(&case.eq, scope, intern);
            if let Some(message) = expected.first_error(intern) {
                return Err(message.to_string());
            }
            if current.json_eq(&expected) {
                return match_target(&case.then_target, scope, intern);
            }
        }
    }
    match_target(default_target, scope, intern)
}

fn match_target(
    target: &MirMatchTarget,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
) -> Result<String, String> {
    match target {
        MirMatchTarget::Target(target) => Ok(target.clone()),
        MirMatchTarget::Nested {
            field,
            cases,
            default_target,
        } => resolve_match(field, cases, default_target, scope, intern),
    }
}

fn is_expr_error(value: &StoreValue, intern: &StringInterner) -> bool {
    value.first_error(intern).is_some()
}

fn call_depth_of(
    resolved: &StoreValue,
    intern: &StringInterner,
    inherited: usize,
) -> Result<usize, String> {
    let Some(value) = resolved.walk(intern, "max_depth") else {
        return Ok(inherited);
    };
    let Some(depth) = value.as_i64() else {
        return Err("call max_depth must be an integer".to_string());
    };
    if depth < 1 {
        return Err("call max_depth must be >= 1".to_string());
    }
    Ok(depth as usize)
}

fn bind_json(
    params: &[grapheme_artifact::MirParam],
    args: &JsonValue,
    function: &str,
    intern: &mut StringInterner,
) -> Result<BTreeMap<String, StoreValue>, String> {
    let map = match args {
        JsonValue::Null => None,
        JsonValue::Object(map) => Some(map),
        _ => {
            return Err(format!("call args for '{function}' must be an object"));
        }
    };
    let mut locals = BTreeMap::new();
    for param in params {
        if let Some(value) = map.and_then(|map| map.get(&param.name)) {
            locals.insert(param.name.clone(), StoreValue::from_json(value, intern));
            continue;
        }
        if let Some(default) = &param.default {
            locals.insert(param.name.clone(), StoreValue::from_json(default, intern));
            continue;
        }
        if param.required {
            return Err(format!(
                "call '{function}' missing required parameter '{}'",
                param.name
            ));
        }
    }
    Ok(locals)
}

fn bind_record(
    params: &[grapheme_artifact::MirParam],
    args: &StoreValue,
    function: &str,
    intern: &mut StringInterner,
) -> Result<BTreeMap<String, StoreValue>, String> {
    let mut locals = BTreeMap::new();
    for param in params {
        if let Some(value) = args.walk(intern, &param.name) {
            locals.insert(param.name.clone(), value.clone());
            continue;
        }
        if let Some(default) = &param.default {
            locals.insert(param.name.clone(), StoreValue::from_json(default, intern));
            continue;
        }
        if param.required {
            return Err(format!(
                "call '{function}' missing required parameter '{}'",
                param.name
            ));
        }
    }
    Ok(locals)
}

fn function_index(functions: &[MirFunction]) -> HashMap<String, usize> {
    functions
        .iter()
        .enumerate()
        .map(|(index, function)| (function.name.clone(), index))
        .collect()
}

fn scan(
    name: &str,
    functions: &[MirFunction],
    index: &HashMap<String, usize>,
    seen: &mut HashSet<String>,
) -> bool {
    if name == "$return" || !seen.insert(name.to_string()) {
        return true;
    }
    let Some(idx) = index.get(name).copied() else {
        return false;
    };
    let function = &functions[idx];
    if function.loop_config.is_some()
        || function.retry_config.is_some()
        || function.timeout_config.is_some()
    {
        return false;
    }
    for block in &function.blocks {
        for inst in &block.instructions {
            match inst {
                MirInst::Call { module, op, .. } => {
                    if module
                        .as_deref()
                        .is_some_and(|m| m.eq_ignore_ascii_case("call"))
                    {
                        if !scan(op, functions, index, seen) {
                            return false;
                        }
                        continue;
                    }
                    if module.as_deref() == Some("core")
                        && matches!(op.as_str(), "set_fields" | "value" | "echo")
                    {
                        continue;
                    }
                    return false;
                }
                MirInst::BranchCall {
                    then_target,
                    else_target,
                    ..
                } => {
                    if !scan(then_target, functions, index, seen) {
                        return false;
                    }
                    if let Some(target) = else_target
                        && !scan(target, functions, index, seen)
                    {
                        return false;
                    }
                }
                MirInst::MatchCall {
                    cases,
                    default_target,
                    ..
                } => {
                    for case in cases {
                        if !scan_target(&case.then_target, functions, index, seen) {
                            return false;
                        }
                    }
                    if !scan_target(default_target, functions, index, seen) {
                        return false;
                    }
                }
                MirInst::UsingEnter { .. } | MirInst::UsingExit { .. } => return false,
            }
        }
    }
    true
}

fn scan_target(
    target: &MirMatchTarget,
    functions: &[MirFunction],
    index: &HashMap<String, usize>,
    seen: &mut HashSet<String>,
) -> bool {
    match target {
        MirMatchTarget::Target(name) => scan(name, functions, index, seen),
        MirMatchTarget::Nested {
            cases,
            default_target,
            ..
        } => {
            for case in cases {
                if !scan_target(&case.then_target, functions, index, seen) {
                    return false;
                }
            }
            scan_target(default_target, functions, index, seen)
        }
    }
}

fn with_intern<T>(
    slot: &RefCell<Arc<StringInterner>>,
    body: impl FnOnce(&mut StringInterner) -> T,
) -> T {
    let mut guard = slot.borrow_mut();
    if Arc::strong_count(&guard) > 1 {
        let mut owned = (**guard).clone();
        let out = body(&mut owned);
        *guard = Arc::new(owned);
        return out;
    }
    body(Arc::get_mut(&mut guard).expect("string interner"))
}
