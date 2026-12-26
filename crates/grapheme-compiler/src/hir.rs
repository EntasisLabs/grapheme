use grapheme_artifact::Capability;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use std::collections::{HashMap, HashSet};

use crate::ast::ImportKind;
use crate::ast::{
    Definition, Directive, FragmentDef, OpKind, Pipeline, PipelineStep, Program, StoreFieldKind,
    StructDef, TypeRef, Value, VariableDef,
};
use crate::error::GraphemeError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirProgram {
    pub imports: Vec<HirImport>,
    pub struct_defs: Vec<HirStructDef>,
    pub enum_defs: Vec<HirEnumDef>,
    pub state_machines: Vec<HirStateMachineDef>,
    pub executable_defs: Vec<HirExecutable>,
    pub capabilities: Vec<Capability>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stores: Vec<HirStore>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<grapheme_artifact::MirView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_glyphs: Vec<grapheme_artifact::MirUiGlyph>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consts: Vec<grapheme_artifact::MirConst>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub themes: Vec<grapheme_artifact::MirTheme>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_styles: Vec<grapheme_artifact::MirNamedStyle>,
    /// Relational `database` declarations lowered to `grapheme-data/1` IR (RFC-0018).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<grapheme_artifact::MirDatabase>,
    /// User `error` declarations. `message: String` is present even when the
    /// source left it implicit. Built-ins are not repeated here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_defs: Vec<HirErrorDef>,
    /// Program-level `using` handles. Statement bodies resolve `$name` here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tag_bindings: Vec<HirTagBinding>,
    /// Verified declarative syntax extensions lowered to `grapheme-ext/1` IR (RFC-0021).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<grapheme_artifact::MirExtension>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirErrorDef {
    pub name: String,
    pub fields: Vec<HirStructField>,
}

/// A program-level `using` activation. `fields` come from the tag schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirTagBinding {
    pub handle: String,
    pub tag: String,
    pub fields: Vec<HirStructField>,
}

/// A `state` store (RFC-0007 Part A). Its stored fields are also exposed as a
/// struct of the same name so `on Store` executables type-check against it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirStore {
    pub name: String,
    pub fields: Vec<HirStoreField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirStoreField {
    pub name: String,
    pub kind: StoreFieldKind,
    pub type_ref: TypeRef,
    /// Lowered default for stored fields; the computed expression for derives,
    /// with field reads rewritten to `$state.<field>` and nested derives inlined.
    pub value: JsonValue,
    /// Name of the `state_machine` governing this field, if it is a lifecycle field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirStructDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<crate::ast::TypeParam>,
    pub fields: Vec<HirStructField>,
    /// True for `ref struct Name { ... }` (RFC-0009 scoped zero-copy view).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_ref: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirStructField {
    pub name: String,
    pub type_ref: TypeRef,
    pub optional: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirEnumDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<crate::ast::TypeParam>,
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<crate::ast::EnumVariantDef>,
}

impl HirEnumDef {
    /// True if this enum has only unit variants (backward-compatible string wire format).
    pub fn is_unit_only(&self) -> bool {
        self.variants.is_empty()
            || self
                .variants
                .iter()
                .all(|v| matches!(v.kind, crate::ast::EnumVariantKind::Unit))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirStateTransitionDef {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirStateMachineDef {
    pub name: String,
    pub enum_name: String,
    pub terminals: Vec<String>,
    pub transitions: Vec<HirStateTransitionDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirImport {
    pub kind: ImportKind,
    pub alias: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<crate::ast::ImportItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirParam {
    pub name: String,
    pub type_ref: TypeRef,
    pub default: Option<JsonValue>,
    pub required: bool,
    /// Declared without `$`. Statement bodies require this; pipeline bodies reject it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bare: bool,
    /// True for `mut name: T` exclusive mutable borrow parameter (RFC-0009).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_mut: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirExecutable {
    pub kind: HirExecutableKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<crate::ast::TypeParam>,
    pub params: Vec<HirParam>,
    pub input_type: Option<TypeRef>,
    /// True when `input_type` was declared `on mut T` (RFC-0011).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub input_mut: bool,
    pub output_type: Option<TypeRef>,
    /// RFC-0009 `on param | ...` provenance anchors for returned references / `ref struct`s.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub return_on: Vec<String>,
    pub loop_directive_count: usize,
    pub loop_args: Option<JsonValue>,
    pub recursive_directive_count: usize,
    pub recursive_args: Option<JsonValue>,
    pub recursive_max_depth: Option<u32>,
    pub retry_directive_count: usize,
    pub retry_args: Option<JsonValue>,
    pub timeout_directive_count: usize,
    pub timeout_args: Option<JsonValue>,
    pub intent_args: Option<JsonValue>,
    /// The store this executable is bound to via `on Store`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// The database this executable is bound to via `on Database` (RFC-0018).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Lowered `grapheme-data/1` query plan when this executable is a relational query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_query: Option<grapheme_artifact::MirQueryPlan>,
    /// Lowered `grapheme-data/1` mutation plan when this executable is a relational mutation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_mutation: Option<grapheme_artifact::MirMutationPlan>,
    /// Position of the executable name. Not serialized; lowered onto MIR in memory.
    #[serde(skip)]
    pub span: Option<crate::ast::SourcePos>,
    /// Declared `throws` types, in source order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<TypeRef>,
    /// Statement body. Empty when the op is a 0.11 pipeline.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statements: Vec<crate::ast::Stmt>,
    pub pipelines: Vec<HirPipeline>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirExecutableKind {
    Query,
    Mutation,
    Task,
    Subscription,
    Fragment,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirPipeline {
    pub steps: Vec<HirStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HirStep {
    pub op: String,
    pub module: Option<String>,
    pub arg_count: usize,
    pub args: JsonValue,
    pub has_selection: bool,
    pub capability: Capability,
}

pub fn lower_from_ast(program: &Program) -> Result<HirProgram, GraphemeError> {
    lower_from_ast_with_catalog(program, &crate::ElementCatalog::builtin())
}

pub(crate) fn lower_from_ast_with_catalog(
    program: &Program,
    catalog: &crate::ElementCatalog,
) -> Result<HirProgram, GraphemeError> {
    let fragment_defs = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Fragment(fragment) => Some((fragment.name.clone(), fragment)),
            _ => None,
        })
        .collect::<HashMap<_, _>>();

    let executable_names = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            // Workflow glyphs are call targets; UI glyphs (`on Store`) are not.
            Definition::Glyph(g) if g.store.is_none() => Some(g.name.clone()),
            Definition::Query(q) => Some(q.name.clone()),
            Definition::Mutation(m) => Some(m.name.clone()),
            Definition::Task(t) => Some(t.name.clone()),
            Definition::Subscription(s) => Some(s.name.clone()),
            Definition::Iterator(f) => Some(f.name.clone()),
            Definition::Glyph(_)
            | Definition::Fragment(_)
            | Definition::Struct(_)
            | Definition::Enum(_)
            | Definition::StateMachine(_)
            | Definition::Store(_)
            | Definition::Database(_)
            | Definition::Const(_)
            | Definition::Theme(_)
            | Definition::NamedStyle(_)
            | Definition::View(_)
            | Definition::Tag(_)
            | Definition::Using(_)
            | Definition::Schema(_)
            | Definition::Error(_)
            | Definition::Test(_)
            | Definition::Proof(_)
            | Definition::Contract(_)
            | Definition::Sign(_)
            | Definition::ModuleProposal(_)
            | Definition::Extension(_) => None,
        })
        .collect::<HashSet<_>>();

    let mut struct_defs = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Struct(struct_def) => Some(lower_struct_def(struct_def)),
            _ => None,
        })
        .collect::<Vec<_>>();

    let enum_defs = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Enum(enum_def) => Some(HirEnumDef {
                name: enum_def.name.clone(),
                type_params: enum_def.type_params.clone(),
                members: enum_def.members.clone(),
                variants: enum_def.variants.clone(),
            }),
            _ => None,
        })
        .collect::<Vec<_>>();

    let unit_enums: HashSet<String> = enum_defs
        .iter()
        .filter(|e| e.is_unit_only())
        .map(|e| e.name.clone())
        .collect();

    let state_machines = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::StateMachine(sm) => Some(HirStateMachineDef {
                name: sm.name.clone(),
                enum_name: sm.enum_name.clone(),
                terminals: sm.terminals.clone(),
                transitions: sm
                    .transitions
                    .iter()
                    .map(|t| HirStateTransitionDef {
                        from: t.from.clone(),
                        to: t.to.clone(),
                    })
                    .collect(),
            }),
            _ => None,
        })
        .collect::<Vec<_>>();

    let imports = program
        .imports
        .iter()
        .map(|i| HirImport {
            kind: i.kind.clone(),
            alias: i.alias.clone(),
            path: i.path.clone(),
            items: i.items.clone(),
        })
        .collect::<Vec<_>>();

    let mut executable_defs = Vec::new();

    for def in &program.definitions {
        match def {
            Definition::Glyph(g) if g.store.is_none() => executable_defs.push(HirExecutable {
                kind: HirExecutableKind::Query,
                name: g.name.clone(),
                type_params: Vec::new(),
                params: Vec::new(),
                input_type: None,
                input_mut: false,
                output_type: None,
                return_on: Vec::new(),
                loop_directive_count: 0,
                loop_args: None,
                recursive_directive_count: 0,
                recursive_args: None,
                recursive_max_depth: None,
                retry_directive_count: 0,
                retry_args: None,
                timeout_directive_count: 0,
                timeout_args: None,
                intent_args: None,
                store: None,
                database: None,
                data_query: None,
                data_mutation: None,
                span: None,
                throws: Vec::new(),
                statements: Vec::new(),
                pipelines: lower_pipelines(
                    &g.name,
                    &g.pipelines,
                    &executable_names,
                    None,
                    &fragment_defs,
                    false,
                    &unit_enums,
                )?,
            }),
            Definition::Glyph(_) => {}
            Definition::Query(q) => {
                let directives = normalize_executable_directives(&q.name, &q.directives)?;
                executable_defs.push(HirExecutable {
                    kind: HirExecutableKind::Query,
                    name: q.name.clone(),
                    type_params: q.type_params.clone(),
                    params: lower_params(&q.variables, &unit_enums),
                    input_type: q.signature.as_ref().map(|sig| sig.input.clone()),
                    input_mut: q.signature.as_ref().is_some_and(|sig| sig.input_mut),
                    output_type: q.signature.as_ref().and_then(|sig| sig.output.clone()),
                    return_on: q
                        .signature
                        .as_ref()
                        .map(|sig| sig.return_on.clone())
                        .unwrap_or_default(),
                    loop_directive_count: loop_directive_count(&directives),
                    loop_args: first_loop_args(&directives),
                    recursive_directive_count: recursive_directive_count(&directives),
                    recursive_args: first_recursive_args(&directives),
                    recursive_max_depth: first_recursive_max_depth(
                        first_recursive_args(&directives).as_ref(),
                    ),
                    retry_directive_count: retry_directive_count(&directives),
                    retry_args: first_retry_args(&directives),
                    timeout_directive_count: timeout_directive_count(&directives),
                    timeout_args: first_timeout_args(&directives),
                    intent_args: first_intent_args(&directives),
                    store: None,
                    database: None,
                    data_query: None,
                    data_mutation: None,
                    span: None,
                    throws: q.throws.clone(),
                    statements: q.statements.clone(),
                    pipelines: lower_pipelines(
                        &q.name,
                        &q.pipelines,
                        &executable_names,
                        first_recursive_max_depth(first_recursive_args(&directives).as_ref()),
                        &fragment_defs,
                        has_core_default_directive(&directives),
                        &unit_enums,
                    )?,
                })
            }
            Definition::Mutation(m) => {
                let directives = normalize_executable_directives(&m.name, &m.directives)?;
                executable_defs.push(HirExecutable {
                    kind: HirExecutableKind::Mutation,
                    name: m.name.clone(),
                    type_params: m.type_params.clone(),
                    params: lower_params(&m.variables, &unit_enums),
                    input_type: m.signature.as_ref().map(|sig| sig.input.clone()),
                    input_mut: m.signature.as_ref().is_some_and(|sig| sig.input_mut),
                    output_type: m.signature.as_ref().and_then(|sig| sig.output.clone()),
                    return_on: m
                        .signature
                        .as_ref()
                        .map(|sig| sig.return_on.clone())
                        .unwrap_or_default(),
                    loop_directive_count: loop_directive_count(&directives),
                    loop_args: first_loop_args(&directives),
                    recursive_directive_count: recursive_directive_count(&directives),
                    recursive_args: first_recursive_args(&directives),
                    recursive_max_depth: first_recursive_max_depth(
                        first_recursive_args(&directives).as_ref(),
                    ),
                    retry_directive_count: retry_directive_count(&directives),
                    retry_args: first_retry_args(&directives),
                    timeout_directive_count: timeout_directive_count(&directives),
                    timeout_args: first_timeout_args(&directives),
                    intent_args: first_intent_args(&directives),
                    store: None,
                    database: None,
                    data_query: None,
                    data_mutation: None,
                    span: None,
                    throws: m.throws.clone(),
                    statements: m.statements.clone(),
                    pipelines: lower_pipelines(
                        &m.name,
                        &m.pipelines,
                        &executable_names,
                        first_recursive_max_depth(first_recursive_args(&directives).as_ref()),
                        &fragment_defs,
                        has_core_default_directive(&directives),
                        &unit_enums,
                    )?,
                })
            }
            Definition::Task(t) => {
                let directives = normalize_executable_directives(&t.name, &t.directives)?;
                executable_defs.push(HirExecutable {
                    kind: HirExecutableKind::Task,
                    name: t.name.clone(),
                    type_params: t.type_params.clone(),
                    params: lower_params(&t.variables, &unit_enums),
                    input_type: t.signature.as_ref().map(|sig| sig.input.clone()),
                    input_mut: t.signature.as_ref().is_some_and(|sig| sig.input_mut),
                    output_type: t.signature.as_ref().and_then(|sig| sig.output.clone()),
                    return_on: t
                        .signature
                        .as_ref()
                        .map(|sig| sig.return_on.clone())
                        .unwrap_or_default(),
                    loop_directive_count: loop_directive_count(&directives),
                    loop_args: first_loop_args(&directives),
                    recursive_directive_count: recursive_directive_count(&directives),
                    recursive_args: first_recursive_args(&directives),
                    recursive_max_depth: first_recursive_max_depth(
                        first_recursive_args(&directives).as_ref(),
                    ),
                    retry_directive_count: retry_directive_count(&directives),
                    retry_args: first_retry_args(&directives),
                    timeout_directive_count: timeout_directive_count(&directives),
                    timeout_args: first_timeout_args(&directives),
                    intent_args: first_intent_args(&directives),
                    store: None,
                    database: None,
                    data_query: None,
                    data_mutation: None,
                    span: None,
                    throws: t.throws.clone(),
                    statements: t.statements.clone(),
                    pipelines: lower_pipelines(
                        &t.name,
                        &t.pipelines,
                        &executable_names,
                        first_recursive_max_depth(first_recursive_args(&directives).as_ref()),
                        &fragment_defs,
                        has_core_default_directive(&directives),
                        &unit_enums,
                    )?,
                })
            }
            Definition::Subscription(s) => {
                let directives = normalize_executable_directives(&s.name, &s.directives)?;
                executable_defs.push(HirExecutable {
                    kind: HirExecutableKind::Subscription,
                    name: s.name.clone(),
                    type_params: s.type_params.clone(),
                    params: lower_params(&s.variables, &unit_enums),
                    input_type: s.signature.as_ref().map(|sig| sig.input.clone()),
                    input_mut: s.signature.as_ref().is_some_and(|sig| sig.input_mut),
                    output_type: s.signature.as_ref().and_then(|sig| sig.output.clone()),
                    return_on: s
                        .signature
                        .as_ref()
                        .map(|sig| sig.return_on.clone())
                        .unwrap_or_default(),
                    loop_directive_count: loop_directive_count(&directives),
                    loop_args: first_loop_args(&directives),
                    recursive_directive_count: recursive_directive_count(&directives),
                    recursive_args: first_recursive_args(&directives),
                    recursive_max_depth: first_recursive_max_depth(
                        first_recursive_args(&directives).as_ref(),
                    ),
                    retry_directive_count: retry_directive_count(&directives),
                    retry_args: first_retry_args(&directives),
                    timeout_directive_count: timeout_directive_count(&directives),
                    timeout_args: first_timeout_args(&directives),
                    intent_args: first_intent_args(&directives),
                    store: None,
                    database: None,
                    data_query: None,
                    data_mutation: None,
                    span: None,
                    throws: s.throws.clone(),
                    statements: s.statements.clone(),
                    pipelines: lower_pipelines(
                        &s.name,
                        &s.pipelines,
                        &executable_names,
                        first_recursive_max_depth(first_recursive_args(&directives).as_ref()),
                        &fragment_defs,
                        has_core_default_directive(&directives),
                        &unit_enums,
                    )?,
                })
            }
            Definition::Iterator(f) => {
                let directives = normalize_executable_directives(&f.name, &f.directives)?;
                executable_defs.push(HirExecutable {
                    kind: HirExecutableKind::Fragment,
                    name: f.name.clone(),
                    type_params: f.type_params.clone(),
                    params: lower_params(&f.variables, &unit_enums),
                    input_type: f.signature.as_ref().map(|sig| sig.input.clone()),
                    input_mut: f.signature.as_ref().is_some_and(|sig| sig.input_mut),
                    output_type: f.signature.as_ref().and_then(|sig| sig.output.clone()),
                    return_on: f
                        .signature
                        .as_ref()
                        .map(|sig| sig.return_on.clone())
                        .unwrap_or_default(),
                    loop_directive_count: loop_directive_count(&directives),
                    loop_args: first_loop_args(&directives),
                    recursive_directive_count: recursive_directive_count(&directives),
                    recursive_args: first_recursive_args(&directives),
                    recursive_max_depth: first_recursive_max_depth(
                        first_recursive_args(&directives).as_ref(),
                    ),
                    retry_directive_count: retry_directive_count(&directives),
                    retry_args: first_retry_args(&directives),
                    timeout_directive_count: timeout_directive_count(&directives),
                    timeout_args: first_timeout_args(&directives),
                    intent_args: first_intent_args(&directives),
                    store: None,
                    database: None,
                    data_query: None,
                    data_mutation: None,
                    span: f.span,
                    throws: f.throws.clone(),
                    statements: f.statements.clone(),
                    pipelines: lower_pipelines(
                        &f.name,
                        &f.pipelines,
                        &executable_names,
                        first_recursive_max_depth(first_recursive_args(&directives).as_ref()),
                        &fragment_defs,
                        has_core_default_directive(&directives),
                        &unit_enums,
                    )?,
                })
            }
            Definition::Fragment(_)
            | Definition::Struct(_)
            | Definition::Enum(_)
            | Definition::StateMachine(_)
            | Definition::Store(_)
            | Definition::Database(_)
            | Definition::Const(_)
            | Definition::Theme(_)
            | Definition::NamedStyle(_)
            | Definition::View(_)
            | Definition::Tag(_)
            | Definition::Using(_)
            | Definition::Schema(_)
            | Definition::Error(_)
            | Definition::Test(_)
            | Definition::Proof(_)
            | Definition::Contract(_)
            | Definition::Sign(_)
            | Definition::ModuleProposal(_)
            | Definition::Extension(_) => {}
        }
    }

    let stores = crate::stores::bind_stores(
        program,
        &mut struct_defs,
        &enum_defs,
        &state_machines,
        &mut executable_defs,
    )?;
    let databases =
        crate::databases::bind_databases(program, &struct_defs, &enum_defs, &mut executable_defs)?;
    let mut lowered = crate::views::lower_views(
        program,
        &stores,
        &executable_defs,
        &enum_defs,
        &struct_defs,
        catalog,
    )?;
    let ui_glyphs = crate::views::lower_ui_glyphs(
        program,
        &stores,
        &executable_defs,
        &enum_defs,
        &struct_defs,
        &mut lowered.views,
        catalog,
    )?;

    let mut capabilities = executable_defs
        .iter()
        .flat_map(|d| d.pipelines.iter())
        .flat_map(|p| p.steps.iter())
        .map(|s| s.capability.clone())
        .collect::<Vec<_>>();
    capabilities.extend(relational_capabilities(&executable_defs));

    capabilities.sort();
    capabilities.dedup();

    let error_defs = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Error(error_def) => Some(HirErrorDef {
                name: error_def.name.clone(),
                fields: error_def
                    .fields
                    .iter()
                    .map(|field| HirStructField {
                        name: field.name.clone(),
                        type_ref: field.type_ref.clone(),
                        optional: field.optional,
                    })
                    .collect(),
            }),
            _ => None,
        })
        .collect();

    let tags_by_name = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Tag(tag) => Some((tag.name.clone(), tag)),
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    let tag_bindings = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Using(using) => {
                let fields = tags_by_name
                    .get(&using.tag)
                    .map(|tag| {
                        tag.variables
                            .iter()
                            .map(|variable| HirStructField {
                                name: variable.name.clone(),
                                type_ref: variable.type_ref.clone(),
                                optional: false,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Some(HirTagBinding {
                    handle: using.handle.clone(),
                    tag: using.tag.clone(),
                    fields,
                })
            }
            _ => None,
        })
        .collect();

    Ok(HirProgram {
        imports,
        struct_defs,
        enum_defs,
        state_machines,
        executable_defs,
        capabilities,
        stores,
        views: lowered.views,
        ui_glyphs,
        consts: lowered.consts,
        themes: lowered.themes,
        named_styles: lowered.named_styles,
        databases,
        error_defs,
        tag_bindings,
        extensions: Vec::new(),
    })
}

fn lower_struct_def(struct_def: &StructDef) -> HirStructDef {
    HirStructDef {
        name: struct_def.name.clone(),
        type_params: struct_def.type_params.clone(),
        fields: struct_def
            .fields
            .iter()
            .map(|field| HirStructField {
                name: field.name.clone(),
                type_ref: field.type_ref.clone(),
                optional: field.optional,
            })
            .collect(),
        is_ref: struct_def.is_ref,
    }
}

fn lower_pipelines(
    executable_name: &str,
    pipelines: &[Pipeline],
    executable_names: &HashSet<String>,
    recursive_max_depth: Option<u32>,
    fragment_defs: &HashMap<String, &FragmentDef>,
    default_core_module: bool,
    unit_enums: &HashSet<String>,
) -> Result<Vec<HirPipeline>, GraphemeError> {
    let mut expansion_stack = Vec::new();
    pipelines
        .iter()
        .map(|p| {
            let expanded_steps = expand_fragment_steps(
                p.steps.as_slice(),
                executable_name,
                &mut expansion_stack,
                fragment_defs,
            )?;

            let mut steps = Vec::new();
            let mut next_scope_id = 1u32;
            for step in &expanded_steps {
                steps.extend(lower_step(
                    step,
                    executable_name,
                    executable_names,
                    recursive_max_depth,
                    default_core_module,
                    &mut next_scope_id,
                    unit_enums,
                )?);
            }

            Ok(HirPipeline { steps })
        })
        .collect()
}

fn expand_fragment_steps(
    steps: &[PipelineStep],
    owner_name: &str,
    expansion_stack: &mut Vec<String>,
    fragment_defs: &HashMap<String, &FragmentDef>,
) -> Result<Vec<PipelineStep>, GraphemeError> {
    let mut out = Vec::new();

    for step in steps {
        match step {
            PipelineStep::Call(call) if fragment_defs.contains_key(&call.target) => {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}': fragment '{}' cannot be invoked via call; use a bare fragment step",
                    owner_name, call.target
                )));
            }
            PipelineStep::Field(field) => {
                let Some(fragment_def) = fragment_defs.get(&field.name) else {
                    out.push(step.clone());
                    continue;
                };

                if field.module.is_some()
                    || !field.args.is_empty()
                    || !field.directives.is_empty()
                    || field.selection.is_some()
                {
                    return Err(GraphemeError::type_error(format!(
                        "definition '{}': fragment '{}' must be invoked as a bare step with no args/directives/selection",
                        owner_name, field.name
                    )));
                }

                if expansion_stack.iter().any(|name| name == &field.name) {
                    let mut cycle = expansion_stack.clone();
                    cycle.push(field.name.clone());
                    return Err(GraphemeError::type_error(format!(
                        "definition '{}': fragment expansion cycle detected: {}",
                        owner_name,
                        cycle.join(" -> ")
                    )));
                }

                expansion_stack.push(field.name.clone());
                for fragment_pipeline in &fragment_def.pipelines {
                    let expanded = expand_fragment_steps(
                        fragment_pipeline.steps.as_slice(),
                        owner_name,
                        expansion_stack,
                        fragment_defs,
                    )?;
                    out.extend(expanded);
                }
                expansion_stack.pop();
            }
            _ => out.push(step.clone()),
        }
    }

    Ok(out)
}

fn lower_step(
    step: &PipelineStep,
    executable_name: &str,
    executable_names: &HashSet<String>,
    recursive_max_depth: Option<u32>,
    default_core_module: bool,
    next_scope_id: &mut u32,
    unit_enums: &HashSet<String>,
) -> Result<Vec<HirStep>, GraphemeError> {
    match step {
        PipelineStep::Field(field) => {
            if field.module.is_none() && executable_names.contains(&field.name) {
                let mut args = lower_args_with_unit_enums(&field.args, unit_enums);
                maybe_inject_recursive_max_depth(
                    &mut args,
                    executable_name,
                    &field.name,
                    recursive_max_depth,
                );
                return Ok(vec![HirStep {
                    op: field.name.clone(),
                    module: Some("call".to_string()),
                    arg_count: field.args.len(),
                    args,
                    has_selection: field.selection.is_some(),
                    capability: Capability::from_module_op("call", &field.name),
                }]);
            }

            let resolved_module = if field.module.is_some() {
                field.module.clone()
            } else if default_core_module {
                Some("core".to_string())
            } else {
                None
            };

            let capability = match &resolved_module {
                Some(module) => Capability::from_module_op(module, &field.name),
                None => Capability::from_bare_op(&field.name),
            };

            Ok(vec![HirStep {
                op: field.name.clone(),
                module: resolved_module,
                arg_count: field.args.len(),
                args: lower_args_with_unit_enums(&field.args, unit_enums),
                has_selection: field.selection.is_some(),
                capability,
            }])
        }
        PipelineStep::Call(call) => {
            let mut args = lower_args_with_unit_enums(&call.args, unit_enums);
            maybe_inject_recursive_max_depth(
                &mut args,
                executable_name,
                &call.target,
                recursive_max_depth,
            );
            Ok(vec![HirStep {
                op: call.target.clone(),
                module: Some("call".to_string()),
                arg_count: call.args.len(),
                args,
                has_selection: call.selection.is_some(),
                capability: Capability::from_module_op("call", &call.target),
            }])
        }
        PipelineStep::StructInit(init) => {
            let fields_value =
                value_to_json_with_unit_enums(&Value::Object(init.fields.clone()), unit_enums);
            let mut args = Map::new();
            args.insert("fields".to_string(), fields_value);
            Ok(vec![HirStep {
                op: "set_fields".to_string(),
                module: Some("core".to_string()),
                arg_count: 1,
                args: JsonValue::Object(args),
                has_selection: false,
                capability: Capability::from_module_op("core", "set_fields"),
            }])
        }
        PipelineStep::Using(using_step) => {
            let scope_id = *next_scope_id;
            *next_scope_id += 1;

            let mut activations = Vec::new();
            for binding in &using_step.bindings {
                let mut fields = Map::new();
                for (key, value) in &binding.fields {
                    fields.insert(
                        key.clone(),
                        value_to_json_with_unit_enums(value, unit_enums),
                    );
                }
                let mut activation = Map::new();
                activation.insert("tag".to_string(), JsonValue::String(binding.tag.clone()));
                if let Some(handle) = &binding.handle {
                    activation.insert("handle".to_string(), JsonValue::String(handle.clone()));
                }
                if let Some(mutability) = &binding.mutability {
                    let label = match mutability {
                        crate::ast::UsingMutability::Const => "const",
                        crate::ast::UsingMutability::Mutable => "mutable",
                    };
                    activation.insert(
                        "mutability".to_string(),
                        JsonValue::String(label.to_string()),
                    );
                }
                activation.insert("fields".to_string(), JsonValue::Object(fields));
                activations.push(JsonValue::Object(activation));
            }

            let mut enter_args = Map::new();
            enter_args.insert("scope_id".to_string(), JsonValue::from(scope_id));
            enter_args.insert("activations".to_string(), JsonValue::Array(activations));

            let mut steps = vec![HirStep {
                op: "using_enter".to_string(),
                module: Some("runtime".to_string()),
                arg_count: 2,
                args: JsonValue::Object(enter_args),
                has_selection: false,
                capability: Capability::from_module_op("runtime", "using_enter"),
            }];

            for pipeline in &using_step.pipelines {
                for body_step in &pipeline.steps {
                    steps.extend(lower_step(
                        body_step,
                        executable_name,
                        executable_names,
                        recursive_max_depth,
                        default_core_module,
                        next_scope_id,
                        unit_enums,
                    )?);
                }
            }

            let mut exit_args = Map::new();
            exit_args.insert("scope_id".to_string(), JsonValue::from(scope_id));
            steps.push(HirStep {
                op: "using_exit".to_string(),
                module: Some("runtime".to_string()),
                arg_count: 1,
                args: JsonValue::Object(exit_args),
                has_selection: false,
                capability: Capability::from_module_op("runtime", "using_exit"),
            });

            Ok(steps)
        }
    }
}

fn lower_params(variables: &[VariableDef], unit_enums: &HashSet<String>) -> Vec<HirParam> {
    variables
        .iter()
        .map(|variable| HirParam {
            name: variable.name.clone(),
            type_ref: variable.type_ref.clone(),
            default: variable
                .default
                .as_ref()
                .map(|v| value_to_json_with_unit_enums(v, unit_enums)),
            required: variable.default.is_none(),
            bare: variable.bare,
            is_mut: variable.is_mut,
        })
        .collect()
}

fn lower_args(args: &[(String, Value)]) -> JsonValue {
    let empty = HashSet::new();
    lower_args_with_unit_enums(args, &empty)
}

fn lower_args_with_unit_enums(args: &[(String, Value)], unit_enums: &HashSet<String>) -> JsonValue {
    let mut object = Map::new();
    for (k, v) in args {
        object.insert(k.clone(), value_to_json_with_unit_enums(v, unit_enums));
    }
    JsonValue::Object(object)
}

fn normalize_executable_directives(
    executable_name: &str,
    directives: &[Directive],
) -> Result<Vec<Directive>, GraphemeError> {
    let resilient_directives = directives.iter().filter(|d| d.name == "resilient").count();

    if resilient_directives == 0 {
        return Ok(directives.to_vec());
    }

    if resilient_directives > 1 {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': multiple @resilient directives are not allowed",
            executable_name
        )));
    }

    if directives
        .iter()
        .any(|d| d.name == "loop" || d.name == "retry" || d.name == "timeout")
    {
        return Err(GraphemeError::type_error(format!(
            "definition '{}': @resilient cannot be combined with @loop/@retry/@timeout",
            executable_name
        )));
    }

    let mut normalized = directives
        .iter()
        .filter(|d| d.name != "resilient")
        .cloned()
        .collect::<Vec<_>>();

    let resilient = directives
        .iter()
        .find(|d| d.name == "resilient")
        .expect("resilient directive count checked");

    for (key, value) in &resilient.args {
        let directive_name = match key.as_str() {
            "loop" => "loop",
            "retry" | "r" => "retry",
            "timeout" | "t" => "timeout",
            other => {
                return Err(GraphemeError::type_error(format!(
                    "definition '{}': @resilient unknown key '{}'",
                    executable_name, other
                )));
            }
        };

        let Value::Object(fields) = value else {
            return Err(GraphemeError::type_error(format!(
                "definition '{}': @resilient.{} must be an object",
                executable_name, key
            )));
        };

        normalized.push(Directive {
            name: directive_name.to_string(),
            args: fields.clone(),
        });
    }

    Ok(normalized)
}

fn loop_directive_count(directives: &[Directive]) -> usize {
    directives.iter().filter(|d| d.name == "loop").count()
}

fn first_loop_args(directives: &[Directive]) -> Option<JsonValue> {
    directives
        .iter()
        .find(|d| d.name == "loop")
        .map(|d| lower_args(&d.args))
}

fn recursive_directive_count(directives: &[Directive]) -> usize {
    directives.iter().filter(|d| d.name == "recursive").count()
}

fn first_recursive_args(directives: &[Directive]) -> Option<JsonValue> {
    directives
        .iter()
        .find(|d| d.name == "recursive")
        .map(|d| lower_args(&d.args))
}

fn first_recursive_max_depth(recursive_args: Option<&JsonValue>) -> Option<u32> {
    recursive_args
        .and_then(|args| args.as_object())
        .and_then(|args| args.get("max_depth"))
        .and_then(|value| value.as_i64())
        .and_then(|value| if value >= 1 { Some(value as u32) } else { None })
}

fn retry_directive_count(directives: &[Directive]) -> usize {
    directives.iter().filter(|d| d.name == "retry").count()
}

fn first_retry_args(directives: &[Directive]) -> Option<JsonValue> {
    directives
        .iter()
        .find(|d| d.name == "retry")
        .map(|d| lower_args(&d.args))
}

fn timeout_directive_count(directives: &[Directive]) -> usize {
    directives.iter().filter(|d| d.name == "timeout").count()
}

fn first_timeout_args(directives: &[Directive]) -> Option<JsonValue> {
    directives
        .iter()
        .find(|d| d.name == "timeout")
        .map(|d| lower_args(&d.args))
}

fn first_intent_args(directives: &[Directive]) -> Option<JsonValue> {
    directives
        .iter()
        .find(|d| d.name == "intent")
        .map(|d| lower_args(&d.args))
}

fn has_core_default_directive(directives: &[Directive]) -> bool {
    directives.iter().any(|d| d.name == "core_default")
}

fn maybe_inject_recursive_max_depth(
    args: &mut JsonValue,
    executable_name: &str,
    call_target: &str,
    recursive_max_depth: Option<u32>,
) {
    if executable_name != call_target {
        return;
    }

    let Some(max_depth) = recursive_max_depth else {
        return;
    };

    let Some(args_map) = args.as_object_mut() else {
        return;
    };

    if args_map.contains_key("max_depth") {
        return;
    }

    args_map.insert("max_depth".to_string(), JsonValue::from(max_depth));
}

pub(crate) fn value_to_json(value: &Value) -> JsonValue {
    let empty = HashSet::new();
    value_to_json_with_unit_enums(value, &empty)
}

pub(crate) fn value_to_json_with_unit_enums(
    value: &Value,
    unit_enums: &HashSet<String>,
) -> JsonValue {
    let operand = |v: &Value| match v {
        Value::Symbol(name) => JsonValue::from(name.clone()),
        other => value_to_json_with_unit_enums(other, unit_enums),
    };
    match value {
        Value::Int(v) => JsonValue::from(*v),
        Value::UInt(v) => JsonValue::from(*v),
        Value::SizedInt { bits, kind } => {
            serde_json::json!({ "$expr": { "op": "int.sized", "args": [kind.as_str(), bits.to_string()] } })
        }
        Value::Float(v) => JsonValue::from(*v),
        Value::SizedFloat { value, kind } => {
            serde_json::json!({ "$expr": { "op": "float.sized", "args": [kind.as_str(), value] } })
        }
        Value::Bool(v) => JsonValue::from(*v),
        Value::None => JsonValue::Null,
        Value::String(v) => JsonValue::from(v.clone()),
        Value::Char(c) => {
            serde_json::json!({ "$expr": { "op": "char.lit", "args": [c.to_string()] } })
        }
        Value::Variable(name) => {
            let mut object = Map::new();
            object.insert("$var".to_string(), JsonValue::from(name.clone()));
            JsonValue::Object(object)
        }
        Value::Symbol(name) => {
            let mut object = Map::new();
            object.insert("$symbol".to_string(), JsonValue::from(name.clone()));
            JsonValue::Object(object)
        }
        Value::Path(path) => {
            let mut object = Map::new();
            object.insert("$path".to_string(), JsonValue::from(path.clone()));
            JsonValue::Object(object)
        }
        Value::List(items) => JsonValue::Array(
            items
                .iter()
                .map(|i| value_to_json_with_unit_enums(i, unit_enums))
                .collect(),
        ),
        Value::Tuple(items) => {
            let args: Vec<JsonValue> = items.iter().map(operand).collect();
            serde_json::json!({ "$expr": { "op": "tuple.from", "args": args } })
        }
        Value::Variant {
            enum_name,
            variant,
            payload,
        } => match payload {
            crate::ast::ValueVariantPayload::Unit => {
                if unit_enums.contains(enum_name) {
                    JsonValue::from(variant.clone())
                } else {
                    serde_json::json!({
                        "$expr": { "op": "variant.unit", "args": [enum_name, variant] }
                    })
                }
            }
            crate::ast::ValueVariantPayload::Tuple(elems) => {
                let mut args = Vec::with_capacity(elems.len() + 2);
                args.push(JsonValue::from(enum_name.clone()));
                args.push(JsonValue::from(variant.clone()));
                for elem in elems {
                    args.push(operand(elem));
                }
                serde_json::json!({
                    "$expr": { "op": "variant.tuple", "args": args }
                })
            }
            crate::ast::ValueVariantPayload::Record(fields) => {
                let mut args = Vec::with_capacity(fields.len() * 2 + 2);
                args.push(JsonValue::from(enum_name.clone()));
                args.push(JsonValue::from(variant.clone()));
                for (k, v) in fields {
                    args.push(JsonValue::from(k.clone()));
                    args.push(operand(v));
                }
                serde_json::json!({
                    "$expr": { "op": "variant.record", "args": args }
                })
            }
        },
        Value::Map { entries, .. } => {
            let mut args = Vec::with_capacity(entries.len() * 2);
            for (k, v) in entries {
                args.push(operand(k));
                args.push(operand(v));
            }
            serde_json::json!({ "$expr": { "op": "map.from", "args": args } })
        }
        Value::Set { items, .. } => {
            let args: Vec<JsonValue> = items.iter().map(operand).collect();
            serde_json::json!({ "$expr": { "op": "set.from", "args": args } })
        }
        Value::Object(fields) => {
            let mut object = Map::new();
            for (k, v) in fields {
                object.insert(k.clone(), value_to_json_with_unit_enums(v, unit_enums));
            }
            JsonValue::Object(object)
        }
        Value::Expr(expr) => expr_to_json_with_unit_enums(expr, unit_enums),
        Value::Length(length) => crate::style::length_to_json(length),
    }
}

/// Lowers an expression to `{"$expr": {"op": .., "args": [..]}}`. Enum
/// members written as bare symbols become strings, matching how they are
/// stored at runtime.
fn expr_to_json_with_unit_enums(
    expr: &crate::ast::ValueExpr,
    unit_enums: &HashSet<String>,
) -> JsonValue {
    let operand = |value: &Value| match value {
        Value::Symbol(name) => JsonValue::from(name.clone()),
        other => value_to_json_with_unit_enums(other, unit_enums),
    };
    let (op, args) = match expr {
        crate::ast::ValueExpr::Unary(op, value) => (op.as_str(), vec![operand(value)]),
        crate::ast::ValueExpr::Binary(op, left, right) => {
            (op.as_str(), vec![operand(left), operand(right)])
        }
        crate::ast::ValueExpr::Cast { expr, target_ty } => (
            "cast",
            vec![
                operand(expr),
                JsonValue::from(crate::types::type_ref_label(target_ty)),
            ],
        ),
        crate::ast::ValueExpr::If(cond, then, otherwise) => {
            ("if", vec![operand(cond), operand(then), operand(otherwise)])
        }
        crate::ast::ValueExpr::TupleIndex { tuple, index } => {
            ("tuple.get", vec![operand(tuple), JsonValue::from(*index)])
        }
        crate::ast::ValueExpr::MethodCall {
            receiver,
            method,
            args,
        } => {
            if let Value::Symbol(ns) = receiver.as_ref()
                && matches!(ns.as_str(), "char" | "bytes" | "str")
            {
                let lowered: Vec<JsonValue> = args.iter().map(operand).collect();
                return serde_json::json!({
                    "$expr": { "op": format!("{ns}.{method}"), "args": lowered }
                });
            }
            let mut lowered = Vec::with_capacity(args.len() + 2);
            lowered.push(operand(receiver));
            lowered.push(JsonValue::from(method.clone()));
            for arg in args {
                lowered.push(operand(arg));
            }
            ("method", lowered)
        }
    };
    serde_json::json!({ "$expr": { "op": op, "args": args } })
}

pub fn op_kind_to_str(kind: &OpKind) -> &'static str {
    match kind {
        OpKind::Query => "query",
        OpKind::Mutation => "mutation",
    }
}

/// RFC-0018 scoped capabilities for relational query/mutation plans.
fn relational_capabilities(executables: &[HirExecutable]) -> Vec<Capability> {
    let mut out = Vec::new();
    for exec in executables {
        if let Some(plan) = &exec.data_query {
            out.push(Capability(format!(
                "db.read:{}.{}",
                plan.database, plan.table
            )));
            for join in &plan.joins {
                out.push(Capability(format!(
                    "db.read:{}.{}",
                    plan.database, join.table
                )));
            }
        }
        if let Some(plan) = &exec.data_mutation {
            out.push(Capability(format!(
                "db.write:{}.{}",
                plan.database, plan.table
            )));
            let reads = plan.filter.is_some()
                || !matches!(plan.returning, grapheme_artifact::MirReturning::None);
            if reads {
                out.push(Capability(format!(
                    "db.read:{}.{}",
                    plan.database, plan.table
                )));
            }
        }
    }
    out
}
