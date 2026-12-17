use grapheme_artifact::mir::MirCompareOp;
use grapheme_artifact::{
    MirBlock, MirErrorDef, MirErrorField, MirFunction, MirFunctionKind, MirInst, MirIntentConfig,
    MirLifecycle, MirLoopConfig, MirLoopMergeMode, MirLoopUntil, MirMatchCase, MirMatchTarget,
    MirParam, MirProgram, MirRetryConfig, MirSpan, MirStore, MirStoreField, MirStoreFieldKind,
    MirTerminator, MirTimeoutConfig,
};
use serde_json::Value as JsonValue;

use crate::ast::{ScalarKind, TypeRef};
use crate::hir::{HirExecutableKind, HirParam, HirProgram};

pub fn lower_from_hir(hir: &HirProgram) -> MirProgram {
    let functions = hir
        .executable_defs
        .iter()
        .map(|def| {
            let mut instructions = Vec::new();

            for pipeline in &def.pipelines {
                for step in &pipeline.steps {
                    if let Some(branch_inst) = lower_flow_branch(step, def.recursive_max_depth) {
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
        })
        .collect()
}

fn type_ref_label(type_ref: &TypeRef) -> String {
    match type_ref {
        TypeRef::Named(name, non_null) => {
            if *non_null {
                format!("{name}!")
            } else {
                name.clone()
            }
        }
        TypeRef::List(inner, non_null) => {
            let label = format!("[{}]", type_ref_label(inner));
            if *non_null {
                format!("{label}!")
            } else {
                label
            }
        }
        TypeRef::Scalar(kind, non_null) => {
            let name = match kind {
                ScalarKind::String => "String",
                ScalarKind::Int => "Int",
                ScalarKind::Float => "Float",
                ScalarKind::Bool => "Bool",
                ScalarKind::Any => "Any",
                ScalarKind::Json => "Json",
            };
            if *non_null {
                format!("{name}!")
            } else {
                name.to_string()
            }
        }
    }
}
