use crate::error::GraphemeError;
use grapheme_artifact::{CapabilityPolicy, MirProgram};
use grapheme_signatures::{
    ArgType, SignatureEffect, find_op_spec, op_output_object_fields, op_piped_input_type,
    op_return_type, op_specs,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{HashMap, HashSet};

use super::hir::{HirExecutable, HirExecutableKind, HirProgram, HirStateMachineDef, HirStep};
use crate::ast::ImportKind;
use crate::ast::TypeRef;
use crate::expr_types::ExprTypeContext;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LintWarning {
    pub code: String,
    pub message: String,
    pub definition: String,
    pub pipeline: usize,
    pub step: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutableKindPolicyMode {
    Compatibility,
    StrictMutationOnly,
}

pub fn verify_hir(hir: &HirProgram) -> Result<(), GraphemeError> {
    let _ = verify_hir_with_lints_mode(hir, ExecutableKindPolicyMode::Compatibility)?;
    Ok(())
}

/// `Name.key` is a view/theme path. Outside a view it used to be a parse error;
/// reject the lowered `{"$path"}` so a pipeline does not keep an unresolved path.
fn reject_bare_paths_outside_views(hir: &HirProgram) -> Result<(), GraphemeError> {
    for store in &hir.stores {
        for field in &store.fields {
            reject_path(
                &field.value,
                &format!("state '{}' field '{}'", store.name, field.name),
            )?;
        }
    }
    for def in &hir.executable_defs {
        for (pipeline_idx, pipeline) in def.pipelines.iter().enumerate() {
            for (step_idx, step) in pipeline.steps.iter().enumerate() {
                reject_path(
                    &step.args,
                    &format!(
                        "definition '{}', pipeline {pipeline_idx}, step {step_idx}",
                        def.name
                    ),
                )?;
            }
        }
    }
    Ok(())
}

fn reject_path(value: &JsonValue, where_: &str) -> Result<(), GraphemeError> {
    match value {
        JsonValue::Object(map) => {
            if let Some(path) = map.get("$path").and_then(JsonValue::as_str) {
                return Err(GraphemeError::type_error(format!(
                    "{where_}: '{path}' is only valid in a view"
                )));
            }
            for child in map.values() {
                reject_path(child, where_)?;
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                reject_path(item, where_)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn verify_hir_with_lints(hir: &HirProgram) -> Result<Vec<LintWarning>, GraphemeError> {
    verify_hir_with_lints_mode(hir, ExecutableKindPolicyMode::Compatibility)
}

pub fn verify_hir_with_lints_mode(
    hir: &HirProgram,
    policy_mode: ExecutableKindPolicyMode,
) -> Result<Vec<LintWarning>, GraphemeError> {
    verify_hir_with_lints_mode_catalog(hir, policy_mode, &crate::ElementCatalog::builtin())
}

pub(crate) fn verify_hir_with_lints_mode_catalog(
    hir: &HirProgram,
    policy_mode: ExecutableKindPolicyMode,
    catalog: &crate::ElementCatalog,
) -> Result<Vec<LintWarning>, GraphemeError> {
    verify_hir_with_lints_mode_catalogs(
        hir,
        policy_mode,
        catalog,
        &crate::CapabilityCatalog::empty(),
    )
}

pub(crate) fn verify_hir_with_lints_mode_catalogs(
    hir: &HirProgram,
    policy_mode: ExecutableKindPolicyMode,
    catalog: &crate::ElementCatalog,
    capability_catalog: &crate::CapabilityCatalog,
) -> Result<Vec<LintWarning>, GraphemeError> {
    if hir.executable_defs.is_empty() {
        return Err(GraphemeError::VerificationError(
            "program contains no executable definitions".to_string(),
        ));
    }
    reject_bare_paths_outside_views(hir)?;

    let mut lint_warnings = Vec::new();
    for view in &hir.views {
        crate::views::accessibility_lints(view, catalog, &mut lint_warnings);
    }

    let executable_names: HashSet<String> =
        hir.executable_defs.iter().map(|d| d.name.clone()).collect();

    let executable_by_name = hir
        .executable_defs
        .iter()
        .map(|d| (d.name.clone(), d))
        .collect::<HashMap<_, _>>();

    let struct_fields_by_name = hir
        .struct_defs
        .iter()
        .map(|struct_def| {
            (
                struct_def.name.clone(),
                struct_def
                    .fields
                    .iter()
                    .map(|field| field.name.clone())
                    .collect::<HashSet<_>>(),
            )
        })
        .collect::<HashMap<_, _>>();

    let struct_field_types_by_name = hir
        .struct_defs
        .iter()
        .map(|struct_def| {
            (
                struct_def.name.clone(),
                struct_def
                    .fields
                    .iter()
                    .map(|field| (field.name.clone(), field.type_ref.clone()))
                    .collect::<HashMap<_, _>>(),
            )
        })
        .collect::<HashMap<_, _>>();

    let enum_members_by_name = hir
        .enum_defs
        .iter()
        .map(|enum_def| {
            (
                enum_def.name.clone(),
                enum_def.members.iter().cloned().collect::<HashSet<_>>(),
            )
        })
        .collect::<HashMap<_, _>>();

    let unit_enums: HashSet<String> = hir
        .enum_defs
        .iter()
        .filter(|e| e.is_unit_only())
        .map(|e| e.name.clone())
        .collect();
    let is_unit_enum = |name: &str| unit_enums.contains(name);
    for struct_def in &hir.struct_defs {
        for field in &struct_def.fields {
            crate::types::validate_type_ref_keyability(&field.type_ref, &is_unit_enum)
                .map_err(GraphemeError::type_error)?;
        }
    }
    for enum_def in &hir.enum_defs {
        for variant in &enum_def.variants {
            match &variant.kind {
                crate::ast::EnumVariantKind::Unit => {}
                crate::ast::EnumVariantKind::Tuple(elems) => {
                    for elem in elems {
                        crate::types::validate_type_ref_keyability(elem, &is_unit_enum)
                            .map_err(GraphemeError::type_error)?;
                    }
                }
                crate::ast::EnumVariantKind::Record(fields) => {
                    for field in fields {
                        crate::types::validate_type_ref_keyability(&field.type_ref, &is_unit_enum)
                            .map_err(GraphemeError::type_error)?;
                    }
                }
            }
        }
    }
    for error_def in &hir.error_defs {
        for field in &error_def.fields {
            crate::types::validate_type_ref_keyability(&field.type_ref, &is_unit_enum)
                .map_err(GraphemeError::type_error)?;
        }
    }
    for def in &hir.executable_defs {
        for param in &def.params {
            crate::types::validate_type_ref_keyability(&param.type_ref, &is_unit_enum)
                .map_err(GraphemeError::type_error)?;
        }
        if let Some(input) = &def.input_type {
            crate::types::validate_type_ref_keyability(input, &is_unit_enum)
                .map_err(GraphemeError::type_error)?;
        }
        if let Some(output) = &def.output_type {
            crate::types::validate_type_ref_keyability(output, &is_unit_enum)
                .map_err(GraphemeError::type_error)?;
        }
    }

    let state_machines_by_enum = index_state_machines_by_enum(&hir.state_machines)?;

    let required_struct_fields_by_name = hir
        .struct_defs
        .iter()
        .map(|struct_def| {
            (
                struct_def.name.clone(),
                struct_def
                    .fields
                    .iter()
                    .filter(|field| !field.optional)
                    .map(|field| field.name.clone())
                    .collect::<HashSet<_>>(),
            )
        })
        .collect::<HashMap<_, _>>();

    let known_type_names = hir
        .struct_defs
        .iter()
        .map(|struct_def| struct_def.name.clone())
        .chain(hir.enum_defs.iter().map(|enum_def| enum_def.name.clone()))
        .chain(
            hir.error_defs
                .iter()
                .map(|error_def| error_def.name.clone()),
        )
        .chain(crate::statements::builtin_type_names().map(str::to_string))
        .collect::<HashSet<_>>();

    let imported_type_namespaces = hir
        .imports
        .iter()
        .filter(|import| matches!(import.kind, ImportKind::Types))
        .map(|import| import.alias.clone())
        .collect::<HashSet<_>>();

    verify_known_type_refs(hir, &known_type_names, &imported_type_namespaces)?;
    verify_no_infinite_struct_cycles(&hir.struct_defs)?;
    verify_state_machines(hir, &enum_members_by_name, &unit_enums)?;

    for def in &hir.executable_defs {
        if def.name.trim().is_empty() {
            return Err(GraphemeError::VerificationError(
                "executable definition has empty name".to_string(),
            ));
        }

        if def.pipelines.is_empty() && def.statements.is_empty() {
            return Err(GraphemeError::VerificationError(format!(
                "definition '{}' has no pipeline",
                def.name
            )));
        }

        verify_executable_params(def)?;

        for (i, pipeline) in def.pipelines.iter().enumerate() {
            if pipeline.steps.is_empty() {
                return Err(GraphemeError::VerificationError(format!(
                    "definition '{}' has empty pipeline at index {}",
                    def.name, i
                )));
            }

            let expr_types = ExprTypeContext {
                input_type: def.input_type.as_ref(),
                output_type: def.output_type.as_ref(),
                params: &def.params,
                struct_field_types: &struct_field_types_by_name,
                enum_members: &enum_members_by_name,
            };
            let mut current_pipeline_type: Option<(ArgType, Option<(String, String)>)> =
                def.input_type
                    .as_ref()
                    .and_then(|ty| type_ref_to_arg_type(ty, &struct_fields_by_name))
                    .map(|ty| (ty, None));
            for (step_idx, step) in pipeline.steps.iter().enumerate() {
                verify_step_types(
                    &def.name,
                    i,
                    step_idx,
                    step,
                    capability_catalog,
                    current_pipeline_type.as_ref(),
                )?;
                verify_call_step(
                    &def.name,
                    i,
                    step_idx,
                    step,
                    &executable_names,
                    &executable_by_name,
                    def.recursive_directive_count > 0,
                )?;
                verify_flow_branch_step(
                    &def.name,
                    i,
                    step_idx,
                    step,
                    &executable_names,
                    &executable_by_name,
                    def.input_type.as_ref(),
                    &struct_field_types_by_name,
                    &enum_members_by_name,
                    &state_machines_by_enum,
                )?;
                verify_flow_match_step(
                    &def.name,
                    i,
                    step_idx,
                    step,
                    &executable_names,
                    &executable_by_name,
                    def.input_type.as_ref(),
                    &struct_field_types_by_name,
                    &enum_members_by_name,
                    &state_machines_by_enum,
                )?;
                verify_typed_current_field_access(
                    &def.name,
                    i,
                    step_idx,
                    step,
                    def.input_type.as_ref(),
                    &struct_fields_by_name,
                )?;
                for message in expr_types.check_step(step) {
                    let message = format!(
                        "definition '{}', pipeline {}, step {}: {}",
                        def.name, i, step_idx, message
                    );
                    if policy_mode == ExecutableKindPolicyMode::StrictMutationOnly {
                        return Err(GraphemeError::type_error(message));
                    }
                    lint_warnings.push(LintWarning {
                        code: "expression-type".to_string(),
                        message,
                        definition: def.name.clone(),
                        pipeline: i,
                        step: step_idx,
                    });
                }
                apply_executable_kind_policy(
                    &mut lint_warnings,
                    policy_mode,
                    &def.kind,
                    &def.name,
                    i,
                    step_idx,
                    step,
                )?;
                current_pipeline_type = next_pipeline_type(
                    step,
                    current_pipeline_type,
                    &executable_by_name,
                    &struct_fields_by_name,
                );
            }

            verify_state_machine_transitions_in_pipeline(
                &def.name,
                i,
                pipeline.steps.as_slice(),
                def.input_type.as_ref(),
                &struct_field_types_by_name,
                &enum_members_by_name,
                &state_machines_by_enum,
            )?;

            verify_typed_output_field_population(
                &def.name,
                def.kind.clone(),
                i,
                pipeline.steps.as_slice(),
                def.input_type.as_ref(),
                def.output_type.as_ref(),
                &struct_fields_by_name,
                &required_struct_fields_by_name,
            )?;

            lint_warnings.extend(emit_echo_shape_clobber_lints(
                &def.name,
                i,
                pipeline.steps.as_slice(),
            ));
        }

        verify_loop_directive(def)?;
        verify_recursive_directive(def)?;
        verify_retry_directive(def, &executable_names)?;
        verify_timeout_directive(def, &executable_names)?;
    }

    crate::statements::check(hir)?;

    Ok(lint_warnings)
}

fn apply_executable_kind_policy(
    lint_warnings: &mut Vec<LintWarning>,
    policy_mode: ExecutableKindPolicyMode,
    def_kind: &HirExecutableKind,
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    step: &HirStep,
) -> Result<(), GraphemeError> {
    if !is_bridge_write_like_step(step) {
        return Ok(());
    }

    if matches!(
        def_kind,
        HirExecutableKind::Mutation | HirExecutableKind::Task
    ) {
        return Ok(());
    }

    let kind_label = executable_kind_label(def_kind);
    let op_label = format!(
        "{}.{}",
        step.module.as_deref().unwrap_or(""),
        step.op.as_str()
    );
    let message = format!(
        "definition '{}', pipeline {}, step {}: write-like op '{}' is restricted to mutation and task declarations (found in {})",
        def_name, pipeline_idx, step_idx, op_label, kind_label
    );

    if matches!(policy_mode, ExecutableKindPolicyMode::StrictMutationOnly) {
        return Err(GraphemeError::type_error(message));
    }

    lint_warnings.push(LintWarning {
        code: "kind-write-outside-mutation".to_string(),
        message,
        definition: def_name.to_string(),
        pipeline: pipeline_idx,
        step: step_idx,
    });

    Ok(())
}

fn is_bridge_write_like_step(step: &HirStep) -> bool {
    step.module
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("core"))
        .unwrap_or(false)
        && matches!(
            step.op.as_str(),
            "set_path" | "inc_field" | "dec_field" | "apply_lane"
        )
}

fn executable_kind_label(kind: &HirExecutableKind) -> &'static str {
    match kind {
        HirExecutableKind::Query => "query",
        HirExecutableKind::Mutation => "mutation",
        HirExecutableKind::Task => "task",
        HirExecutableKind::Subscription => "subscription",
        HirExecutableKind::Fragment => "iterator/node",
    }
}

fn emit_echo_shape_clobber_lints(
    def_name: &str,
    pipeline_idx: usize,
    steps: &[HirStep],
) -> Vec<LintWarning> {
    let mut out = Vec::new();

    for (idx, step) in steps.iter().enumerate() {
        if !is_core_echo(step) {
            continue;
        }

        let Some(next_step) = steps.get(idx + 1) else {
            continue;
        };

        let mut refs = Vec::new();
        collect_current_field_refs(&next_step.args, &mut refs);

        let risky = refs.iter().any(|current_ref| {
            current_ref
                .strip_prefix("current.")
                .and_then(|field| field.split('.').next())
                .map(|root| !root.is_empty() && root != "message")
                .unwrap_or(false)
        });

        if risky {
            out.push(LintWarning {
                code: "llm-shape-clobber".to_string(),
                message: format!(
                    "definition '{}', pipeline {}, step {} uses core.echo before step {} reads $state.<field>; core.echo rewrites state shape. Consider core.tap for non-mutating diagnostics.",
                    def_name,
                    pipeline_idx,
                    idx,
                    idx + 1
                ),
                definition: def_name.to_string(),
                pipeline: pipeline_idx,
                step: idx,
            });
        }
    }

    out
}

fn is_core_echo(step: &HirStep) -> bool {
    step.module
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("core"))
        .unwrap_or(false)
        && step.op == "echo"
}

#[allow(clippy::too_many_arguments)]
fn verify_typed_output_field_population(
    def_name: &str,
    def_kind: HirExecutableKind,
    pipeline_idx: usize,
    steps: &[HirStep],
    input_type: Option<&TypeRef>,
    output_type: Option<&TypeRef>,
    struct_fields_by_name: &HashMap<String, HashSet<String>>,
    required_struct_fields_by_name: &HashMap<String, HashSet<String>>,
) -> Result<(), GraphemeError> {
    if !matches!(
        def_kind,
        HirExecutableKind::Query | HirExecutableKind::Mutation | HirExecutableKind::Task
    ) {
        return Ok(());
    }

    let Some(TypeRef::Named(output_type_name)) = output_type else {
        return Ok(());
    };

    let Some(all_fields) = struct_fields_by_name.get(output_type_name) else {
        return Ok(());
    };
    let Some(required_fields) = required_struct_fields_by_name.get(output_type_name) else {
        return Ok(());
    };

    if required_fields.is_empty() {
        return Ok(());
    }

    let mut provided_fields = HashSet::new();
    let mut saw_literal_patch = false;
    for step in steps {
        let Some(module) = step.module.as_deref() else {
            continue;
        };

        if !module.eq_ignore_ascii_case("core") {
            continue;
        }

        let Some(args_obj) = step.args.as_object() else {
            continue;
        };

        let literal_patch = match step.op.as_str() {
            "merge" => args_obj.get("right").and_then(|v| v.as_object()),
            "set_fields" => args_obj.get("fields").and_then(|v| v.as_object()),
            _ => None,
        };

        let Some(literal_patch) = literal_patch else {
            continue;
        };

        saw_literal_patch = true;

        for key in literal_patch.keys() {
            if !all_fields.contains(key) {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}', pipeline {}: field '{}' is not declared on output type '{}'",
                    def_name, pipeline_idx, key, output_type_name
                )));
            }
            provided_fields.insert(key.clone());
        }
    }

    if !saw_literal_patch {
        return Ok(());
    }

    // Literal patches merge into the input, so required fields the input
    // type already declares carry over unchanged.
    let carried_fields = match input_type {
        Some(TypeRef::Named(input_type_name)) => struct_fields_by_name.get(input_type_name),
        _ => None,
    };

    let missing_required = required_fields
        .iter()
        .filter(|field| !provided_fields.contains(*field))
        .filter(|field| !carried_fields.is_some_and(|fields| fields.contains(*field)))
        .cloned()
        .collect::<Vec<_>>();

    if !missing_required.is_empty() {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}: output type '{}' missing required fields in literal state patches: {}",
            def_name,
            pipeline_idx,
            output_type_name,
            missing_required.join(", ")
        )));
    }

    Ok(())
}

fn verify_known_type_refs(
    hir: &HirProgram,
    known_type_names: &HashSet<String>,
    imported_type_namespaces: &HashSet<String>,
) -> Result<(), GraphemeError> {
    for struct_def in &hir.struct_defs {
        for field in &struct_def.fields {
            verify_type_ref_known(
                &field.type_ref,
                known_type_names,
                imported_type_namespaces,
                &format!("struct '{}' field '{}'", struct_def.name, field.name),
            )?;
        }
    }

    for enum_def in &hir.enum_defs {
        for variant in &enum_def.variants {
            match &variant.kind {
                crate::ast::EnumVariantKind::Unit => {}
                crate::ast::EnumVariantKind::Tuple(elems) => {
                    for (idx, elem) in elems.iter().enumerate() {
                        verify_type_ref_known(
                            elem,
                            known_type_names,
                            imported_type_namespaces,
                            &format!(
                                "enum '{}' variant '{}'.{}",
                                enum_def.name, variant.name, idx
                            ),
                        )?;
                    }
                }
                crate::ast::EnumVariantKind::Record(fields) => {
                    for field in fields {
                        verify_type_ref_known(
                            &field.type_ref,
                            known_type_names,
                            imported_type_namespaces,
                            &format!(
                                "enum '{}' variant '{}' field '{}'",
                                enum_def.name, variant.name, field.name
                            ),
                        )?;
                    }
                }
            }
        }
    }

    for error_def in &hir.error_defs {
        for field in &error_def.fields {
            verify_type_ref_known(
                &field.type_ref,
                known_type_names,
                imported_type_namespaces,
                &format!("error '{}' field '{}'", error_def.name, field.name),
            )?;
        }
    }

    for def in &hir.executable_defs {
        if let Some(input_type) = def.input_type.as_ref() {
            verify_type_ref_known(
                input_type,
                known_type_names,
                imported_type_namespaces,
                &format!("definition '{}' input type", def.name),
            )?;
        }

        if let Some(output_type) = def.output_type.as_ref() {
            verify_type_ref_known(
                output_type,
                known_type_names,
                imported_type_namespaces,
                &format!("definition '{}' output type", def.name),
            )?;
        }
    }

    Ok(())
}

fn verify_type_ref_known(
    type_ref: &TypeRef,
    known_type_names: &HashSet<String>,
    imported_type_namespaces: &HashSet<String>,
    context: &str,
) -> Result<(), GraphemeError> {
    match type_ref {
        TypeRef::Named(name) => {
            if let Some((namespace, _type_name)) = name.split_once("::") {
                if imported_type_namespaces.contains(namespace) {
                    return Ok(());
                }

                return Err(GraphemeError::type_error(format!(
                    "{} references unknown type namespace '{}'",
                    context, namespace
                )));
            }

            if !known_type_names.contains(name) {
                return Err(GraphemeError::type_error(format!(
                    "{} references unknown type '{}'",
                    context, name
                )));
            }
        }
        TypeRef::List(inner)
        | TypeRef::Optional(inner)
        | TypeRef::Set(inner)
        | TypeRef::Ref(inner) => {
            verify_type_ref_known(inner, known_type_names, imported_type_namespaces, context)?
        }
        TypeRef::Map(k, v) => {
            verify_type_ref_known(k, known_type_names, imported_type_namespaces, context)?;
            verify_type_ref_known(v, known_type_names, imported_type_namespaces, context)?;
        }
        TypeRef::Tuple(elems) => {
            for elem in elems {
                verify_type_ref_known(elem, known_type_names, imported_type_namespaces, context)?;
            }
        }
        TypeRef::Scalar(_) => {}
    }

    Ok(())
}

/// Reject direct unguarded recursive cycles in `struct` definitions (RFC-0008 §D.1).
///
/// Cycles through `enum`, `[T]`, `Map<K, V>`, `Set<T>`, or `T?` are allowed because
/// those types provide indirection or an empty/base case. Direct struct fields and
/// tuples `(A, B)` embedded in struct fields do not break cycles.
fn verify_no_infinite_struct_cycles(
    struct_defs: &[super::hir::HirStructDef],
) -> Result<(), GraphemeError> {
    fn collect_direct_struct_deps<'a>(
        type_ref: &'a TypeRef,
        struct_map: &HashMap<&'a str, &'a super::hir::HirStructDef>,
        out: &mut Vec<&'a str>,
    ) {
        match type_ref {
            TypeRef::Named(name) if struct_map.contains_key(name.as_str()) => {
                out.push(name.as_str());
            }
            TypeRef::Tuple(elems) => {
                for elem in elems {
                    collect_direct_struct_deps(elem, struct_map, out);
                }
            }
            _ => {}
        }
    }

    fn dfs<'a>(
        node: &'a str,
        struct_map: &HashMap<&'a str, &'a super::hir::HirStructDef>,
        state: &mut HashMap<&'a str, u8>,
        stack: &mut Vec<&'a str>,
    ) -> Result<(), GraphemeError> {
        state.insert(node, 1);
        stack.push(node);
        if let Some(def) = struct_map.get(node) {
            let mut deps = Vec::new();
            for field in &def.fields {
                if !field.optional {
                    collect_direct_struct_deps(&field.type_ref, struct_map, &mut deps);
                }
            }
            for dep in deps {
                match state.get(dep).copied().unwrap_or(0) {
                    1 => {
                        let start = stack.iter().position(|&s| s == dep).unwrap_or(0);
                        let mut cycle: Vec<&str> = stack[start..].to_vec();
                        cycle.push(dep);
                        return Err(GraphemeError::type_error(format!(
                            "error[infinite_type]: struct '{}' has an infinite recursive cycle ({}); break the cycle with '?', '[T]', 'Map', 'Set', or an 'enum'",
                            dep,
                            cycle.join(" -> ")
                        )));
                    }
                    0 => dfs(dep, struct_map, state, stack)?,
                    _ => {}
                }
            }
        }
        stack.pop();
        state.insert(node, 2);
        Ok(())
    }

    let struct_map: HashMap<&str, &super::hir::HirStructDef> = struct_defs
        .iter()
        .map(|s| (s.name.as_str(), s))
        .collect();
    let mut state: HashMap<&str, u8> = HashMap::new();
    let mut stack = Vec::new();
    for def in struct_defs {
        if state.get(def.name.as_str()).copied().unwrap_or(0) == 0 {
            dfs(def.name.as_str(), &struct_map, &mut state, &mut stack)?;
        }
    }
    Ok(())
}

fn verify_state_machines(
    hir: &HirProgram,
    enum_members_by_name: &HashMap<String, HashSet<String>>,
    unit_enums: &HashSet<String>,
) -> Result<(), GraphemeError> {
    for sm in &hir.state_machines {
        verify_state_machine(sm, enum_members_by_name, unit_enums)?;
    }

    Ok(())
}

fn verify_state_machine(
    sm: &HirStateMachineDef,
    enum_members_by_name: &HashMap<String, HashSet<String>>,
    unit_enums: &HashSet<String>,
) -> Result<(), GraphemeError> {
    let members = enum_members_by_name.get(&sm.enum_name).ok_or_else(|| {
        GraphemeError::type_error(format!(
            "state_machine '{}' references unknown enum '{}'",
            sm.name, sm.enum_name
        ))
    })?;
    if !unit_enums.contains(&sm.enum_name) {
        return Err(GraphemeError::type_error(format!(
            "state_machine '{}' references payload enum '{}'; state_machine requires a unit-only enum",
            sm.name, sm.enum_name
        )));
    }

    let terminal_set = sm.terminals.iter().cloned().collect::<HashSet<_>>();
    for terminal in &sm.terminals {
        if !members.contains(terminal) {
            return Err(GraphemeError::type_error(format!(
                "state_machine '{}' terminal '{}' is not a member of enum '{}'",
                sm.name, terminal, sm.enum_name
            )));
        }
    }

    let mut transition_pairs = HashSet::new();
    let mut outgoing = HashMap::<String, HashSet<String>>::new();
    for t in &sm.transitions {
        if !members.contains(&t.from) {
            return Err(GraphemeError::type_error(format!(
                "state_machine '{}' transition from '{}' is not a member of enum '{}'",
                sm.name, t.from, sm.enum_name
            )));
        }
        if !members.contains(&t.to) {
            return Err(GraphemeError::type_error(format!(
                "state_machine '{}' transition to '{}' is not a member of enum '{}'",
                sm.name, t.to, sm.enum_name
            )));
        }
        if terminal_set.contains(&t.from) {
            return Err(GraphemeError::type_error(format!(
                "state_machine '{}' transition '{}' -> '{}' is invalid: terminals cannot have outgoing transitions",
                sm.name, t.from, t.to
            )));
        }

        if !transition_pairs.insert((t.from.clone(), t.to.clone())) {
            return Err(GraphemeError::type_error(format!(
                "state_machine '{}' has duplicate transition '{} -> {}'",
                sm.name, t.from, t.to
            )));
        }

        outgoing
            .entry(t.from.clone())
            .or_default()
            .insert(t.to.clone());
    }

    let mut missing = members
        .iter()
        .filter(|m| !terminal_set.contains(*m) && !outgoing.contains_key(*m))
        .cloned()
        .collect::<Vec<_>>();

    if !missing.is_empty() {
        missing.sort();
        return Err(GraphemeError::type_error(format!(
            "state_machine '{}' non-terminal states without outgoing transitions: {}",
            sm.name,
            missing.join(", ")
        )));
    }

    Ok(())
}

fn index_state_machines_by_enum(
    state_machines: &[HirStateMachineDef],
) -> Result<HashMap<String, HirStateMachineDef>, GraphemeError> {
    let mut out = HashMap::new();
    for sm in state_machines {
        if let Some(existing) = out.insert(sm.enum_name.clone(), sm.clone()) {
            return Err(GraphemeError::type_error(format!(
                "multiple state_machines declared for enum '{}': '{}' and '{}'",
                sm.enum_name, existing.name, sm.name
            )));
        }
    }
    Ok(out)
}

fn verify_state_machine_transitions_in_pipeline(
    def_name: &str,
    pipeline_idx: usize,
    steps: &[HirStep],
    input_type: Option<&TypeRef>,
    struct_field_types_by_name: &HashMap<String, HashMap<String, TypeRef>>,
    enum_members_by_name: &HashMap<String, HashSet<String>>,
    state_machines_by_enum: &HashMap<String, HirStateMachineDef>,
) -> Result<(), GraphemeError> {
    let Some(TypeRef::Named(input_type_name)) = input_type else {
        return Ok(());
    };

    let Some(field_types) = struct_field_types_by_name.get(input_type_name) else {
        return Ok(());
    };

    let mut field_context = HashMap::<String, (&HirStateMachineDef, &HashSet<String>)>::new();
    for (field_name, type_ref) in field_types {
        let TypeRef::Named(enum_name) = type_ref else {
            continue;
        };

        let Some(sm) = state_machines_by_enum.get(enum_name) else {
            continue;
        };
        let Some(members) = enum_members_by_name.get(enum_name) else {
            continue;
        };

        field_context.insert(field_name.clone(), (sm, members));
    }

    if field_context.is_empty() {
        return Ok(());
    }

    let mut last_literal_state = HashMap::<String, String>::new();

    for (step_idx, step) in steps.iter().enumerate() {
        let Some(module) = step.module.as_deref() else {
            continue;
        };

        if !module.eq_ignore_ascii_case("core") {
            continue;
        }

        let Some(args_obj) = step.args.as_object() else {
            continue;
        };

        let literal_patch = match step.op.as_str() {
            "merge" => args_obj.get("right").and_then(|v| v.as_object()),
            "set_fields" => args_obj.get("fields").and_then(|v| v.as_object()),
            _ => None,
        };

        let Some(literal_patch) = literal_patch else {
            continue;
        };

        for (field, value) in literal_patch {
            let Some((sm, members)) = field_context.get(field) else {
                continue;
            };

            let Some(next_state) = parse_literal_member(value) else {
                // Dynamic values cannot be statically transition-checked.
                continue;
            };

            if !members.contains(next_state) {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}', pipeline {}, step {}: field '{}' assigns unknown enum member '{}' for enum '{}'",
                    def_name, pipeline_idx, step_idx, field, next_state, sm.enum_name
                )));
            }

            if let Some(prev_state) = last_literal_state.get(field) {
                if prev_state == next_state {
                    continue;
                }

                if sm.terminals.iter().any(|t| t == prev_state) {
                    return Err(GraphemeError::type_error(format!(
                        "definition '{}', pipeline {}, step {}: invalid transition for field '{}' from terminal state '{}' to '{}' in state_machine '{}'",
                        def_name, pipeline_idx, step_idx, field, prev_state, next_state, sm.name
                    )));
                }

                let allowed = sm
                    .transitions
                    .iter()
                    .any(|t| t.from == *prev_state && t.to == next_state);
                if !allowed {
                    return Err(GraphemeError::type_error(format!(
                        "definition '{}', pipeline {}, step {}: invalid transition for field '{}' from '{}' to '{}' in state_machine '{}'",
                        def_name, pipeline_idx, step_idx, field, prev_state, next_state, sm.name
                    )));
                }
            }

            last_literal_state.insert(field.clone(), next_state.to_string());
        }
    }

    Ok(())
}

fn parse_literal_member(value: &JsonValue) -> Option<&str> {
    if let Some(s) = value.as_str() {
        return Some(s);
    }

    value
        .as_object()
        .and_then(|obj| obj.get("$symbol"))
        .and_then(|v| v.as_str())
}

fn verify_typed_current_field_access(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    step: &HirStep,
    input_type: Option<&TypeRef>,
    struct_fields_by_name: &HashMap<String, HashSet<String>>,
) -> Result<(), GraphemeError> {
    let Some(TypeRef::Named(input_type_name)) = input_type else {
        return Ok(());
    };

    let Some(known_fields) = struct_fields_by_name.get(input_type_name) else {
        return Ok(());
    };

    let mut refs = Vec::new();
    collect_current_field_refs(&step.args, &mut refs);

    for current_ref in refs {
        let state_field = current_ref
            .strip_prefix("state.")
            .or_else(|| current_ref.strip_prefix("current."));

        if let Some(field) = state_field {
            if field.is_empty() {
                continue;
            }

            let root_field = field.split('.').next().unwrap_or(field);
            if !known_fields.contains(root_field) {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}', pipeline {}, step {}: unknown field '$current.{}' for input type '{}'",
                    def_name, pipeline_idx, step_idx, root_field, input_type_name
                )));
            }
        }
    }

    Ok(())
}

fn collect_current_field_refs(value: &JsonValue, out: &mut Vec<String>) {
    match value {
        JsonValue::Object(map) => {
            if let Some(var_ref) = map.get("$var").and_then(|v| v.as_str()) {
                out.push(var_ref.to_string());
            }

            for nested in map.values() {
                collect_current_field_refs(nested, out);
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                collect_current_field_refs(item, out);
            }
        }
        JsonValue::String(text) => {
            collect_current_refs_from_text(text, out);
        }
        _ => {}
    }
}

fn collect_current_refs_from_text(text: &str, out: &mut Vec<String>) {
    for token in
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '$' || c == '_' || c == '.'))
    {
        if token == "$state"
            || token.starts_with("$state.")
            || token == "$current"
            || token.starts_with("$current.")
            || token == "$item"
            || token.starts_with("$item.")
            || token == "$loop"
            || token.starts_with("$loop.")
        {
            out.push(token.trim_start_matches('$').to_string());
        }
    }
}

fn verify_recursive_directive(def: &super::hir::HirExecutable) -> Result<(), GraphemeError> {
    if def.recursive_directive_count == 0 {
        return Ok(());
    }

    if def.recursive_directive_count > 1 {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': multiple @recursive directives are not allowed",
            def.name
        )));
    }

    if !matches!(def.kind, HirExecutableKind::Fragment) {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @recursive is only allowed on iterator definitions",
            def.name
        )));
    }

    let args = def
        .recursive_args
        .as_ref()
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @recursive requires named args",
                def.name
            ))
        })?;

    for key in args.keys() {
        if key != "max_depth" {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @recursive unknown arg '{}'",
                def.name, key
            )));
        }
    }

    if let Some(max_depth) = args.get("max_depth") {
        let value = max_depth.as_i64().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @recursive max_depth must be an integer",
                def.name
            ))
        })?;

        if value < 1 {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @recursive max_depth must be >= 1",
                def.name
            )));
        }
    }

    Ok(())
}

fn verify_loop_directive(def: &super::hir::HirExecutable) -> Result<(), GraphemeError> {
    if def.loop_directive_count == 0 {
        return Ok(());
    }

    if def.loop_directive_count > 1 {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': multiple @loop directives are not allowed",
            def.name
        )));
    }

    if !matches!(def.kind, HirExecutableKind::Fragment) {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @loop is only allowed on iterator definitions",
            def.name
        )));
    }

    let args = def
        .loop_args
        .as_ref()
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @loop requires named args",
                def.name
            ))
        })?;

    for key in args.keys() {
        if key != "max" && key != "each" && key != "until" && key != "merge" {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @loop unknown arg '{}'",
                def.name, key
            )));
        }
    }

    if let Some(max) = args.get("max") {
        let max_value = max.as_i64().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @loop max must be an integer",
                def.name
            ))
        })?;

        if max_value < 1 {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @loop max must be >= 1",
                def.name
            )));
        }
    }

    if let Some(each) = args.get("each") {
        let selector = loop_each_selector(each).ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @loop each must be a string or variable reference",
                def.name
            ))
        })?;

        if selector.trim().is_empty() {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @loop each cannot be empty",
                def.name
            )));
        }

        if selector != "$state"
            && !selector.starts_with("$state.")
            && selector != "$current"
            && !selector.starts_with("$current.")
        {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @loop each must start with '$state'",
                def.name
            )));
        }
    }

    if let Some(until) = args.get("until") {
        let until_obj = until.as_object().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @loop until must be an object",
                def.name
            ))
        })?;

        for key in until_obj.keys() {
            if key != "field" && key != "eq" {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}': @loop until unknown field '{}'",
                    def.name, key
                )));
            }
        }

        let field = until_obj
            .get("field")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                GraphemeError::type_error(format!(
                    "definition '{}': @loop until.field must be a string",
                    def.name
                ))
            })?;

        if field.trim().is_empty() {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @loop until.field cannot be empty",
                def.name
            )));
        }

        if !until_obj.contains_key("eq") {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @loop until requires eq",
                def.name
            )));
        }
    }

    if let Some(merge) = args.get("merge") {
        let merge_value = merge.as_str().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @loop merge must be a string",
                def.name
            ))
        })?;

        if merge_value != "replace"
            && merge_value != "append"
            && merge_value != "reduce"
            && merge_value != "none"
        {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @loop merge must be one of replace|append|reduce|none",
                def.name
            )));
        }
    }

    Ok(())
}

fn loop_each_selector(value: &JsonValue) -> Option<String> {
    if let Some(selector) = value.as_str() {
        return Some(selector.to_string());
    }

    value
        .as_object()
        .and_then(|obj| obj.get("$var"))
        .and_then(|v| v.as_str())
        .map(|v| format!("${v}"))
}

fn verify_retry_directive(
    def: &super::hir::HirExecutable,
    executable_names: &HashSet<String>,
) -> Result<(), GraphemeError> {
    if def.retry_directive_count == 0 {
        return Ok(());
    }

    if def.retry_directive_count > 1 {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': multiple @retry directives are not allowed",
            def.name
        )));
    }

    if !matches!(def.kind, HirExecutableKind::Fragment) {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @retry is only allowed on iterator definitions",
            def.name
        )));
    }

    let args = def
        .retry_args
        .as_ref()
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @retry requires named args",
                def.name
            ))
        })?;

    for key in args.keys() {
        if key != "max" && key != "backoff_ms" && key != "on_fail" {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @retry unknown arg '{}'",
                def.name, key
            )));
        }
    }

    let max = args.get("max").and_then(|v| v.as_i64()).ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}': @retry max must be an integer",
            def.name
        ))
    })?;
    if max < 1 {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @retry max must be >= 1",
            def.name
        )));
    }

    if let Some(backoff_ms) = args.get("backoff_ms") {
        let value = backoff_ms.as_i64().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @retry backoff_ms must be an integer",
                def.name
            ))
        })?;
        if value < 0 {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @retry backoff_ms must be >= 0",
                def.name
            )));
        }
    }

    let on_fail = args
        .get("on_fail")
        .and_then(|v| parse_branch_target(Some(v)))
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @retry on_fail must be a target (string or symbol)",
                def.name
            ))
        })?;

    if on_fail != "$return" && !executable_names.contains(&on_fail) {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @retry on_fail target '{}' not found",
            def.name, on_fail
        )));
    }

    Ok(())
}

fn verify_timeout_directive(
    def: &super::hir::HirExecutable,
    executable_names: &HashSet<String>,
) -> Result<(), GraphemeError> {
    if def.timeout_directive_count == 0 {
        return Ok(());
    }

    if def.timeout_directive_count > 1 {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': multiple @timeout directives are not allowed",
            def.name
        )));
    }

    if !matches!(def.kind, HirExecutableKind::Fragment) {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @timeout is only allowed on iterator definitions",
            def.name
        )));
    }

    let args = def
        .timeout_args
        .as_ref()
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @timeout requires named args",
                def.name
            ))
        })?;

    for key in args.keys() {
        if key != "ms" && key != "on_timeout" {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @timeout unknown arg '{}'",
                def.name, key
            )));
        }
    }

    let ms = args.get("ms").and_then(|v| v.as_i64()).ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}': @timeout ms must be an integer",
            def.name
        ))
    })?;
    if ms < 1 {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @timeout ms must be >= 1",
            def.name
        )));
    }

    let on_timeout = args
        .get("on_timeout")
        .and_then(|v| parse_branch_target(Some(v)))
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}': @timeout on_timeout must be a target (string or symbol)",
                def.name
            ))
        })?;

    if on_timeout != "$return" && !executable_names.contains(&on_timeout) {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @timeout on_timeout target '{}' not found",
            def.name, on_timeout
        )));
    }

    Ok(())
}

const RESERVED_PARAM_NAMES: &[&str] = &["state", "current", "item", "loop", "args", "env"];

fn param_label(param: &super::hir::HirParam) -> String {
    if param.bare {
        param.name.clone()
    } else {
        format!("${}", param.name)
    }
}

fn verify_executable_params(def: &super::hir::HirExecutable) -> Result<(), GraphemeError> {
    let mut seen = HashSet::new();
    for param in &def.params {
        if param.name.trim().is_empty() {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': parameter name cannot be empty",
                def.name
            )));
        }
        if RESERVED_PARAM_NAMES
            .iter()
            .any(|reserved| param.name.eq_ignore_ascii_case(reserved))
        {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': parameter '{}' uses reserved name",
                def.name,
                param_label(param)
            )));
        }
        if !seen.insert(param.name.clone()) {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': duplicate parameter '{}'",
                def.name,
                param_label(param)
            )));
        }
        if let Some(default_val) = &param.default
            && default_val.is_null()
            && !crate::types::Type::from_type_ref(&param.type_ref).accepts_none()
        {
            return Err(GraphemeError::type_error(format!(
                "error[type_mismatch]: definition '{}': parameter '{}' expects {}, cannot default to None",
                def.name,
                param_label(param),
                crate::types::type_ref_label(&param.type_ref)
            )));
        }
    }
    Ok(())
}

fn verify_call_step(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    step: &HirStep,
    executable_names: &HashSet<String>,
    executable_by_name: &HashMap<String, &super::hir::HirExecutable>,
    has_recursive_directive: bool,
) -> Result<(), GraphemeError> {
    let Some(module_raw) = step.module.as_deref() else {
        return Ok(());
    };

    if !module_raw.eq_ignore_ascii_case("call") {
        return Ok(());
    }

    if !executable_names.contains(&step.op) {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: unknown call target '{}'",
            def_name, pipeline_idx, step_idx, step.op
        )));
    }

    let args = step.args.as_object().ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: args for call '{}' must be an object",
            def_name, pipeline_idx, step_idx, step.op
        ))
    })?;

    let callee_params = executable_by_name
        .get(&step.op)
        .map(|executable| executable.params.as_slice())
        .unwrap_or(&[]);
    let callee_param_names = callee_params
        .iter()
        .map(|param| param.name.as_str())
        .collect::<HashSet<_>>();

    for arg_name in args.keys() {
        if arg_name == "max_depth" || callee_param_names.contains(arg_name.as_str()) {
            continue;
        }
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: unknown call arg '{}' for target '{}'",
            def_name, pipeline_idx, step_idx, arg_name, step.op
        )));
    }

    for param in callee_params {
        if param.required && !args.contains_key(&param.name) {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: call '{}' missing required arg '{}'",
                def_name, pipeline_idx, step_idx, step.op, param.name
            )));
        }
    }

    if let Some(max_depth) = args.get("max_depth")
        && !is_variable_placeholder(max_depth)
    {
        let value = max_depth.as_i64().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: call '{}': max_depth must be an integer",
                def_name, pipeline_idx, step_idx, step.op
            ))
        })?;

        if value < 1 {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: call '{}': max_depth must be >= 1",
                def_name, pipeline_idx, step_idx, step.op
            )));
        }
    }

    if step.op == def_name && !args.contains_key("max_depth") && !has_recursive_directive {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: self-recursive call requires max_depth",
            def_name, pipeline_idx, step_idx
        )));
    }

    Ok(())
}

fn verify_step_types(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    step: &HirStep,
    capability_catalog: &crate::CapabilityCatalog,
    current_pipeline_type: Option<&(ArgType, Option<(String, String)>)>,
) -> Result<(), GraphemeError> {
    let Some(module_raw) = step.module.as_deref() else {
        return Ok(());
    };

    // Runtime control ops introduced by RFC-0004 lowering (not capability catalog ops).
    if module_raw.eq_ignore_ascii_case("runtime")
        && matches!(step.op.as_str(), "using_enter" | "using_exit")
    {
        return Ok(());
    }

    let module = module_raw.to_lowercase();
    let expected_args: Vec<(&str, ArgType, bool)> =
        if let Some(spec) = find_op_spec(&module, &step.op) {
            spec.args
                .iter()
                .map(|arg| (arg.name, arg.ty, arg.required))
                .collect()
        } else if let Some(ext_spec) = capability_catalog.find_op(&module, &step.op) {
            ext_spec
                .args
                .iter()
                .map(|arg| (arg.name.as_str(), arg.ty, arg.required))
                .collect()
        } else {
            let module_known = op_specs().iter().any(|spec| spec.module == module)
                || capability_catalog.has_module(&module);
            if module_known {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}', pipeline {}, step {}: unknown op '{}.{}'",
                    def_name, pipeline_idx, step_idx, module_raw, step.op
                )));
            }

            return Ok(());
        };

    let args = step.args.as_object().ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: args for '{}.{}' must be an object",
            def_name, pipeline_idx, step_idx, module_raw, step.op
        ))
    })?;

    for (arg_name, arg_ty, required) in &expected_args {
        match args.get(*arg_name) {
            Some(value) => {
                if is_variable_placeholder(value) {
                    // Check direct `$current` argument against the previous step's inferred return type
                    // (except `core.echo` / `core.tap` which intentionally stringify any value).
                    if is_exact_current_placeholder(value)
                        && !(module == "core" && matches!(step.op.as_str(), "echo" | "tap"))
                        && let Some((actual_ty, prev_op)) = current_pipeline_type
                        && *actual_ty != ArgType::Any
                        && *arg_ty != ArgType::Any
                        && *actual_ty != *arg_ty
                    {
                        let prev_label = prev_op
                            .as_ref()
                            .map(|(m, o)| format!(" from '{m}.{o}'"))
                            .unwrap_or_default();
                        let hint = if *actual_ty == ArgType::Array
                            && *arg_ty == ArgType::String
                            && find_op_spec(&module, &step.op)
                                .is_some_and(|s| s.effect == SignatureEffect::Pure)
                        {
                            format!(
                                "\nhelp: use `core.map(op: \"{}.{}\")` to transform each array element",
                                module, step.op
                            )
                        } else {
                            String::new()
                        };
                        return Err(GraphemeError::type_error(format!(
                            "definition '{}', pipeline {}, step {}: '{}.{}' arg '{}' expected {}, got `$current` ({}{prev_label}){hint}",
                            def_name,
                            pipeline_idx,
                            step_idx,
                            module_raw,
                            step.op,
                            arg_name,
                            arg_type_label(*arg_ty),
                            arg_type_label(*actual_ty),
                        )));
                    }
                    continue;
                }

                if !value_matches_arg_type(value, *arg_ty) {
                    return Err(GraphemeError::type_error(format!(
                        "definition '{}', pipeline {}, step {}: '{}.{}' arg '{}' expected {}, got {}",
                        def_name,
                        pipeline_idx,
                        step_idx,
                        module_raw,
                        step.op,
                        arg_name,
                        arg_type_label(*arg_ty),
                        json_type_label(value)
                    )));
                }
            }
            None => {
                if *required {
                    return Err(GraphemeError::type_error(format!(
                        "definition '{}', pipeline {}, step {}: '{}.{}' missing required arg '{}'",
                        def_name, pipeline_idx, step_idx, module_raw, step.op, arg_name
                    )));
                }
            }
        }
    }

    let mut allowed_args = expected_args
        .iter()
        .map(|(name, _, _)| *name)
        .collect::<Vec<_>>();
    allowed_args.sort_unstable();
    for arg_name in args.keys() {
        if !allowed_args.contains(&arg_name.as_str()) {
            let allowed_display = if allowed_args.is_empty() {
                "<none>".to_string()
            } else {
                allowed_args.join(", ")
            };

            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: unknown arg '{}' for '{}.{}' (allowed: {})",
                def_name, pipeline_idx, step_idx, arg_name, module_raw, step.op, allowed_display
            )));
        }
    }

    // Validate `core.map(op: "module.op")` statically so typos and non-pure ops fail at compile time.
    if module == "core"
        && step.op == "map"
        && let Some(op_ref) = args.get("op").and_then(|v| v.as_str())
        && !op_ref.starts_with('$')
    {
        let Some((target_mod_raw, target_op)) = op_ref.split_once('.') else {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: core.map arg 'op' must be in 'module.op' form (got '{}')",
                def_name, pipeline_idx, step_idx, op_ref
            )));
        };
        let target_mod = target_mod_raw.to_ascii_lowercase();
        if target_mod == "core" && target_op == "map" {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: core.map cannot recursively invoke 'core.map'",
                def_name, pipeline_idx, step_idx
            )));
        }
        let Some(target_spec) = find_op_spec(&target_mod, target_op) else {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: core.map unknown op '{}'",
                def_name, pipeline_idx, step_idx, op_ref
            )));
        };
        if target_spec.effect != SignatureEffect::Pure {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: core.map op '{}' is not pure (effect: {:?}); use an iterator @loop for effectful operations",
                def_name, pipeline_idx, step_idx, op_ref, target_spec.effect
            )));
        }
    }

    // Validate piped `__input` compatibility when an op relies on the previous pipeline step's value.
    verify_piped_input_type(
        def_name,
        pipeline_idx,
        step_idx,
        module_raw,
        &module,
        &step.op,
        args,
        current_pipeline_type,
    )?;

    Ok(())
}

fn is_exact_current_placeholder(value: &JsonValue) -> bool {
    value.as_str() == Some("$current")
        || value
            .as_object()
            .and_then(|map| map.get("$var"))
            .and_then(|v| v.as_str())
            == Some("current")
}

#[allow(clippy::too_many_arguments)]
fn verify_piped_input_type(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    module_raw: &str,
    module: &str,
    op: &str,
    args: &serde_json::Map<String, JsonValue>,
    current_pipeline_type: Option<&(ArgType, Option<(String, String)>)>,
) -> Result<(), GraphemeError> {
    let Some((primary_arg, expected_ty)) = op_piped_input_type(module, op) else {
        return Ok(());
    };
    let Some((actual_ty, prev_op)) = current_pipeline_type else {
        return Ok(());
    };
    if *actual_ty == ArgType::Any || expected_ty == ArgType::Any {
        return Ok(());
    }

    // If the caller supplied the primary input argument (or an accepted alias), `__input` is not used.
    let explicit_keys: &[&str] = match expected_ty {
        ArgType::String => &[primary_arg, "text", "value", "url", "query", "html", "input"],
        ArgType::Array => &[primary_arg, "items", "input"],
        ArgType::Object => &[primary_arg, "input", "left"],
        _ => &[primary_arg],
    };
    if explicit_keys.iter().any(|k| args.contains_key(*k)) {
        return Ok(());
    }

    // Text-accepting ops (`json.parse`, `core.trim`, `url.*`, `encode.*`, `regex.*`) unwrap
    // `{ text | body | message | url | query | value }` from piped objects at runtime.
    if expected_ty == ArgType::String && *actual_ty == ArgType::Object {
        let has_text_field = match prev_op {
            Some((pm, po)) => match op_output_object_fields(pm, po) {
                Some(fields) => {
                    fields.is_empty()
                        || fields.iter().any(|f| {
                            matches!(
                                f.name,
                                "text" | "body" | "message" | "url" | "query" | "value"
                            )
                        })
                }
                None => true,
            },
            None => true,
        };
        if has_text_field {
            return Ok(());
        }
    }

    if *actual_ty == expected_ty {
        return Ok(());
    }

    let prev_desc = prev_op
        .as_ref()
        .map(|(m, o)| format!("previous step '{m}.{o}' returns {}", arg_type_label(*actual_ty)))
        .unwrap_or_else(|| format!("piped value has type {}", arg_type_label(*actual_ty)));
    let hint = if *actual_ty == ArgType::Array
        && expected_ty == ArgType::String
        && find_op_spec(module, op).is_some_and(|s| s.effect == SignatureEffect::Pure)
    {
        format!(
            "\nhelp: use `core.map(op: \"{}.{}\")` to transform each element, or pass `{}:` explicitly",
            module, op, primary_arg
        )
    } else {
        format!("\nhelp: pass `{primary_arg}:` explicitly or transform the piped value first")
    };

    Err(GraphemeError::type_error(format!(
        "definition '{}', pipeline {}, step {}: '{}.{}' expects piped {}, but {}{}",
        def_name,
        pipeline_idx,
        step_idx,
        module_raw,
        op,
        arg_type_label(expected_ty),
        prev_desc,
        hint
    )))
}

fn type_ref_to_arg_type(
    ty: &TypeRef,
    struct_fields_by_name: &HashMap<String, HashSet<String>>,
) -> Option<ArgType> {
    match ty {
        TypeRef::Scalar(crate::ast::ScalarKind::String | crate::ast::ScalarKind::Char) => {
            Some(ArgType::String)
        }
        TypeRef::Scalar(crate::ast::ScalarKind::Int | crate::ast::ScalarKind::Float) => {
            Some(ArgType::Number)
        }
        TypeRef::Scalar(crate::ast::ScalarKind::Bool) => Some(ArgType::Boolean),
        TypeRef::Scalar(crate::ast::ScalarKind::Bytes) => Some(ArgType::Object),
        TypeRef::Scalar(
            crate::ast::ScalarKind::Any
            | crate::ast::ScalarKind::Json
            | crate::ast::ScalarKind::None,
        )
        | TypeRef::Optional(_) => None,
        TypeRef::Ref(inner) => type_ref_to_arg_type(inner, struct_fields_by_name),
        TypeRef::List(_) | TypeRef::Set(_) | TypeRef::Tuple(_) => Some(ArgType::Array),
        TypeRef::Map(k, _) => {
            if matches!(k.as_ref(), TypeRef::Scalar(crate::ast::ScalarKind::String)) {
                Some(ArgType::Object)
            } else {
                Some(ArgType::Array)
            }
        }
        TypeRef::Named(name) => {
            if name.contains("::") || struct_fields_by_name.contains_key(name) {
                Some(ArgType::Object)
            } else {
                match name.as_str() {
                    "String" => Some(ArgType::String),
                    "Int" | "Float" => Some(ArgType::Number),
                    "Bool" => Some(ArgType::Boolean),
                    "Object" => Some(ArgType::Object),
                    "List" => Some(ArgType::Array),
                    _ => None,
                }
            }
        }
    }
}

fn next_pipeline_type(
    step: &HirStep,
    current: Option<(ArgType, Option<(String, String)>)>,
    executable_by_name: &HashMap<String, &HirExecutable>,
    struct_fields_by_name: &HashMap<String, HashSet<String>>,
) -> Option<(ArgType, Option<(String, String)>)> {
    if let Some(module_raw) = step.module.as_deref() {
        let module = module_raw.to_ascii_lowercase();
        if module == "runtime" {
            return current;
        }
        if module == "flow" {
            return None;
        }
        if module == "core" && matches!(step.op.as_str(), "tap" | "assert") {
            return current;
        }
        if module == "core"
            && step.op == "value"
            && let Some(val) = step.args.get("value")
            && !is_variable_placeholder(val)
        {
            let inferred = match val {
                JsonValue::String(_) => ArgType::String,
                JsonValue::Number(_) => ArgType::Number,
                JsonValue::Bool(_) => ArgType::Boolean,
                JsonValue::Array(_) => ArgType::Array,
                JsonValue::Object(_) => ArgType::Object,
                JsonValue::Null => ArgType::Any,
            };
            return Some((inferred, Some((module, step.op.clone()))));
        }
        if find_op_spec(&module, &step.op).is_some() {
            let ret = op_return_type(&module, &step.op);
            return Some((ret, Some((module, step.op.clone()))));
        }
        return None;
    }

    // No module: either `set { ... }`, struct constructor, or user executable call.
    if step.op == "set" || struct_fields_by_name.contains_key(&step.op) {
        return Some((ArgType::Object, None));
    }
    if let Some(callee) = executable_by_name.get(&step.op) {
        return callee
            .output_type
            .as_ref()
            .and_then(|ty| type_ref_to_arg_type(ty, struct_fields_by_name))
            .map(|ty| (ty, None));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn verify_flow_branch_step(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    step: &HirStep,
    executable_names: &HashSet<String>,
    executable_by_name: &HashMap<String, &HirExecutable>,
    input_type: Option<&TypeRef>,
    struct_field_types_by_name: &HashMap<String, HashMap<String, TypeRef>>,
    enum_members_by_name: &HashMap<String, HashSet<String>>,
    state_machines_by_enum: &HashMap<String, HirStateMachineDef>,
) -> Result<(), GraphemeError> {
    let Some(module_raw) = step.module.as_deref() else {
        return Ok(());
    };

    if !module_raw.eq_ignore_ascii_case("flow") || step.op != "branch" {
        return Ok(());
    }

    let args = step.args.as_object().ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: args for 'flow.branch' must be an object",
            def_name, pipeline_idx, step_idx
        ))
    })?;

    for arg_name in args.keys() {
        if arg_name != "when" && arg_name != "then" && arg_name != "else" && arg_name != "max_depth"
        {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: unknown arg '{}' for flow.branch",
                def_name, pipeline_idx, step_idx, arg_name
            )));
        }
    }

    let when = args
        .get("when")
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.branch requires object arg 'when'",
                def_name, pipeline_idx, step_idx
            ))
        })?;

    let field = when.get("field").and_then(|v| v.as_str()).ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.branch when.field must be a string",
            def_name, pipeline_idx, step_idx
        ))
    })?;

    if field.trim().is_empty() {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.branch when.field cannot be empty",
            def_name, pipeline_idx, step_idx
        )));
    }

    let comparator_keys = ["eq", "gt", "gte", "lt", "lte"];
    let provided = comparator_keys
        .iter()
        .filter_map(|key| when.get(*key).map(|value| (*key, value)))
        .collect::<Vec<_>>();

    if provided.len() != 1 {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.branch when requires exactly one comparator: eq|gt|gte|lt|lte",
            def_name, pipeline_idx, step_idx
        )));
    }

    let (cmp_key, cmp_value) = provided[0];
    let mut enum_context: Option<(String, String)> = None;

    if let Some(enum_name) = resolve_enum_name_for_when_field(
        field,
        input_type,
        struct_field_types_by_name,
        enum_members_by_name,
    ) {
        enum_context = Some((strip_scope_prefix(field).to_string(), enum_name.clone()));
        if cmp_key != "eq" {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: enum field '{}' only supports eq comparator",
                def_name, pipeline_idx, step_idx, field
            )));
        }

        if !is_variable_placeholder(cmp_value) {
            let member = parse_enum_member_value(cmp_value).ok_or_else(|| {
                GraphemeError::type_error(format!(
                    "definition '{}', pipeline {}, step {}: enum field '{}' comparison must use a literal member",
                    def_name, pipeline_idx, step_idx, field
                ))
            })?;

            let members = enum_members_by_name
                .get(&enum_name)
                .expect("enum name resolved from existing enum map");

            if !members.contains(member) {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}', pipeline {}, step {}: unknown enum member '{}' for enum '{}'",
                    def_name, pipeline_idx, step_idx, member, enum_name
                )));
            }
        }
    }

    if matches!(cmp_key, "gt" | "gte" | "lt" | "lte")
        && !is_variable_placeholder(cmp_value)
        && !cmp_value.is_number()
    {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.branch when.{} must be a number or variable reference",
            def_name, pipeline_idx, step_idx, cmp_key
        )));
    }

    let then_target = parse_branch_target(args.get("then")).ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.branch then must be a target (string or symbol)",
            def_name, pipeline_idx, step_idx
        ))
    })?;

    verify_branch_target(
        def_name,
        pipeline_idx,
        step_idx,
        "then",
        &then_target,
        executable_names,
    )?;

    if let Some((enum_field, enum_name)) = enum_context.as_ref()
        && let Some(sm) = state_machines_by_enum.get(enum_name)
        && let Some(from_state) = parse_enum_member_value(cmp_value)
    {
        verify_branch_target_transition_from_status(
            def_name,
            pipeline_idx,
            step_idx,
            &then_target,
            enum_field,
            from_state,
            sm,
            executable_by_name,
        )?;
    }

    if let Some(else_value) = args.get("else") {
        let else_target = parse_branch_target(Some(else_value)).ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.branch else must be a target (string or symbol)",
                def_name, pipeline_idx, step_idx
            ))
        })?;
        verify_branch_target(
            def_name,
            pipeline_idx,
            step_idx,
            "else",
            &else_target,
            executable_names,
        )?;
    }

    if let Some(max_depth) = args.get("max_depth") {
        let value = max_depth.as_i64().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.branch max_depth must be an integer",
                def_name, pipeline_idx, step_idx
            ))
        })?;
        if value < 1 {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.branch max_depth must be >= 1",
                def_name, pipeline_idx, step_idx
            )));
        }
    }

    Ok(())
}

fn verify_branch_target(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    label: &str,
    target: &str,
    executable_names: &HashSet<String>,
) -> Result<(), GraphemeError> {
    if target == "$return" {
        return Ok(());
    }

    if executable_names.contains(target) {
        return Ok(());
    }

    Err(GraphemeError::type_error(format!(
        "definition '{}', pipeline {}, step {}: flow.branch {} target '{}' not found",
        def_name, pipeline_idx, step_idx, label, target
    )))
}

#[allow(clippy::too_many_arguments)]
fn verify_flow_match_step(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    step: &HirStep,
    executable_names: &HashSet<String>,
    executable_by_name: &HashMap<String, &HirExecutable>,
    input_type: Option<&TypeRef>,
    struct_field_types_by_name: &HashMap<String, HashMap<String, TypeRef>>,
    enum_members_by_name: &HashMap<String, HashSet<String>>,
    state_machines_by_enum: &HashMap<String, HirStateMachineDef>,
) -> Result<(), GraphemeError> {
    let Some(module_raw) = step.module.as_deref() else {
        return Ok(());
    };

    if !module_raw.eq_ignore_ascii_case("flow") || step.op != "match" {
        return Ok(());
    }

    let args = step.args.as_object().ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: args for 'flow.match' must be an object",
            def_name, pipeline_idx, step_idx
        ))
    })?;

    for arg_name in args.keys() {
        if arg_name != "field"
            && arg_name != "cases"
            && arg_name != "default"
            && arg_name != "max_depth"
        {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: unknown arg '{}' for flow.match",
                def_name, pipeline_idx, step_idx, arg_name
            )));
        }
    }

    let field = args.get("field").and_then(|v| v.as_str()).ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.match field must be a string",
            def_name, pipeline_idx, step_idx
        ))
    })?;

    if field.trim().is_empty() {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.match field cannot be empty",
            def_name, pipeline_idx, step_idx
        )));
    }

    let cases = args
        .get("cases")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.match cases must be an array",
                def_name, pipeline_idx, step_idx
            ))
        })?;

    if cases.is_empty() {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.match requires at least one case",
            def_name, pipeline_idx, step_idx
        )));
    }

    let default_target = args.get("default").ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: flow.match requires default target",
            def_name, pipeline_idx, step_idx
        ))
    })?;

    let enum_name = resolve_enum_name_for_when_field(
        field,
        input_type,
        struct_field_types_by_name,
        enum_members_by_name,
    );
    let enum_field = strip_scope_prefix(field).to_string();

    for (case_idx, case) in cases.iter().enumerate() {
        let case_obj = case.as_object().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.match case {} must be an object",
                def_name, pipeline_idx, step_idx, case_idx
            ))
        })?;

        for key in case_obj.keys() {
            if key != "eq" && key != "then" {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}', pipeline {}, step {}: flow.match case {} unknown key '{}'",
                    def_name, pipeline_idx, step_idx, case_idx, key
                )));
            }
        }

        let eq_value = case_obj.get("eq").ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.match case {} missing eq",
                def_name, pipeline_idx, step_idx, case_idx
            ))
        })?;

        let transition_from_state = if let Some(enum_name) = enum_name.as_ref() {
            if is_variable_placeholder(eq_value) {
                None
            } else {
                let member = parse_enum_member_value(eq_value).ok_or_else(|| {
                    GraphemeError::type_error(format!(
                        "definition '{}', pipeline {}, step {}: enum field '{}' match case {} must use a literal member",
                        def_name, pipeline_idx, step_idx, field, case_idx
                    ))
                })?;

                let members = enum_members_by_name
                    .get(enum_name)
                    .expect("enum name resolved from existing enum map");
                if !members.contains(member) {
                    return Err(GraphemeError::type_error(format!(
                        "definition '{}', pipeline {}, step {}: unknown enum member '{}' for enum '{}'",
                        def_name, pipeline_idx, step_idx, member, enum_name
                    )));
                }

                Some(member.to_string())
            }
        } else {
            None
        };

        let then_target = case_obj.get("then").ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.match case {} missing then target",
                def_name, pipeline_idx, step_idx, case_idx
            ))
        })?;

        verify_match_target_value(
            def_name,
            pipeline_idx,
            step_idx,
            then_target,
            executable_names,
            executable_by_name,
            transition_from_state.as_deref(),
            enum_name.as_deref(),
            &enum_field,
            state_machines_by_enum,
        )?;
    }

    verify_match_target_value(
        def_name,
        pipeline_idx,
        step_idx,
        default_target,
        executable_names,
        executable_by_name,
        None,
        enum_name.as_deref(),
        &enum_field,
        state_machines_by_enum,
    )?;

    if let Some(max_depth) = args.get("max_depth") {
        let value = max_depth.as_i64().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.match max_depth must be an integer",
                def_name, pipeline_idx, step_idx
            ))
        })?;
        if value < 1 {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.match max_depth must be >= 1",
                def_name, pipeline_idx, step_idx
            )));
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn verify_match_target_value(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    value: &JsonValue,
    executable_names: &HashSet<String>,
    executable_by_name: &HashMap<String, &HirExecutable>,
    transition_from_state: Option<&str>,
    enum_name: Option<&str>,
    enum_field: &str,
    state_machines_by_enum: &HashMap<String, HirStateMachineDef>,
) -> Result<(), GraphemeError> {
    if let Some(target) = parse_branch_target(Some(value)) {
        verify_match_target_exists(def_name, pipeline_idx, step_idx, &target, executable_names)?;

        if let (Some(from_state), Some(enum_name)) = (transition_from_state, enum_name)
            && let Some(sm) = state_machines_by_enum.get(enum_name)
        {
            verify_branch_target_transition_from_status(
                def_name,
                pipeline_idx,
                step_idx,
                &target,
                enum_field,
                from_state,
                sm,
                executable_by_name,
            )?;
        }

        return Ok(());
    }

    let nested = value
        .as_object()
        .and_then(|obj| obj.get("$match"))
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: flow.match target must be a symbol target or nested match",
                def_name, pipeline_idx, step_idx
            ))
        })?;

    for key in nested.keys() {
        if key != "field" && key != "cases" && key != "default" {
            return Err(GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: nested match unknown key '{}'",
                def_name, pipeline_idx, step_idx, key
            )));
        }
    }

    let field = nested
        .get("field")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: nested match field must be a string",
                def_name, pipeline_idx, step_idx
            ))
        })?;

    if field.trim().is_empty() {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: nested match field cannot be empty",
            def_name, pipeline_idx, step_idx
        )));
    }

    let cases = nested
        .get("cases")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: nested match cases must be an array",
                def_name, pipeline_idx, step_idx
            ))
        })?;

    if cases.is_empty() {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: nested match requires at least one case",
            def_name, pipeline_idx, step_idx
        )));
    }

    for (case_idx, case) in cases.iter().enumerate() {
        let case_obj = case.as_object().ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: nested match case {} must be an object",
                def_name, pipeline_idx, step_idx, case_idx
            ))
        })?;

        let then_target = case_obj.get("then").ok_or_else(|| {
            GraphemeError::type_error(format!(
                "definition '{}', pipeline {}, step {}: nested match case {} missing then target",
                def_name, pipeline_idx, step_idx, case_idx
            ))
        })?;

        verify_match_target_value(
            def_name,
            pipeline_idx,
            step_idx,
            then_target,
            executable_names,
            executable_by_name,
            transition_from_state,
            enum_name,
            enum_field,
            state_machines_by_enum,
        )?;
    }

    let default_target = nested.get("default").ok_or_else(|| {
        GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: nested match missing default target",
            def_name, pipeline_idx, step_idx
        ))
    })?;

    verify_match_target_value(
        def_name,
        pipeline_idx,
        step_idx,
        default_target,
        executable_names,
        executable_by_name,
        transition_from_state,
        enum_name,
        enum_field,
        state_machines_by_enum,
    )
}

fn verify_match_target_exists(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    target: &str,
    executable_names: &HashSet<String>,
) -> Result<(), GraphemeError> {
    if target == "$return" {
        return Ok(());
    }

    if executable_names.contains(target) {
        return Ok(());
    }

    Err(GraphemeError::type_error(format!(
        "definition '{}', pipeline {}, step {}: flow.match target '{}' not found",
        def_name, pipeline_idx, step_idx, target
    )))
}

fn parse_branch_target(value: Option<&JsonValue>) -> Option<String> {
    let value = value?;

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

fn resolve_enum_name_for_when_field(
    field: &str,
    input_type: Option<&TypeRef>,
    struct_field_types_by_name: &HashMap<String, HashMap<String, TypeRef>>,
    enum_members_by_name: &HashMap<String, HashSet<String>>,
) -> Option<String> {
    let TypeRef::Named(input_type_name) = input_type? else {
        return None;
    };

    let field_types = struct_field_types_by_name.get(input_type_name)?;
    let normalized = strip_scope_prefix(field);
    let root_field = normalized.split('.').next().unwrap_or(normalized);
    let TypeRef::Named(field_type_name) = field_types.get(root_field)? else {
        return None;
    };

    if enum_members_by_name.contains_key(field_type_name) {
        Some(field_type_name.clone())
    } else {
        None
    }
}

fn strip_scope_prefix(field: &str) -> &str {
    field
        .strip_prefix("current.")
        .or_else(|| field.strip_prefix("state."))
        .or_else(|| field.strip_prefix("item."))
        .or_else(|| field.strip_prefix("loop."))
        .unwrap_or(field)
}

fn parse_enum_member_value(value: &JsonValue) -> Option<&str> {
    if let Some(member) = value.as_str() {
        return Some(member);
    }

    value
        .as_object()
        .and_then(|map| map.get("$symbol"))
        .and_then(|v| v.as_str())
}

#[allow(clippy::too_many_arguments)]
fn verify_branch_target_transition_from_status(
    def_name: &str,
    pipeline_idx: usize,
    step_idx: usize,
    target: &str,
    enum_field: &str,
    from_state: &str,
    state_machine: &HirStateMachineDef,
    executable_by_name: &HashMap<String, &HirExecutable>,
) -> Result<(), GraphemeError> {
    if target == "$return" {
        return Ok(());
    }

    let Some(target_exec) = executable_by_name.get(target) else {
        // existence is validated elsewhere
        return Ok(());
    };

    let Some(to_state) = first_literal_field_assignment(target_exec, enum_field) else {
        // No literal assignment in target, cannot statically verify path transition.
        return Ok(());
    };

    if to_state == from_state {
        return Ok(());
    }

    if state_machine.terminals.iter().any(|t| t == from_state) {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: branch then target '{}' makes invalid transition for '{}' from terminal '{}' in state_machine '{}'",
            def_name, pipeline_idx, step_idx, target, enum_field, from_state, state_machine.name
        )));
    }

    let allowed = state_machine
        .transitions
        .iter()
        .any(|t| t.from == from_state && t.to == to_state);
    if !allowed {
        return Err(GraphemeError::type_error(format!(
            "definition '{}', pipeline {}, step {}: branch then target '{}' makes invalid transition for '{}' from '{}' to '{}' in state_machine '{}'",
            def_name,
            pipeline_idx,
            step_idx,
            target,
            enum_field,
            from_state,
            to_state,
            state_machine.name
        )));
    }

    Ok(())
}

fn first_literal_field_assignment<'a>(
    executable: &'a HirExecutable,
    field: &str,
) -> Option<&'a str> {
    for pipeline in &executable.pipelines {
        for step in &pipeline.steps {
            let Some(module) = step.module.as_deref() else {
                continue;
            };

            if !module.eq_ignore_ascii_case("core") {
                continue;
            }

            let Some(args_obj) = step.args.as_object() else {
                continue;
            };

            let literal_patch = match step.op.as_str() {
                "merge" => args_obj.get("right").and_then(|v| v.as_object()),
                "set_fields" => args_obj.get("fields").and_then(|v| v.as_object()),
                _ => None,
            };

            let Some(literal_patch) = literal_patch else {
                continue;
            };

            if let Some(value) = literal_patch.get(field)
                && let Some(member) = parse_literal_member(value)
            {
                return Some(member);
            }
        }
    }

    None
}

fn is_variable_placeholder(value: &JsonValue) -> bool {
    if matches!(value, JsonValue::String(s) if s.starts_with('$')) {
        return true;
    }

    value.as_object().is_some_and(|map| {
        map.get("$var").and_then(|v| v.as_str()).is_some()
            || grapheme_artifact::expr::expr_parts(map).is_some()
    })
}

fn value_matches_arg_type(value: &JsonValue, expected: ArgType) -> bool {
    match expected {
        ArgType::String => value.is_string(),
        ArgType::Number => value.is_number(),
        ArgType::Boolean => value.is_boolean(),
        ArgType::Object => value.is_object(),
        ArgType::Array => value.is_array(),
        ArgType::Any => true,
    }
}

fn arg_type_label(expected: ArgType) -> &'static str {
    match expected {
        ArgType::String => "string",
        ArgType::Number => "number",
        ArgType::Boolean => "boolean",
        ArgType::Object => "object",
        ArgType::Array => "array",
        ArgType::Any => "any",
    }
}

fn json_type_label(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "bool",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

pub fn verify_mir(mir: &MirProgram, policy: &CapabilityPolicy) -> Result<(), GraphemeError> {
    if mir.functions.is_empty() {
        return Err(GraphemeError::VerificationError(
            "MIR has no functions".to_string(),
        ));
    }

    for function in &mir.functions {
        if function.blocks.is_empty() {
            return Err(GraphemeError::VerificationError(format!(
                "MIR function '{}' has no blocks",
                function.name
            )));
        }
        verify_mir_ownership(function)?;
    }

    for capability in &mir.capabilities {
        if !policy.is_allowed(capability) {
            return Err(GraphemeError::CapabilityDenied(capability.0.clone()));
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MirSlotState {
    Live,
    Borrowed,
    Moved,
    Dropped,
}

#[derive(Debug, Clone)]
struct ActiveMirBorrow {
    src: u32,
    mode: grapheme_artifact::MirOwnershipMode,
    path: Vec<String>,
}

fn mir_paths_overlap(a: &[String], b: &[String]) -> bool {
    let min_len = a.len().min(b.len());
    a[..min_len] == b[..min_len]
}

fn verify_mir_ownership(function: &grapheme_artifact::MirFunction) -> Result<(), GraphemeError> {
    use grapheme_artifact::{MirInst, MirOwnershipMode};

    for block in &function.blocks {
        let mut slots: HashMap<u32, MirSlotState> = HashMap::new();
        let mut active_borrows: HashMap<u32, ActiveMirBorrow> = HashMap::new();

        // Parameter slots 0..params.len() start live (or borrowed for `ref` params).
        for (idx, param) in function.params.iter().enumerate() {
            let state = if param.is_ref {
                MirSlotState::Borrowed
            } else {
                MirSlotState::Live
            };
            slots.insert(idx as u32, state);
        }

        for inst in &block.instructions {
            match inst {
                MirInst::SlotInit { slot } => {
                    if let Some((borrow_slot, _)) = active_borrows
                        .iter()
                        .find(|(_, b)| b.src == *slot)
                    {
                        return Err(GraphemeError::VerificationError(format!(
                            "error[mir_drop_while_borrowed]: function '{}' re-initializes slot {} while borrow slot {} is active",
                            function.name, slot, borrow_slot
                        )));
                    }
                    slots.insert(*slot, MirSlotState::Live);
                }
                MirInst::Copy { dst, src } => {
                    match slots.get(src).copied() {
                        Some(MirSlotState::Live | MirSlotState::Borrowed) => {}
                        _ => {
                            return Err(GraphemeError::VerificationError(format!(
                                "error[mir_use_after_move]: function '{}' copies from uninitialized or moved slot {}",
                                function.name, src
                            )));
                        }
                    }
                    if let Some((borrow_slot, _)) = active_borrows
                        .iter()
                        .find(|(_, b)| b.src == *src && b.mode == MirOwnershipMode::Mut)
                    {
                        return Err(GraphemeError::VerificationError(format!(
                            "error[mir_aliasing_mut]: function '{}' copies slot {} while mutable borrow slot {} is active",
                            function.name, src, borrow_slot
                        )));
                    }
                    slots.insert(*dst, MirSlotState::Live);
                }
                MirInst::Move { dst, src } => {
                    if slots.get(src).copied() != Some(MirSlotState::Live) {
                        return Err(GraphemeError::VerificationError(format!(
                            "error[mir_use_after_move]: function '{}' moves from uninitialized or moved slot {}",
                            function.name, src
                        )));
                    }
                    if let Some((borrow_slot, _)) =
                        active_borrows.iter().find(|(_, b)| b.src == *src)
                    {
                        return Err(GraphemeError::VerificationError(format!(
                            "error[mir_move_while_borrowed]: function '{}' moves slot {} while borrow slot {} is active",
                            function.name, src, borrow_slot
                        )));
                    }
                    slots.insert(*src, MirSlotState::Moved);
                    slots.insert(*dst, MirSlotState::Live);
                }
                MirInst::Borrow {
                    dst,
                    src,
                    mode,
                    path,
                } => {
                    match slots.get(src).copied() {
                        Some(MirSlotState::Live | MirSlotState::Borrowed) => {}
                        _ => {
                            return Err(GraphemeError::VerificationError(format!(
                                "error[mir_use_after_move]: function '{}' borrows from uninitialized or moved slot {}",
                                function.name, src
                            )));
                        }
                    }
                    for (other_slot, existing) in &active_borrows {
                        if existing.src != *src || !mir_paths_overlap(&existing.path, path) {
                            continue;
                        }
                        if *mode == MirOwnershipMode::Mut
                            || existing.mode == MirOwnershipMode::Mut
                        {
                            return Err(GraphemeError::VerificationError(format!(
                                "error[mir_aliasing_mut]: function '{}' creates conflicting {:?} borrow slot {} on slot {} while {:?} borrow slot {} is active",
                                function.name, mode, dst, src, existing.mode, other_slot
                            )));
                        }
                    }
                    active_borrows.insert(
                        *dst,
                        ActiveMirBorrow {
                            src: *src,
                            mode: *mode,
                            path: path.clone(),
                        },
                    );
                    slots.insert(*dst, MirSlotState::Borrowed);
                }
                MirInst::ReleaseBorrow { slot } => {
                    if active_borrows.remove(slot).is_none() {
                        return Err(GraphemeError::VerificationError(format!(
                            "error[mir_invalid_release]: function '{}' releases borrow slot {} which is not active",
                            function.name, slot
                        )));
                    }
                    slots.insert(*slot, MirSlotState::Dropped);
                }
                MirInst::Drop { slot } => {
                    if let Some((borrow_slot, _)) =
                        active_borrows.iter().find(|(_, b)| b.src == *slot)
                    {
                        return Err(GraphemeError::VerificationError(format!(
                            "error[mir_drop_while_borrowed]: function '{}' drops slot {} while borrow slot {} is active",
                            function.name, slot, borrow_slot
                        )));
                    }
                    slots.insert(*slot, MirSlotState::Dropped);
                }
                MirInst::Call { .. }
                | MirInst::BranchCall { .. }
                | MirInst::MatchCall { .. }
                | MirInst::UsingEnter { .. }
                | MirInst::UsingExit { .. } => {}
            }
        }

        if let Some((borrow_slot, borrow)) = active_borrows.iter().next() {
            return Err(GraphemeError::VerificationError(format!(
                "error[mir_unreleased_borrow]: function '{}' exits block {} with unreleased borrow slot {} on slot {}",
                function.name, block.id, borrow_slot, borrow.src
            )));
        }
    }

    Ok(())
}
