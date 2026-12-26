//! Schema-driven lowering and static verification for declarative syntax
//! extensions (`ext_def` → `MirExtension` / `grapheme-ext/1`, RFC-0021 Phase 2).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use grapheme_artifact::{
    EXT_IR_VERSION, MirCallValue, MirExtension, MirExtensionItem, MirExtensionMapEntry,
    MirExtensionSlotValue, MirExtensionTarget, MirResolvedOperation, MirResolvedParam,
    MirResolvedSymbol, MirSpan,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::ast::{Definition, ExtensionDef, Program, SourcePos, Value};
use crate::error::{GraphemeError, SourceSpan};
use crate::hir::{HirExecutableKind, HirProgram};
use crate::syntax_catalog::{
    BlockSpec, ClauseSpec, ConstraintSpec, MapEntrySpec, PatternItem, PrefixedEnumBranch, SlotType,
    SymbolScope, SyntaxCatalog, SyntaxSpec, SyntaxSymbolKind, SyntaxTargetKind,
};
use crate::types::type_ref_label;
use crate::verifier::LintWarning;

/// Lower and statically verify every [`ExtensionDef`] in `ast` against the
/// compiled `hir` symbol table and the active [`SyntaxCatalog`].
pub fn lower_and_verify(
    ast: &Program,
    hir: &HirProgram,
    catalog: &SyntaxCatalog,
) -> Result<Vec<MirExtension>, GraphemeError> {
    let ext_defs: Vec<&ExtensionDef> = ast
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Extension(ext) => Some(ext),
            _ => None,
        })
        .collect();

    if ext_defs.is_empty() {
        return Ok(Vec::new());
    }

    // Re-assert fail-closed prechecks on the active catalog.
    if let Some(err) = catalog.precheck().into_compiler_error() {
        return Err(err);
    }

    let index = HirSymbolIndex::build(hir);
    let mut seen_names: HashSet<(String, String)> = HashSet::new();
    let mut lowered = Vec::with_capacity(ext_defs.len());

    for ext in ext_defs {
        let ext_span = ext.span.map(SourceSpan::from_pos);
        if !seen_names.insert((ext.keyword.clone(), ext.name.clone())) {
            return Err(err_at(
                format!("duplicate {} declaration '{}'", ext.keyword, ext.name),
                ext_span,
            ));
        }

        let spec = catalog.syntax(&ext.keyword).ok_or_else(|| {
            err_at(
                format!(
                    "unknown declaration kind '{}' — no mounted capability or syntax.gr provides syntax '{}'",
                    ext.keyword, ext.keyword
                ),
                ext_span,
            )
        })?;

        lowered.push(lower_one_extension(ext, spec, catalog, &index)?);
    }

    Ok(lowered)
}

// ── HIR Symbol Index ─────────────────────────────────────────

struct HirSymbolIndex {
    stores: HashSet<String>,
    databases: HashSet<String>,
    structs: HashSet<String>,
    enums: HashMap<String, Vec<String>>,
    errors: HashMap<String, Vec<String>>,
    state_machines: HashSet<String>,
    views: HashSet<String>,
    consts: HashMap<String, (String, JsonValue)>,
    operations: HashMap<String, MirResolvedOperation>,
}

impl HirSymbolIndex {
    fn build(hir: &HirProgram) -> Self {
        let stores: HashSet<String> = hir.stores.iter().map(|s| s.name.clone()).collect();
        let databases: HashSet<String> = hir.databases.iter().map(|d| d.name.clone()).collect();
        let structs: HashSet<String> = hir.struct_defs.iter().map(|s| s.name.clone()).collect();
        let enums: HashMap<String, Vec<String>> = hir
            .enum_defs
            .iter()
            .map(|e| {
                let variants = if !e.variants.is_empty() {
                    e.variants.iter().map(|v| v.name.clone()).collect()
                } else {
                    e.members.clone()
                };
                (e.name.clone(), variants)
            })
            .collect();
        let errors: HashMap<String, Vec<String>> = hir
            .error_defs
            .iter()
            .map(|e| {
                (
                    e.name.clone(),
                    e.fields
                        .iter()
                        .filter(|f| f.name != "message")
                        .map(|f| f.name.clone())
                        .collect(),
                )
            })
            .collect();
        let state_machines: HashSet<String> =
            hir.state_machines.iter().map(|s| s.name.clone()).collect();
        let views: HashSet<String> = hir.views.iter().map(|v| v.name.clone()).collect();
        let consts: HashMap<String, (String, JsonValue)> = hir
            .consts
            .iter()
            .map(|c| (c.name.clone(), (c.type_name.clone(), c.value.clone())))
            .collect();

        let mut operations = HashMap::new();
        for exec in &hir.executable_defs {
            let decl_kind = match exec.kind {
                HirExecutableKind::Query => "Query",
                HirExecutableKind::Mutation => "Mutation",
                HirExecutableKind::Task => "Task",
                HirExecutableKind::Subscription | HirExecutableKind::Fragment => continue,
            };
            let target = exec.store.clone().or_else(|| exec.database.clone());
            let params: Vec<MirResolvedParam> = exec
                .params
                .iter()
                .map(|p| MirResolvedParam {
                    name: p.name.clone(),
                    type_name: type_ref_label(&p.type_ref),
                    required: p.required,
                })
                .collect();
            let return_type = exec.output_type.as_ref().map(type_ref_label);
            let throws: Vec<String> = exec.throws.iter().map(type_ref_label).collect();
            let mut cap_set = BTreeSet::new();
            for pipe in &exec.pipelines {
                for step in &pipe.steps {
                    if let Some(m) = &step.module {
                        cap_set.insert(format!("{m}.{}", step.op));
                    }
                }
            }
            operations.insert(
                exec.name.clone(),
                MirResolvedOperation {
                    symbol: exec.name.clone(),
                    decl_kind: decl_kind.to_string(),
                    target,
                    params,
                    return_type,
                    throws,
                    capabilities: cap_set.into_iter().collect(),
                },
            );
        }

        Self {
            stores,
            databases,
            structs,
            enums,
            errors,
            state_machines,
            views,
            consts,
            operations,
        }
    }

    fn resolve_target_kind(&self, name: &str) -> Option<SyntaxTargetKind> {
        if self.stores.contains(name) {
            Some(SyntaxTargetKind::Store)
        } else if self.databases.contains(name) {
            Some(SyntaxTargetKind::Database)
        } else if self.structs.contains(name) {
            Some(SyntaxTargetKind::Struct)
        } else if self.enums.contains_key(name) {
            Some(SyntaxTargetKind::Enum)
        } else if self.errors.contains_key(name) {
            Some(SyntaxTargetKind::Error)
        } else if self.state_machines.contains(name) {
            Some(SyntaxTargetKind::StateMachine)
        } else if self.views.contains(name) {
            Some(SyntaxTargetKind::View)
        } else {
            None
        }
    }

    fn resolve_symbol(
        &self,
        raw_name: &str,
        kinds: &[SyntaxSymbolKind],
        scope: SymbolScope,
        ext_target: Option<&str>,
        symbol_map: &BTreeMap<String, String>,
        span: Option<SourceSpan>,
    ) -> Result<MirExtensionSlotValue, GraphemeError> {
        let candidate = resolve_name(raw_name, ext_target, scope, symbol_map);

        // Try operation kinds (`Query`, `Mutation`, `Task`) first.
        if let Some(op) = self.operations.get(&candidate) {
            let op_kind = match op.decl_kind.as_str() {
                "Query" => SyntaxSymbolKind::Query,
                "Mutation" => SyntaxSymbolKind::Mutation,
                "Task" => SyntaxSymbolKind::Task,
                _ => unreachable!(),
            };
            if !kinds.contains(&op_kind) {
                return Err(err_at(
                    format!(
                        "symbol '{raw_name}' is a {}, expected {}",
                        op.decl_kind,
                        format_symbol_kinds(kinds)
                    ),
                    span,
                ));
            }
            if scope == SymbolScope::Target
                && let Some(expected_target) = ext_target
                && op.target.as_deref() != Some(expected_target)
            {
                let actual = op.target.as_deref().unwrap_or("none");
                return Err(err_at(
                    format!(
                        "operation '{raw_name}' is bound to '{actual}', not enclosing target '{expected_target}'"
                    ),
                    span,
                ));
            }
            return Ok(MirExtensionSlotValue::Operation(op.clone()));
        }

        // Try non-operation kinds (`Error`, `Enum`, `Struct`, `Store`, `Database`, `View`, `StateMachine`).
        let found: Option<(SyntaxSymbolKind, Vec<String>)> =
            if let Some(variants) = self.errors.get(&candidate) {
                Some((SyntaxSymbolKind::Error, variants.clone()))
            } else if let Some(variants) = self.enums.get(&candidate) {
                Some((SyntaxSymbolKind::Enum, variants.clone()))
            } else if self.structs.contains(&candidate) {
                Some((SyntaxSymbolKind::Struct, Vec::new()))
            } else if self.stores.contains(&candidate) {
                Some((SyntaxSymbolKind::Store, Vec::new()))
            } else if self.databases.contains(&candidate) {
                Some((SyntaxSymbolKind::Database, Vec::new()))
            } else if self.views.contains(&candidate) {
                Some((SyntaxSymbolKind::View, Vec::new()))
            } else if self.state_machines.contains(&candidate) {
                Some((SyntaxSymbolKind::StateMachine, Vec::new()))
            } else {
                None
            };

        if let Some((actual_kind, variants)) = found {
            if !kinds.contains(&actual_kind) {
                return Err(err_at(
                    format!(
                        "symbol '{raw_name}' is a {}, expected {}",
                        actual_kind.as_str(),
                        format_symbol_kinds(kinds)
                    ),
                    span,
                ));
            }
            return Ok(MirExtensionSlotValue::Symbol(MirResolvedSymbol {
                symbol: candidate,
                decl_kind: actual_kind.as_str().to_string(),
                variants,
            }));
        }

        Err(err_at(
            format!(
                "unknown symbol '{raw_name}'; expected {}",
                format_symbol_kinds(kinds)
            ),
            span,
        ))
    }
}

fn resolve_name(
    raw_name: &str,
    ext_target: Option<&str>,
    scope: SymbolScope,
    symbol_map: &BTreeMap<String, String>,
) -> String {
    if let Some(mapped) = symbol_map.get(raw_name) {
        return mapped.clone();
    }
    // If `on billing::Billing` resolved to `__m0__Billing`, allow bare `GetClaim`
    // inside the extension body to match `__m0__GetClaim` owned by the same module.
    if scope == SymbolScope::Target
        && !raw_name.contains("::")
        && let Some(target) = ext_target
        && let Some(prefix) = mangled_module_prefix(target)
    {
        return format!("{prefix}{raw_name}");
    }
    raw_name.to_string()
}

fn mangled_module_prefix(name: &str) -> Option<&str> {
    if !name.starts_with("__m") {
        return None;
    }
    let rest = &name[3..];
    let pos = rest.find("__")?;
    let tag = &rest[..pos];
    let starts_with_digit = tag.chars().next().is_some_and(|c| c.is_ascii_digit());
    if starts_with_digit && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Some(&name[..3 + pos + 2])
    } else {
        None
    }
}

fn format_symbol_kinds(kinds: &[SyntaxSymbolKind]) -> String {
    kinds
        .iter()
        .map(|k| k.as_str())
        .collect::<Vec<_>>()
        .join(" | ")
}

fn format_target_kinds(kinds: &[SyntaxTargetKind]) -> String {
    kinds
        .iter()
        .map(|k| k.as_str())
        .collect::<Vec<_>>()
        .join(" | ")
}

// ── Per-Extension Lowering ───────────────────────────────────

fn lower_one_extension(
    ext: &ExtensionDef,
    spec: &SyntaxSpec,
    catalog: &SyntaxCatalog,
    index: &HirSymbolIndex,
) -> Result<MirExtension, GraphemeError> {
    let ext_span = ext.span.map(SourceSpan::from_pos);

    // 1. Validate `on <Target>`.
    let resolved_target = match (&spec.target, &ext.target) {
        (None, Some(t)) => {
            return Err(err_at(
                format!(
                    "syntax '{}' does not accept an `on {t}` target",
                    ext.keyword
                ),
                ext_span,
            ));
        }
        (Some(tspec), None) if tspec.required => {
            return Err(err_at(
                format!(
                    "{} '{}' requires `on <Target>` (expected {})",
                    ext.keyword,
                    ext.name,
                    format_target_kinds(&tspec.kinds)
                ),
                ext_span,
            ));
        }
        (Some(tspec), Some(raw_target)) => {
            let target_name = ext
                .symbol_map
                .get(raw_target)
                .cloned()
                .unwrap_or_else(|| raw_target.clone());
            let actual_kind = index.resolve_target_kind(&target_name).ok_or_else(|| {
                err_at(
                    format!(
                        "unknown target '{raw_target}' on {} '{}'; expected {}",
                        ext.keyword,
                        ext.name,
                        format_target_kinds(&tspec.kinds)
                    ),
                    ext_span,
                )
            })?;
            if !tspec.kinds.contains(&actual_kind) {
                return Err(err_at(
                    format!(
                        "target '{raw_target}' on {} '{}' is a {}, expected {}",
                        ext.keyword,
                        ext.name,
                        actual_kind.as_str(),
                        format_target_kinds(&tspec.kinds)
                    ),
                    ext_span,
                ));
            }
            Some(MirExtensionTarget {
                name: target_name,
                kind: actual_kind.as_str().to_string(),
            })
        }
        _ => None,
    };

    // 2. Validate header modifiers.
    let mut headers_out = BTreeMap::new();
    let mut root_env: BTreeMap<String, MirExtensionSlotValue> = BTreeMap::new();

    for hmod in &ext.headers {
        let h_span = hmod.span.map(SourceSpan::from_pos).or(ext_span);
        let hspec = spec
            .headers
            .iter()
            .find(|h| h.keyword == hmod.keyword)
            .ok_or_else(|| {
                let allowed: Vec<&str> = spec.headers.iter().map(|h| h.keyword.as_str()).collect();
                let suffix = if allowed.is_empty() {
                    "no header modifiers are declared for this syntax".to_string()
                } else {
                    format!("expected one of: {}", allowed.join(", "))
                };
                err_at(
                    format!(
                        "unknown header modifier '{}' on {} '{}' ({suffix})",
                        hmod.keyword, ext.keyword, ext.name
                    ),
                    h_span,
                )
            })?;
        if headers_out.contains_key(&hmod.keyword) {
            return Err(err_at(
                format!(
                    "duplicate header modifier '{}' on {} '{}'",
                    hmod.keyword, ext.keyword, ext.name
                ),
                h_span,
            ));
        }
        let val = check_ast_header_value(
            &hmod.value,
            &hspec.ty,
            resolved_target.as_ref().map(|t| t.name.as_str()),
            &ext.symbol_map,
            index,
            h_span,
        )?;
        root_env.insert(hspec.name.clone(), val.clone());
        headers_out.insert(hmod.keyword.clone(), val);
    }

    for hspec in &spec.headers {
        if !hspec.optional && !headers_out.contains_key(&hspec.keyword) {
            return Err(err_at(
                format!(
                    "missing required header modifier '{}' on {} '{}'",
                    hspec.keyword, ext.keyword, ext.name
                ),
                ext_span,
            ));
        }
    }

    // 3. Lex and parse `ext.raw_body` against `spec.body`.
    let body_pos = ext
        .body_pos
        .or(ext.span)
        .unwrap_or(SourcePos { line: 1, column: 1 });
    let tokens = lex_ext_body(&ext.raw_body, body_pos)?;
    let mut cursor = TokenCursor::new(&tokens);
    cursor.expect_punct("{")?;

    let ctx = ParseContext {
        catalog,
        index,
        target_name: resolved_target.as_ref().map(|t| t.name.as_str()),
        symbol_map: &ext.symbol_map,
    };
    let (items, entries) = parse_block(
        &mut cursor,
        &spec.body,
        &format!("{} '{}'", ext.keyword, ext.name),
        &root_env,
        &ctx,
    )?;
    cursor.expect_punct("}")?;
    if !cursor.is_eof() {
        let tok = cursor.peek().unwrap();
        return Err(err_at(
            format!(
                "unexpected trailing token '{}' after extension body",
                tok.text
            ),
            Some(tok.span),
        ));
    }

    Ok(MirExtension {
        schema: EXT_IR_VERSION.to_string(),
        keyword: ext.keyword.clone(),
        name: ext.name.clone(),
        target: resolved_target,
        headers: headers_out,
        items,
        entries,
        verify: spec.verify.clone(),
        span: ext.span.map(|p| MirSpan {
            line: p.line,
            column: p.column,
        }),
    })
}

fn check_ast_header_value(
    value: &Value,
    ty: &SlotType,
    target_name: Option<&str>,
    symbol_map: &BTreeMap<String, String>,
    index: &HirSymbolIndex,
    span: Option<SourceSpan>,
) -> Result<MirExtensionSlotValue, GraphemeError> {
    match value {
        Value::String(s) => check_scalar_json(JsonValue::String(s.clone()), ty, span),
        Value::Int(i) => check_scalar_json(JsonValue::Number((*i).into()), ty, span),
        Value::Float(f) => {
            let num = serde_json::Number::from_f64(*f)
                .ok_or_else(|| err_at("non-finite float literal in header", span))?;
            check_scalar_json(JsonValue::Number(num), ty, span)
        }
        Value::Bool(b) => check_scalar_json(JsonValue::Bool(*b), ty, span),
        Value::Symbol(sym) => {
            let resolved = symbol_map.get(sym).map(String::as_str).unwrap_or(sym);
            if let Some((_, cval)) = index.consts.get(resolved).or_else(|| index.consts.get(sym)) {
                return check_scalar_json(cval.clone(), ty, span);
            }
            match ty {
                SlotType::Ident => Ok(MirExtensionSlotValue::Literal(JsonValue::String(
                    sym.clone(),
                ))),
                SlotType::Enum(variants) => {
                    if variants.contains(sym) {
                        Ok(MirExtensionSlotValue::Literal(JsonValue::String(
                            sym.clone(),
                        )))
                    } else {
                        Err(err_at(
                            format!(
                                "invalid value '{sym}'; expected one of: {}",
                                variants.join(", ")
                            ),
                            span,
                        ))
                    }
                }
                SlotType::Symbol { kinds, scope } => {
                    index.resolve_symbol(sym, kinds, *scope, target_name, symbol_map, span)
                }
                _ => Err(err_at(
                    format!("header value '{sym}' does not match expected type {:?}", ty),
                    span,
                )),
            }
        }
        _ => Err(err_at("unsupported header modifier value", span)),
    }
}

fn check_scalar_json(
    val: JsonValue,
    ty: &SlotType,
    span: Option<SourceSpan>,
) -> Result<MirExtensionSlotValue, GraphemeError> {
    match ty {
        SlotType::String if val.is_string() => Ok(MirExtensionSlotValue::Literal(val)),
        SlotType::Int if val.as_i64().is_some() => Ok(MirExtensionSlotValue::Literal(val)),
        SlotType::IntRange { min, max } => {
            let Some(n) = val.as_i64() else {
                return Err(err_at(
                    format!("expected Int in range {min}..={max}, found {val}"),
                    span,
                ));
            };
            if n < *min || n > *max {
                return Err(err_at(
                    format!("integer {n} out of allowed range {min}..={max}"),
                    span,
                ));
            }
            Ok(MirExtensionSlotValue::Literal(val))
        }
        SlotType::Float if val.is_number() => Ok(MirExtensionSlotValue::Literal(val)),
        SlotType::Bool if val.is_boolean() => Ok(MirExtensionSlotValue::Literal(val)),
        SlotType::Union(members) => {
            for m in members {
                if let Ok(ok) = check_scalar_json(val.clone(), m, span) {
                    return Ok(ok);
                }
            }
            Err(err_at(
                format!("value {val} does not match expected union type"),
                span,
            ))
        }
        _ => Err(err_at(
            format!("value {val} does not match expected slot type {:?}", ty),
            span,
        )),
    }
}

// ── Schema-Driven Block Parser ───────────────────────────────

struct ParseContext<'a> {
    catalog: &'a SyntaxCatalog,
    index: &'a HirSymbolIndex,
    target_name: Option<&'a str>,
    symbol_map: &'a BTreeMap<String, String>,
}

fn parse_block(
    cursor: &mut TokenCursor<'_>,
    block: &BlockSpec,
    context_label: &str,
    enclosing_env: &BTreeMap<String, MirExtensionSlotValue>,
    ctx: &ParseContext<'_>,
) -> Result<(Vec<MirExtensionItem>, Vec<MirExtensionMapEntry>), GraphemeError> {
    if let Some(map_spec) = &block.map {
        let entries = parse_map_block(cursor, map_spec, block, context_label, enclosing_env, ctx)?;
        return Ok((Vec::new(), entries));
    }

    let mut items = Vec::new();
    let mut member_counts: HashMap<String, usize> = HashMap::new();
    let mut seen_props: HashSet<String> = HashSet::new();

    while !cursor.is_eof() && !cursor.check_punct("}") {
        if cursor.eat_punct(";") || cursor.eat_punct(",") {
            continue;
        }
        let head = cursor
            .peek()
            .ok_or_else(|| err_at(format!("unexpected end of input in {context_label}"), None))?;
        if head.kind != TokenKind::Ident {
            return Err(err_at(
                format!(
                    "expected clause or property name in {context_label}, found '{}'",
                    head.text
                ),
                Some(head.span),
            ));
        }

        let head_word = head.text.clone();
        let head_span = head.span;

        // Check if this is a `prop: value` entry.
        let is_prop_syntax = cursor.peek_n(1).is_some_and(|t| t.is_punct(":"));
        if is_prop_syntax && let Some(prop_spec) = block.props.iter().find(|p| p.name == head_word)
        {
            if !seen_props.insert(head_word.clone()) {
                return Err(err_at(
                    format!("duplicate property '{head_word}' in {context_label}"),
                    Some(head_span),
                ));
            }
            cursor.bump(); // name
            cursor.bump(); // ':'
            let value = parse_slot_value(cursor, &prop_spec.ty, enclosing_env, ctx)?;
            *member_counts.entry(head_word.clone()).or_insert(0) += 1;
            items.push(MirExtensionItem::Prop {
                name: head_word,
                value,
                span: Some(to_mir_span(head_span)),
            });
            continue;
        }

        // Otherwise dispatch LL(1) clause by leading keyword.
        if let Some(clause_spec) = block.clauses.iter().find(|c| c.keyword == head_word) {
            cursor.bump(); // clause keyword
            let item =
                parse_clause_instance(cursor, clause_spec, head_span, enclosing_env, ctx, block)?;
            *member_counts.entry(head_word).or_insert(0) += 1;
            items.push(item);
            continue;
        }

        let mut expected: Vec<&str> = block
            .clauses
            .iter()
            .map(|c| c.keyword.as_str())
            .chain(block.props.iter().map(|p| p.name.as_str()))
            .collect();
        expected.sort_unstable();
        return Err(err_at(
            format!(
                "unexpected '{}' in {context_label}; expected one of: {}",
                head_word,
                expected.join(", ")
            ),
            Some(head_span),
        ));
    }

    // Check required properties (`!prop.optional`).
    for prop in &block.props {
        if !prop.optional && !seen_props.contains(&prop.name) {
            return Err(err_at(
                format!(
                    "missing required property '{}' in {context_label}",
                    prop.name
                ),
                cursor.peek().map(|t| t.span),
            ));
        }
    }

    // Evaluate declarative constraints (`required`, `at_most_one`, `unique`).
    check_block_constraints(block, &items, &member_counts, context_label, cursor)?;

    Ok((items, Vec::new()))
}

fn parse_map_block(
    cursor: &mut TokenCursor<'_>,
    map_spec: &MapEntrySpec,
    block: &BlockSpec,
    context_label: &str,
    enclosing_env: &BTreeMap<String, MirExtensionSlotValue>,
    ctx: &ParseContext<'_>,
) -> Result<Vec<MirExtensionMapEntry>, GraphemeError> {
    let mut entries = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    while !cursor.is_eof() && !cursor.check_punct("}") {
        if cursor.eat_punct(",") || cursor.eat_punct(";") {
            continue;
        }
        let entry_span = cursor.peek().map(|t| t.span);
        let key = parse_slot_value(cursor, &map_spec.key_ty, enclosing_env, ctx)?;
        cursor.expect_punct("=>")?;
        let mut entry_env = enclosing_env.clone();
        entry_env.insert(map_spec.key_name.clone(), key.clone());
        let value = parse_slot_value(cursor, &map_spec.value_ty, &entry_env, ctx)?;

        let key_serialized = serde_json::to_string(&key).unwrap_or_default();
        if !seen_keys.insert(key_serialized) {
            return Err(err_at(
                format!("duplicate mapping key in {context_label}"),
                entry_span,
            ));
        }
        entries.push(MirExtensionMapEntry {
            key,
            value,
            span: entry_span.map(to_mir_span),
        });
    }

    // Enforce `exhaustive` constraint for `Variant(err)` map blocks.
    let is_exhaustive = block
        .constraints
        .iter()
        .any(|c| matches!(c, ConstraintSpec::Exhaustive { .. }));
    if is_exhaustive
        && let SlotType::VariantOf(err_slot) = &map_spec.key_ty
        && let Some(MirExtensionSlotValue::Symbol(sym)) = enclosing_env.get(err_slot)
    {
        let mapped: HashSet<&str> = entries
            .iter()
            .filter_map(|e| match &e.key {
                MirExtensionSlotValue::Literal(JsonValue::String(s)) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        let missing: Vec<&str> = sym
            .variants
            .iter()
            .map(String::as_str)
            .filter(|v| !mapped.contains(v))
            .collect();
        if !missing.is_empty() {
            return Err(err_at(
                format!(
                    "non-exhaustive mapping for '{}' in {context_label}; missing variants: {}",
                    sym.symbol,
                    missing.join(", ")
                ),
                cursor.peek().map(|t| t.span),
            ));
        }
    }

    Ok(entries)
}

fn optional_slot_at_boundary(
    cursor: &TokenCursor<'_>,
    clause: &ClauseSpec,
    item_idx: usize,
    block: &BlockSpec,
) -> bool {
    let Some(tok) = cursor.peek() else {
        return true;
    };
    if tok.is_punct("}") {
        return true;
    }
    if tok.kind == TokenKind::Ident {
        if block.clauses.iter().any(|c| c.keyword == tok.text) {
            return true;
        }
        if block.props.iter().any(|p| p.name == tok.text)
            && cursor.peek_n(1).is_some_and(|t| t.is_punct(":"))
        {
            return true;
        }
    }
    for later in clause.pattern.iter().skip(item_idx + 1) {
        match later {
            PatternItem::Glue { token, .. } if tok.text == *token => return true,
            PatternItem::Slot {
                ty,
                optional: false,
                ..
            } if token_can_start_slot(Some(tok), ty) => return true,
            _ => {}
        }
    }
    false
}

fn token_can_start_slot(tok: Option<&Token>, ty: &SlotType) -> bool {
    let Some(tok) = tok else {
        return false;
    };
    match ty {
        SlotType::String => tok.kind == TokenKind::String || tok.kind == TokenKind::Ident,
        SlotType::Int | SlotType::IntRange { .. } => {
            tok.kind == TokenKind::Int || tok.kind == TokenKind::Ident
        }
        SlotType::Float => {
            matches!(
                tok.kind,
                TokenKind::Float | TokenKind::Int | TokenKind::Ident
            )
        }
        SlotType::Bool => tok.kind == TokenKind::Ident,
        SlotType::Ident
        | SlotType::Path
        | SlotType::Call
        | SlotType::ParamOf(_)
        | SlotType::VariantOf(_) => {
            matches!(tok.kind, TokenKind::Ident | TokenKind::QualifiedIdent)
        }
        SlotType::Enum(_) | SlotType::PrefixedEnum(_) => tok.kind == TokenKind::Ident,
        SlotType::Symbol { .. } => {
            matches!(tok.kind, TokenKind::Ident | TokenKind::QualifiedIdent)
        }
        SlotType::Union(members) => members.iter().any(|m| token_can_start_slot(Some(tok), m)),
    }
}

fn lookup_const<'a>(ctx: &'a ParseContext<'_>, name: &str) -> Option<&'a JsonValue> {
    if let Some(mapped) = ctx.symbol_map.get(name)
        && let Some((_, val)) = ctx.index.consts.get(mapped)
    {
        return Some(val);
    }
    ctx.index.consts.get(name).map(|(_, val)| val)
}

fn parse_clause_instance(
    cursor: &mut TokenCursor<'_>,
    clause: &ClauseSpec,
    clause_span: SourceSpan,
    enclosing_env: &BTreeMap<String, MirExtensionSlotValue>,
    ctx: &ParseContext<'_>,
    block: &BlockSpec,
) -> Result<MirExtensionItem, GraphemeError> {
    let mut slots = BTreeMap::new();
    let mut clause_env = enclosing_env.clone();

    for (item_idx, item) in clause.pattern.iter().enumerate() {
        match item {
            PatternItem::Glue { token, .. } => {
                let next = cursor.peek().ok_or_else(|| {
                    err_at(
                        format!(
                            "expected '{}' in clause '{}', found end of input",
                            token, clause.keyword
                        ),
                        Some(clause_span),
                    )
                })?;
                if next.text == *token && matches!(next.kind, TokenKind::Ident | TokenKind::Punct) {
                    cursor.bump();
                } else {
                    return Err(err_at(
                        format!(
                            "expected '{}' in clause '{}', found '{}'",
                            token, clause.keyword, next.text
                        ),
                        Some(next.span),
                    ));
                }
            }
            PatternItem::Slot {
                name, ty, optional, ..
            } => {
                if *optional {
                    if optional_slot_at_boundary(cursor, clause, item_idx, block) {
                        continue;
                    }
                    if !token_can_start_slot(cursor.peek(), ty) {
                        continue;
                    }
                    // The optional slot has clearly begun: surface parse errors
                    // instead of swallowing them and retrying as a later clause.
                    let val = parse_slot_value(cursor, ty, &clause_env, ctx)?;
                    clause_env.insert(name.clone(), val.clone());
                    slots.insert(name.clone(), val);
                } else {
                    let val = parse_slot_value(cursor, ty, &clause_env, ctx)?;
                    clause_env.insert(name.clone(), val.clone());
                    slots.insert(name.clone(), val);
                }
            }
        }
    }

    let mut children = Vec::new();
    let mut entries = Vec::new();

    if let Some(block_name) = &clause.block {
        let child_spec = ctx.catalog.block(block_name).ok_or_else(|| {
            err_at(
                format!("internal error: missing block schema '{block_name}'"),
                Some(clause_span),
            )
        })?;
        if cursor.check_punct("{") {
            cursor.bump();
            let (sub_items, sub_entries) = parse_block(
                cursor,
                child_spec,
                &format!("{} block ({block_name})", clause.keyword),
                &clause_env,
                ctx,
            )?;
            cursor.expect_punct("}")?;
            children = sub_items;
            entries = sub_entries;
        } else if !clause.block_optional {
            let found = cursor
                .peek()
                .map(|t| t.text.as_str())
                .unwrap_or("end of input");
            return Err(err_at(
                format!(
                    "clause '{}' requires a '{{ ... }}' block ({block_name}), found '{found}'",
                    clause.keyword
                ),
                cursor.peek().map(|t| t.span).or(Some(clause_span)),
            ));
        }
    }

    Ok(MirExtensionItem::Clause {
        clause: clause.keyword.clone(),
        slots,
        children,
        entries,
        span: Some(to_mir_span(clause_span)),
    })
}

fn check_block_constraints(
    block: &BlockSpec,
    items: &[MirExtensionItem],
    member_counts: &HashMap<String, usize>,
    context_label: &str,
    cursor: &TokenCursor<'_>,
) -> Result<(), GraphemeError> {
    for constraint in &block.constraints {
        match constraint {
            ConstraintSpec::Required { member, .. } => {
                if member_counts.get(member).copied().unwrap_or(0) == 0 {
                    return Err(err_at(
                        format!(
                            "missing required clause or property '{member}' in {context_label}"
                        ),
                        cursor.peek().map(|t| t.span),
                    ));
                }
            }
            ConstraintSpec::AtMostOne { member, .. } => {
                let count = member_counts.get(member).copied().unwrap_or(0);
                if count > 1 {
                    return Err(err_at(
                        format!(
                            "'{member}' may appear at most once in {context_label} (found {count})"
                        ),
                        cursor.peek().map(|t| t.span),
                    ));
                }
            }
            ConstraintSpec::Unique { fields, .. } => {
                let mut seen: HashSet<String> = HashSet::new();
                for item in items {
                    if let MirExtensionItem::Clause { slots, span, .. } = item
                        && fields.iter().all(|f| slots.contains_key(f))
                    {
                        let tuple: Vec<&MirExtensionSlotValue> =
                            fields.iter().map(|f| &slots[f]).collect();
                        let key = serde_json::to_string(&tuple).unwrap_or_default();
                        if !seen.insert(key) {
                            let display_vals: Vec<String> = fields
                                .iter()
                                .map(|f| {
                                    format!(
                                        "{f}={}",
                                        serde_json::to_string(&slots[f]).unwrap_or_default()
                                    )
                                })
                                .collect();
                            return Err(err_at(
                                format!(
                                    "duplicate ({}) in {context_label}: {}",
                                    fields.join(", "),
                                    display_vals.join(", ")
                                ),
                                span.map(|s| SourceSpan::point(s.line, s.column)),
                            ));
                        }
                    }
                }
            }
            ConstraintSpec::Exhaustive { .. } => {}
        }
    }
    Ok(())
}

// ── Slot Value Parsing & Type Checking ───────────────────────

fn parse_slot_value(
    cursor: &mut TokenCursor<'_>,
    ty: &SlotType,
    env: &BTreeMap<String, MirExtensionSlotValue>,
    ctx: &ParseContext<'_>,
) -> Result<MirExtensionSlotValue, GraphemeError> {
    let tok = cursor
        .peek()
        .ok_or_else(|| err_at("unexpected end of extension body", None))?;
    let span = tok.span;

    match ty {
        SlotType::String => match tok.kind {
            TokenKind::String => {
                let s = cursor.bump().unwrap().text.clone();
                Ok(MirExtensionSlotValue::Literal(JsonValue::String(s)))
            }
            TokenKind::Ident => {
                let name = tok.text.clone();
                if let Some(val) = lookup_const(ctx, &name)
                    && val.is_string()
                {
                    cursor.bump();
                    return Ok(MirExtensionSlotValue::Literal(val.clone()));
                }
                Err(err_at(
                    format!("expected String literal, found '{}'", tok.text),
                    Some(span),
                ))
            }
            _ => Err(err_at(
                format!("expected String literal, found '{}'", tok.text),
                Some(span),
            )),
        },
        SlotType::Int => parse_int_slot(cursor, ctx, None),
        SlotType::IntRange { min, max } => parse_int_slot(cursor, ctx, Some((*min, *max))),
        SlotType::Float => match tok.kind {
            TokenKind::Float => {
                let raw = cursor.bump().unwrap().text.clone();
                let f = raw
                    .replace('_', "")
                    .parse::<f64>()
                    .map_err(|_| err_at(format!("invalid Float literal '{raw}'"), Some(span)))?;
                let num = serde_json::Number::from_f64(f)
                    .ok_or_else(|| err_at(format!("non-finite Float '{raw}'"), Some(span)))?;
                Ok(MirExtensionSlotValue::Literal(JsonValue::Number(num)))
            }
            TokenKind::Int => {
                let raw = cursor.bump().unwrap().text.clone();
                let n = raw
                    .replace('_', "")
                    .parse::<i64>()
                    .map_err(|_| err_at(format!("invalid Int literal '{raw}'"), Some(span)))?;
                Ok(MirExtensionSlotValue::Literal(JsonValue::Number(n.into())))
            }
            TokenKind::Ident => {
                let name = tok.text.clone();
                if let Some(val) = lookup_const(ctx, &name)
                    && val.is_number()
                {
                    cursor.bump();
                    return Ok(MirExtensionSlotValue::Literal(val.clone()));
                }
                Err(err_at(
                    format!("expected Float literal, found '{}'", tok.text),
                    Some(span),
                ))
            }
            _ => Err(err_at(
                format!("expected Float literal, found '{}'", tok.text),
                Some(span),
            )),
        },
        SlotType::Bool => match tok.kind {
            TokenKind::Ident if tok.text == "true" || tok.text == "false" => {
                let b = cursor.bump().unwrap().text.clone() == "true";
                Ok(MirExtensionSlotValue::Literal(JsonValue::Bool(b)))
            }
            TokenKind::Ident => {
                let name = tok.text.clone();
                if let Some(val) = lookup_const(ctx, &name)
                    && val.is_boolean()
                {
                    cursor.bump();
                    return Ok(MirExtensionSlotValue::Literal(val.clone()));
                }
                Err(err_at(
                    format!("expected Bool (`true` or `false`), found '{}'", tok.text),
                    Some(span),
                ))
            }
            _ => Err(err_at(
                format!("expected Bool (`true` or `false`), found '{}'", tok.text),
                Some(span),
            )),
        },
        SlotType::Ident => {
            if tok.kind == TokenKind::Ident {
                let id = cursor.bump().unwrap().text.clone();
                Ok(MirExtensionSlotValue::Literal(JsonValue::String(id)))
            } else {
                Err(err_at(
                    format!("expected identifier, found '{}'", tok.text),
                    Some(span),
                ))
            }
        }
        SlotType::Path => {
            if tok.kind != TokenKind::Ident {
                return Err(err_at(
                    format!("expected dotted path, found '{}'", tok.text),
                    Some(span),
                ));
            }
            let mut segments = vec![cursor.bump().unwrap().text.clone()];
            while cursor.eat_punct(".") {
                let seg = cursor
                    .peek()
                    .ok_or_else(|| err_at("expected identifier after '.' in path", Some(span)))?;
                if seg.kind != TokenKind::Ident {
                    return Err(err_at(
                        format!("expected identifier after '.', found '{}'", seg.text),
                        Some(seg.span),
                    ));
                }
                segments.push(cursor.bump().unwrap().text.clone());
            }
            if segments.len() < 2 {
                return Err(err_at(
                    format!("expected dotted path (e.g. `a.b`), found '{}'", segments[0]),
                    Some(span),
                ));
            }
            Ok(MirExtensionSlotValue::Literal(JsonValue::String(
                segments.join("."),
            )))
        }
        SlotType::Enum(variants) => {
            if tok.kind != TokenKind::Ident {
                return Err(err_at(
                    format!(
                        "expected one of: {}; found '{}'",
                        variants.join(", "),
                        tok.text
                    ),
                    Some(span),
                ));
            }
            if variants.contains(&tok.text) {
                let v = cursor.bump().unwrap().text.clone();
                Ok(MirExtensionSlotValue::Literal(JsonValue::String(v)))
            } else {
                Err(err_at(
                    format!(
                        "invalid value '{}'; expected one of: {}",
                        tok.text,
                        variants.join(", ")
                    ),
                    Some(span),
                ))
            }
        }
        SlotType::PrefixedEnum(branches) => parse_prefixed_enum_slot(cursor, branches),
        SlotType::Symbol { kinds, scope } => {
            if !matches!(tok.kind, TokenKind::Ident | TokenKind::QualifiedIdent) {
                return Err(err_at(
                    format!(
                        "expected {} symbol, found '{}'",
                        format_symbol_kinds(kinds),
                        tok.text
                    ),
                    Some(span),
                ));
            }
            let raw = cursor.bump().unwrap().text.clone();
            ctx.index.resolve_symbol(
                &raw,
                kinds,
                *scope,
                ctx.target_name,
                ctx.symbol_map,
                Some(span),
            )
        }
        SlotType::ParamOf(op_slot) => {
            if tok.kind != TokenKind::Ident {
                return Err(err_at(
                    format!("expected parameter name, found '{}'", tok.text),
                    Some(span),
                ));
            }
            let param_name = cursor.bump().unwrap().text.clone();
            let op = match env.get(op_slot) {
                Some(MirExtensionSlotValue::Operation(op)) => op,
                _ => {
                    return Err(err_at(
                        format!(
                            "cannot validate parameter '{param_name}': enclosing operation slot '{op_slot}' is not resolved"
                        ),
                        Some(span),
                    ));
                }
            };
            if !op.params.iter().any(|p| p.name == param_name) {
                let available: Vec<&str> = op.params.iter().map(|p| p.name.as_str()).collect();
                let hint = if available.is_empty() {
                    format!("'{}' declares no parameters", op.symbol)
                } else {
                    format!("declared parameters: {}", available.join(", "))
                };
                return Err(err_at(
                    format!(
                        "operation '{}' has no parameter '{}' ({hint})",
                        op.symbol, param_name
                    ),
                    Some(span),
                ));
            }
            Ok(MirExtensionSlotValue::Literal(JsonValue::String(
                param_name,
            )))
        }
        SlotType::VariantOf(err_slot) => {
            if tok.kind != TokenKind::Ident {
                return Err(err_at(
                    format!("expected variant name, found '{}'", tok.text),
                    Some(span),
                ));
            }
            let variant_name = cursor.bump().unwrap().text.clone();
            let sym = match env.get(err_slot) {
                Some(MirExtensionSlotValue::Symbol(sym)) => sym,
                _ => {
                    return Err(err_at(
                        format!(
                            "cannot validate variant '{variant_name}': enclosing type slot '{err_slot}' is not resolved"
                        ),
                        Some(span),
                    ));
                }
            };
            if !sym.variants.contains(&variant_name) {
                return Err(err_at(
                    format!(
                        "'{}' has no variant '{}'; valid variants: {}",
                        sym.symbol,
                        variant_name,
                        sym.variants.join(", ")
                    ),
                    Some(span),
                ));
            }
            Ok(MirExtensionSlotValue::Literal(JsonValue::String(
                variant_name,
            )))
        }
        SlotType::Call => parse_call_slot(cursor, ctx),
        SlotType::Union(members) => {
            let saved = cursor.pos;
            for m in members {
                cursor.pos = saved;
                if let Ok(val) = parse_slot_value(cursor, m, env, ctx) {
                    return Ok(val);
                }
            }
            cursor.pos = saved;
            Err(err_at(
                format!("unexpected '{}' for union slot", tok.text),
                Some(span),
            ))
        }
    }
}

fn parse_int_slot(
    cursor: &mut TokenCursor<'_>,
    ctx: &ParseContext<'_>,
    range: Option<(i64, i64)>,
) -> Result<MirExtensionSlotValue, GraphemeError> {
    let tok = cursor
        .peek()
        .ok_or_else(|| err_at("expected Int literal", None))?;
    let span = tok.span;
    let n = match tok.kind {
        TokenKind::Int => {
            let raw = cursor.bump().unwrap().text.clone();
            raw.replace('_', "")
                .parse::<i64>()
                .map_err(|_| err_at(format!("invalid Int literal '{raw}'"), Some(span)))?
        }
        TokenKind::Ident => {
            let name = tok.text.clone();
            if let Some(val) = lookup_const(ctx, &name)
                && let Some(i) = val.as_i64()
            {
                cursor.bump();
                i
            } else {
                return Err(err_at(
                    format!("expected Int literal, found '{}'", tok.text),
                    Some(span),
                ));
            }
        }
        _ => {
            return Err(err_at(
                format!("expected Int literal, found '{}'", tok.text),
                Some(span),
            ));
        }
    };
    if let Some((min, max)) = range
        && (n < min || n > max)
    {
        return Err(err_at(
            format!("integer {n} out of allowed range {min}..={max}"),
            Some(span),
        ));
    }
    Ok(MirExtensionSlotValue::Literal(JsonValue::Number(n.into())))
}

fn parse_prefixed_enum_slot(
    cursor: &mut TokenCursor<'_>,
    branches: &[PrefixedEnumBranch],
) -> Result<MirExtensionSlotValue, GraphemeError> {
    let expected_list = || -> String {
        branches
            .iter()
            .map(|b| match b {
                PrefixedEnumBranch::Variant(v) => v.clone(),
                PrefixedEnumBranch::Prefixed { prefix, tail } => format!("{prefix}.<{tail}>"),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };

    let tok = cursor
        .peek()
        .ok_or_else(|| err_at(format!("expected one of: {}", expected_list()), None))?;
    let span = tok.span;
    if tok.kind != TokenKind::Ident {
        return Err(err_at(
            format!("expected one of: {}; found '{}'", expected_list(), tok.text),
            Some(span),
        ));
    }

    let head = cursor.bump().unwrap().text.clone();
    if cursor.eat_punct(".") {
        let tail = cursor
            .peek()
            .ok_or_else(|| err_at(format!("expected identifier after '{head}.'"), Some(span)))?;
        if tail.kind != TokenKind::Ident {
            return Err(err_at(
                format!("expected identifier after '{head}.', found '{}'", tail.text),
                Some(tail.span),
            ));
        }
        let field = cursor.bump().unwrap().text.clone();
        let matched = branches
            .iter()
            .any(|b| matches!(b, PrefixedEnumBranch::Prefixed { prefix, .. } if prefix == &head));
        if !matched {
            return Err(err_at(
                format!(
                    "invalid value '{head}.{field}'; expected one of: {}",
                    expected_list()
                ),
                Some(span),
            ));
        }
        Ok(MirExtensionSlotValue::Prefixed {
            prefix: head,
            field,
        })
    } else {
        let matched = branches
            .iter()
            .any(|b| matches!(b, PrefixedEnumBranch::Variant(v) if v == &head));
        if !matched {
            return Err(err_at(
                format!(
                    "invalid value '{head}'; expected one of: {}",
                    expected_list()
                ),
                Some(span),
            ));
        }
        Ok(MirExtensionSlotValue::Variant { variant: head })
    }
}

fn parse_call_slot(
    cursor: &mut TokenCursor<'_>,
    ctx: &ParseContext<'_>,
) -> Result<MirExtensionSlotValue, GraphemeError> {
    let tok = cursor
        .peek()
        .ok_or_else(|| err_at("expected call target identifier", None))?;
    let span = tok.span;
    if !matches!(tok.kind, TokenKind::Ident | TokenKind::QualifiedIdent) {
        return Err(err_at(
            format!("expected call target identifier, found '{}'", tok.text),
            Some(span),
        ));
    }
    let callee = cursor.bump().unwrap().text.clone();
    let mut args = BTreeMap::new();

    if cursor.eat_punct("(") {
        let mut positional_idx = 0usize;
        while !cursor.is_eof() && !cursor.check_punct(")") {
            let is_named = cursor.peek().is_some_and(|t| t.kind == TokenKind::Ident)
                && cursor.peek_n(1).is_some_and(|t| t.is_punct(":"));
            if is_named {
                let key_tok = cursor.bump().unwrap();
                let key = key_tok.text.clone();
                cursor.bump(); // ':'
                if key.starts_with('$')
                    && key[1..].chars().all(|c| c.is_ascii_digit())
                    && !key[1..].is_empty()
                {
                    return Err(err_at(
                        format!(
                            "named call argument '{key}' collides with positional argument encoding"
                        ),
                        Some(key_tok.span),
                    ));
                }
                if args.contains_key(&key) {
                    return Err(err_at(
                        format!("duplicate named call argument '{key}'"),
                        Some(key_tok.span),
                    ));
                }
                let val = parse_json_literal_value(cursor, ctx)?;
                args.insert(key, val);
            } else {
                let pos_key = format!("${positional_idx}");
                if args.contains_key(&pos_key) {
                    return Err(err_at(
                        format!("duplicate positional call argument {positional_idx}"),
                        cursor.peek().map(|t| t.span),
                    ));
                }
                let val = parse_json_literal_value(cursor, ctx)?;
                args.insert(pos_key, val);
                positional_idx += 1;
            }
            if !cursor.eat_punct(",") {
                break;
            }
        }
        cursor.expect_punct(")")?;
    }

    Ok(MirExtensionSlotValue::Call(MirCallValue {
        call: callee,
        args,
    }))
}

fn parse_json_literal_value(
    cursor: &mut TokenCursor<'_>,
    ctx: &ParseContext<'_>,
) -> Result<JsonValue, GraphemeError> {
    let tok = cursor
        .peek()
        .ok_or_else(|| err_at("expected literal argument value", None))?;
    let span = tok.span;
    match tok.kind {
        TokenKind::String => Ok(JsonValue::String(cursor.bump().unwrap().text.clone())),
        TokenKind::Int => {
            let raw = cursor.bump().unwrap().text.clone();
            let n = raw
                .replace('_', "")
                .parse::<i64>()
                .map_err(|_| err_at(format!("invalid integer '{raw}'"), Some(span)))?;
            Ok(JsonValue::Number(n.into()))
        }
        TokenKind::Float => {
            let raw = cursor.bump().unwrap().text.clone();
            let f = raw
                .replace('_', "")
                .parse::<f64>()
                .map_err(|_| err_at(format!("invalid float '{raw}'"), Some(span)))?;
            let num = serde_json::Number::from_f64(f)
                .ok_or_else(|| err_at(format!("non-finite float '{raw}'"), Some(span)))?;
            Ok(JsonValue::Number(num))
        }
        TokenKind::Ident => {
            let word = cursor.bump().unwrap().text.clone();
            match word.as_str() {
                "true" => Ok(JsonValue::Bool(true)),
                "false" => Ok(JsonValue::Bool(false)),
                "None" => Ok(JsonValue::Null),
                _ => {
                    if let Some(cval) = lookup_const(ctx, &word) {
                        Ok(cval.clone())
                    } else {
                        Err(err_at(
                            format!(
                                "unknown identifier '{word}' in call argument; use a literal, const, list, or object"
                            ),
                            Some(span),
                        ))
                    }
                }
            }
        }
        TokenKind::Punct if tok.text == "[" => {
            cursor.bump();
            let mut items = Vec::new();
            while !cursor.is_eof() && !cursor.check_punct("]") {
                items.push(parse_json_literal_value(cursor, ctx)?);
                if !cursor.eat_punct(",") {
                    break;
                }
            }
            cursor.expect_punct("]")?;
            Ok(JsonValue::Array(items))
        }
        TokenKind::Punct if tok.text == "{" => {
            cursor.bump();
            let mut map = JsonMap::new();
            while !cursor.is_eof() && !cursor.check_punct("}") {
                let key_tok = cursor
                    .peek()
                    .ok_or_else(|| err_at("expected object key in argument literal", Some(span)))?;
                let key = match key_tok.kind {
                    TokenKind::Ident | TokenKind::String => cursor.bump().unwrap().text.clone(),
                    _ => {
                        return Err(err_at(
                            format!("expected object key, found '{}'", key_tok.text),
                            Some(key_tok.span),
                        ));
                    }
                };
                cursor.expect_punct(":")?;
                let val = parse_json_literal_value(cursor, ctx)?;
                map.insert(key, val);
                if !cursor.eat_punct(",") {
                    break;
                }
            }
            cursor.expect_punct("}")?;
            Ok(JsonValue::Object(map))
        }
        _ => Err(err_at(
            format!("unexpected token '{}' in call argument", tok.text),
            Some(span),
        )),
    }
}

// ── Extension Body Lexer (Exact 1-Based File Spans) ──────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Ident,
    QualifiedIdent,
    String,
    Int,
    Float,
    Punct,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    text: String,
    span: SourceSpan,
}

impl Token {
    fn is_punct(&self, p: &str) -> bool {
        self.kind == TokenKind::Punct && self.text == p
    }
}

struct TokenCursor<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> TokenCursor<'a> {
    fn new(tokens: &'a [Token]) -> Self {
        Self { tokens, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn peek_n(&self, offset: usize) -> Option<&'a Token> {
        self.tokens.get(self.pos + offset)
    }

    fn bump(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn check_punct(&self, p: &str) -> bool {
        self.peek().is_some_and(|t| t.is_punct(p))
    }

    fn eat_punct(&mut self, p: &str) -> bool {
        if self.check_punct(p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, p: &str) -> Result<SourceSpan, GraphemeError> {
        match self.peek() {
            Some(tok) if tok.is_punct(p) => {
                let sp = tok.span;
                self.pos += 1;
                Ok(sp)
            }
            Some(tok) => Err(err_at(
                format!("expected '{p}', found '{}'", tok.text),
                Some(tok.span),
            )),
            None => Err(err_at(format!("expected '{p}', found end of input"), None)),
        }
    }
}

fn advance_char(raw: &str, i: &mut usize, line: &mut u32, col: &mut u32) -> Option<char> {
    let ch = raw.get(*i..)?.chars().next()?;
    *i += ch.len_utf8();
    if ch == '\n' {
        *line += 1;
        *col = 1;
    } else {
        *col += 1;
    }
    Some(ch)
}

fn lex_ext_body(raw: &str, start: SourcePos) -> Result<Vec<Token>, GraphemeError> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut line = start.line;
    let mut col = start.column;
    let mut tokens = Vec::new();

    while i < raw.len() {
        let b = bytes[i];
        // Whitespace
        if b == b' ' || b == b'\t' || b == b'\r' {
            advance_char(raw, &mut i, &mut line, &mut col);
            continue;
        }
        if b == b'\n' {
            advance_char(raw, &mut i, &mut line, &mut col);
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            advance_char(raw, &mut i, &mut line, &mut col);
            advance_char(raw, &mut i, &mut line, &mut col);
            while i < raw.len() && bytes[i] != b'\n' {
                advance_char(raw, &mut i, &mut line, &mut col);
            }
            continue;
        }

        let start_line = line;
        let start_col = col;

        // String literal
        if b == b'"' {
            let begin = i;
            advance_char(raw, &mut i, &mut line, &mut col);
            let mut closed = false;
            while i < raw.len() {
                let ch = raw[i..].chars().next().unwrap_or('\0');
                if ch == '\\' {
                    advance_char(raw, &mut i, &mut line, &mut col);
                    if i < raw.len() {
                        advance_char(raw, &mut i, &mut line, &mut col);
                    }
                    continue;
                }
                if ch == '"' {
                    advance_char(raw, &mut i, &mut line, &mut col);
                    closed = true;
                    break;
                }
                advance_char(raw, &mut i, &mut line, &mut col);
            }
            if !closed {
                return Err(err_at(
                    "unterminated string literal in extension body",
                    Some(SourceSpan::point(start_line, start_col)),
                ));
            }
            let slice = &raw[begin..i];
            let decoded = serde_json::from_str::<String>(slice).map_err(|err| {
                err_at(
                    format!("invalid string escape in extension body: {err}"),
                    Some(SourceSpan::point(start_line, start_col)),
                )
            })?;
            tokens.push(Token {
                kind: TokenKind::String,
                text: decoded,
                span: SourceSpan {
                    line: start_line,
                    column: start_col,
                    end_line: line,
                    end_column: col,
                },
            });
            continue;
        }

        // Two-char punctuation (`=>`, `->`). Compare bytes so a 3- or 4-byte
        // UTF-8 character cannot land inside a sliced `&str`.
        if i + 1 < bytes.len() && bytes[i + 1] == b'>' && matches!(bytes[i], b'=' | b'-') {
            let text = if bytes[i] == b'=' { "=>" } else { "->" };
            advance_char(raw, &mut i, &mut line, &mut col);
            advance_char(raw, &mut i, &mut line, &mut col);
            tokens.push(Token {
                kind: TokenKind::Punct,
                text: text.to_string(),
                span: SourceSpan {
                    line: start_line,
                    column: start_col,
                    end_line: line,
                    end_column: col,
                },
            });
            continue;
        }

        // Signed or unsigned number
        if b.is_ascii_digit() || (b == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            let begin = i;
            if b == b'-' {
                advance_char(raw, &mut i, &mut line, &mut col);
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                advance_char(raw, &mut i, &mut line, &mut col);
            }
            let mut is_float = false;
            if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                is_float = true;
                advance_char(raw, &mut i, &mut line, &mut col);
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    advance_char(raw, &mut i, &mut line, &mut col);
                }
            }
            tokens.push(Token {
                kind: if is_float {
                    TokenKind::Float
                } else {
                    TokenKind::Int
                },
                text: raw[begin..i].to_string(),
                span: SourceSpan {
                    line: start_line,
                    column: start_col,
                    end_line: line,
                    end_column: col,
                },
            });
            continue;
        }

        // Identifier or `mod::Ident`
        if b.is_ascii_alphabetic() || b == b'_' {
            let begin = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                advance_char(raw, &mut i, &mut line, &mut col);
            }
            let mut kind = TokenKind::Ident;
            if i + 2 < bytes.len()
                && bytes[i] == b':'
                && bytes[i + 1] == b':'
                && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
            {
                kind = TokenKind::QualifiedIdent;
                advance_char(raw, &mut i, &mut line, &mut col);
                advance_char(raw, &mut i, &mut line, &mut col);
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    advance_char(raw, &mut i, &mut line, &mut col);
                }
            }
            tokens.push(Token {
                kind,
                text: raw[begin..i].to_string(),
                span: SourceSpan {
                    line: start_line,
                    column: start_col,
                    end_line: line,
                    end_column: col,
                },
            });
            continue;
        }

        // Single-char punctuation
        if matches!(
            b,
            b'{' | b'}' | b'(' | b')' | b'[' | b']' | b':' | b'.' | b',' | b';'
        ) {
            let ch = (b as char).to_string();
            advance_char(raw, &mut i, &mut line, &mut col);
            tokens.push(Token {
                kind: TokenKind::Punct,
                text: ch,
                span: SourceSpan {
                    line: start_line,
                    column: start_col,
                    end_line: line,
                    end_column: col,
                },
            });
            continue;
        }

        let ch = raw[i..].chars().next().unwrap_or('?');
        return Err(err_at(
            format!("unexpected character '{ch}' in extension body"),
            Some(SourceSpan::point(start_line, start_col)),
        ));
    }

    Ok(tokens)
}

fn to_mir_span(span: SourceSpan) -> MirSpan {
    MirSpan {
        line: span.line,
        column: span.column,
    }
}

fn err_at(message: impl Into<String>, span: Option<SourceSpan>) -> GraphemeError {
    match span {
        Some(sp) => GraphemeError::type_error_at(message, sp),
        None => GraphemeError::type_error(message),
    }
}

// ── Sandboxed `verify with <fn>` Hook (`grapheme-ext-verify/1`) ──────────

/// Wire schema version for compile-time syntax extension verifiers (RFC-0021).
pub const EXT_VERIFY_VERSION: &str = "grapheme-ext-verify/1";

/// Severity of a diagnostic returned by a syntax extension verifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionVerifySeverity {
    Error,
    Warning,
}

/// Optional 1-based source span attached to a verifier diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionVerifySpan {
    pub line: u32,
    pub column: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_column: Option<u32>,
}

impl ExtensionVerifySpan {
    pub fn to_source_span(self) -> SourceSpan {
        SourceSpan {
            line: self.line,
            column: self.column,
            end_line: self.end_line.unwrap_or(self.line),
            end_column: self.end_column.unwrap_or(self.column),
        }
    }
}

/// One diagnostic emitted by a `verify with <fn>` hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionVerifyDiagnostic {
    pub severity: ExtensionVerifySeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<ExtensionVerifySpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Output JSON envelope returned by a `verify with <fn>` hook.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionVerifyOutput {
    #[serde(default)]
    pub diagnostics: Vec<ExtensionVerifyDiagnostic>,
}

/// Reflected field of an extension target (`Store`, `Struct`, `Database`, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionTargetField {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default)]
    pub optional: bool,
}

/// Reflected error or enum declaration visible to an extension verifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionTargetError {
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
}

/// Compiler reflection snapshot of an extension's `on <Target>` symbol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionTargetReflection {
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<ExtensionTargetField>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<MirResolvedOperation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<ExtensionTargetError>,
}

/// Input JSON envelope passed to a `verify with <fn>` hook (`grapheme-ext-verify/1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionVerifyInput {
    pub schema: String,
    pub verifier: String,
    pub extension: MirExtension,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ExtensionTargetReflection>,
}

/// Pluggable compile-time verifier for `syntax ... { verify with <fn> }`.
///
/// Implemented by the pure zero-grant Wasm sandbox runner in `grapheme-runtime`
/// / `grapheme-cli`, by [`crate::BuiltinApiVerifier`], and by test doubles.
pub trait ExtensionVerifier: Send + Sync + std::fmt::Debug {
    fn verify(
        &self,
        fn_name: &str,
        input: &ExtensionVerifyInput,
    ) -> Result<ExtensionVerifyOutput, String>;
}

/// Reflect the target symbol of `ext` from `hir` for `grapheme-ext-verify/1`.
pub fn build_target_reflection(
    ext: &MirExtension,
    hir: &HirProgram,
) -> Option<ExtensionTargetReflection> {
    let target = ext.target.as_ref()?;
    let index = HirSymbolIndex::build(hir);

    let mut fields = Vec::new();
    match target.kind.as_str() {
        "Store" => {
            if let Some(store) = hir.stores.iter().find(|s| s.name == target.name) {
                for f in &store.fields {
                    fields.push(ExtensionTargetField {
                        name: f.name.clone(),
                        ty: type_ref_label(&f.type_ref),
                        optional: false,
                    });
                }
            }
        }
        "Struct" => {
            if let Some(st) = hir.struct_defs.iter().find(|s| s.name == target.name) {
                for f in &st.fields {
                    fields.push(ExtensionTargetField {
                        name: f.name.clone(),
                        ty: type_ref_label(&f.type_ref),
                        optional: f.optional,
                    });
                }
            }
        }
        "Database" => {
            if let Some(db) = hir.databases.iter().find(|d| d.name == target.name) {
                for table in &db.tables {
                    fields.push(ExtensionTargetField {
                        name: table.name.clone(),
                        ty: format!("Table<{}>", table.name),
                        optional: false,
                    });
                }
            }
        }
        _ => {}
    }

    let mut operations: Vec<MirResolvedOperation> = index
        .operations
        .values()
        .filter(|op| op.target.as_deref() == Some(target.name.as_str()))
        .cloned()
        .collect();
    operations.sort_by(|a, b| a.symbol.cmp(&b.symbol));

    let mut errors: Vec<ExtensionTargetError> = Vec::new();
    for e in &hir.error_defs {
        errors.push(ExtensionTargetError {
            name: e.name.clone(),
            kind: "Error".to_string(),
            variants: e
                .fields
                .iter()
                .filter(|f| f.name != "message")
                .map(|f| f.name.clone())
                .collect(),
        });
    }
    for e in &hir.enum_defs {
        let variants = if !e.variants.is_empty() {
            e.variants.iter().map(|v| v.name.clone()).collect()
        } else {
            e.members.clone()
        };
        errors.push(ExtensionTargetError {
            name: e.name.clone(),
            kind: "Enum".to_string(),
            variants,
        });
    }
    errors.sort_by(|a, b| a.name.cmp(&b.name));

    Some(ExtensionTargetReflection {
        name: target.name.clone(),
        kind: target.kind.clone(),
        fields,
        operations,
        errors,
    })
}

/// Run registered `verify with <fn>` hooks on every lowered [`MirExtension`].
///
/// Any `"error"` diagnostic fails compilation with an exact [`SourceSpan`];
/// `"warning"` diagnostics are returned as [`LintWarning`]s.
pub fn run_extension_verifiers(
    extensions: &[MirExtension],
    hir: &HirProgram,
    catalog: &SyntaxCatalog,
    verifier: Option<&dyn ExtensionVerifier>,
) -> Result<Vec<LintWarning>, GraphemeError> {
    let Some(verifier) = verifier else {
        return Ok(Vec::new());
    };

    let mut warnings = Vec::new();
    for ext in extensions {
        let Some(spec) = catalog.syntax(&ext.keyword) else {
            continue;
        };
        let Some(fn_name) = spec.verify.as_deref() else {
            continue;
        };

        let input = ExtensionVerifyInput {
            schema: EXT_VERIFY_VERSION.to_string(),
            verifier: fn_name.to_string(),
            extension: ext.clone(),
            target: build_target_reflection(ext, hir),
        };

        let ext_fallback_span = ext.span.map(|s| SourceSpan::point(s.line, s.column));
        let output = verifier.verify(fn_name, &input).map_err(|msg| {
            err_at(
                format!(
                    "extension verifier '{}' failed for {} '{}': {msg}",
                    fn_name, ext.keyword, ext.name
                ),
                ext_fallback_span,
            )
        })?;

        for diag in output.diagnostics {
            let formatted = format_verify_diagnostic(&diag);
            match diag.severity {
                ExtensionVerifySeverity::Error => {
                    let span = diag
                        .span
                        .map(ExtensionVerifySpan::to_source_span)
                        .or(ext_fallback_span);
                    return Err(err_at(formatted, span));
                }
                ExtensionVerifySeverity::Warning => {
                    warnings.push(LintWarning {
                        code: diag.code.unwrap_or_else(|| "EXTW01".to_string()),
                        message: formatted,
                        definition: format!("{} {}", ext.keyword, ext.name),
                        pipeline: 0,
                        step: diag.span.map(|s| s.line as usize).unwrap_or(0),
                    });
                }
            }
        }
    }

    Ok(warnings)
}

fn format_verify_diagnostic(diag: &ExtensionVerifyDiagnostic) -> String {
    let mut out = match diag.code.as_deref() {
        Some(code) if !code.is_empty() => format!("[{code}] {}", diag.message),
        _ => diag.message.clone(),
    };
    if let Some(hint) = diag.hint.as_deref()
        && !hint.trim().is_empty()
    {
        out.push_str(&format!("\n  hint: {hint}"));
    }
    out
}
