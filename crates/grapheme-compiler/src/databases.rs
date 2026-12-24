//! Relational database declarations and `grapheme-data/1` plan lowering (RFC-0018).
//!
//! Validates `database` declarations (`Table<T> key <col>`, `relation a.x -> b.y`)
//! and lowers relational `query`/`mutation` bodies on a declared database into
//! typed `MirQueryPlan` / `MirMutationPlan` IR.

use std::collections::{HashMap, HashSet};

use grapheme_artifact::{
    MirColumn, MirDataExpr, MirDatabase, MirJoin, MirJoinKind, MirMutationKind, MirMutationPlan,
    MirOrderBy, MirQueryPlan, MirRelation, MirReturning, MirSelect, MirSortDir, MirTable,
};
use serde_json::Value as JsonValue;

use crate::ast::{
    BinaryOp, DataJoinKind, DataMutationBody, DataMutationKind, DataQueryBody, DataReturning,
    DataSelect, DataSortDir, DatabaseDef, Definition, ExecutableSignature, Program, TypeRef,
    UnaryOp, Value, ValueExpr, ValueVariantPayload,
};
use crate::error::GraphemeError;
use crate::hir::{HirEnumDef, HirExecutable, HirExecutableKind, HirParam, HirStructDef};
use crate::types::{Type, is_assignable, is_keyable, type_ref_label};

/// True when an executable's `on Target` signature names a `database` declared in `program`.
pub fn is_database_bound(program: &Program, signature: Option<&ExecutableSignature>) -> bool {
    let Some(sig) = signature else {
        return false;
    };
    let TypeRef::Named(target) = &sig.input else {
        return false;
    };
    program
        .definitions
        .iter()
        .any(|def| matches!(def, Definition::Database(db) if db.name == *target))
}

#[derive(Clone)]
struct ResolvedTable {
    name: String,
    row_type: String,
    key_field: String,
    /// field_name -> (Type, optional)
    columns: HashMap<String, (Type, bool)>,
}

struct ResolvedDb {
    name: String,
    tables: HashMap<String, ResolvedTable>,
}

struct TypeIndex<'a> {
    structs: HashMap<&'a str, &'a HirStructDef>,
    unit_enums: HashMap<&'a str, HashSet<&'a str>>,
    /// Maps unit variant name -> list of unit enums that define it (for contextual resolution).
    variant_to_enums: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> TypeIndex<'a> {
    fn new(struct_defs: &'a [HirStructDef], enum_defs: &'a [HirEnumDef]) -> Self {
        let structs = struct_defs
            .iter()
            .map(|s| (s.name.as_str(), s))
            .collect::<HashMap<_, _>>();
        let mut unit_enums: HashMap<&'a str, HashSet<&'a str>> = HashMap::new();
        let mut variant_to_enums: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
        for e in enum_defs {
            if e.is_unit_only() {
                let mut set = HashSet::new();
                for v in &e.variants {
                    set.insert(v.name.as_str());
                    variant_to_enums
                        .entry(v.name.as_str())
                        .or_default()
                        .push(e.name.as_str());
                }
                unit_enums.insert(e.name.as_str(), set);
            }
        }
        Self {
            structs,
            unit_enums,
            variant_to_enums,
        }
    }

    fn is_unit_enum(&self, name: &str) -> bool {
        self.unit_enums.contains_key(name)
    }

    fn field_type(field: &crate::hir::HirStructField) -> Type {
        let base = Type::from_type_ref(&field.type_ref);
        if field.optional {
            Type::optional(base)
        } else {
            base
        }
    }
}

/// Validate all `database` declarations and bind + typecheck relational `query`/`mutation`
/// executables targeting them.
pub fn bind_databases(
    program: &Program,
    struct_defs: &[HirStructDef],
    enum_defs: &[HirEnumDef],
    executables: &mut [HirExecutable],
) -> Result<Vec<MirDatabase>, GraphemeError> {
    let type_index = TypeIndex::new(struct_defs, enum_defs);
    let mut mir_databases = Vec::new();
    let mut resolved_dbs: HashMap<String, ResolvedDb> = HashMap::new();

    for def in &program.definitions {
        let Definition::Database(db) = def else {
            continue;
        };
        if resolved_dbs.contains_key(&db.name) {
            return Err(GraphemeError::type_error(format!(
                "error[duplicate_database]: database '{}' is declared more than once",
                db.name
            )));
        }
        let (mir_db, resolved) = lower_database_def(db, &type_index)?;
        mir_databases.push(mir_db);
        resolved_dbs.insert(db.name.clone(), resolved);
    }

    // Collect AST relational bodies by executable name for binding.
    let mut ast_queries: HashMap<&str, &DataQueryBody> = HashMap::new();
    let mut ast_mutations: HashMap<&str, &DataMutationBody> = HashMap::new();
    for def in &program.definitions {
        match def {
            Definition::Query(q) => {
                if let Some(body) = &q.data_query {
                    ast_queries.insert(q.name.as_str(), body);
                }
            }
            Definition::Mutation(m) => {
                if let Some(body) = &m.data_mutation {
                    ast_mutations.insert(m.name.as_str(), body);
                }
            }
            _ => {}
        }
    }

    for exec in executables.iter_mut() {
        let target_db_name = match &exec.input_type {
            Some(TypeRef::Named(name)) if resolved_dbs.contains_key(name) => Some(name.clone()),
            _ => None,
        };

        let has_data_query = ast_queries.contains_key(exec.name.as_str());
        let has_data_mutation = ast_mutations.contains_key(exec.name.as_str());

        if has_data_query || has_data_mutation {
            let Some(db_name) = target_db_name.as_deref() else {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_database]: relational operation '{}' must declare `on <Database>` targeting a declared database",
                    exec.name
                )));
            };
            let db = resolved_dbs.get(db_name).unwrap();
            exec.database = Some(db_name.to_string());

            if let Some(body) = ast_queries.get(exec.name.as_str()) {
                if exec.kind != HirExecutableKind::Query {
                    return Err(GraphemeError::type_error(format!(
                        "error[invalid_data_op]: relational query body is only allowed in `query`, not '{}'",
                        exec.name
                    )));
                }
                let plan = lower_query_plan(exec, db, body, &type_index)?;
                exec.data_query = Some(plan);
            } else if let Some(body) = ast_mutations.get(exec.name.as_str()) {
                if exec.kind != HirExecutableKind::Mutation {
                    return Err(GraphemeError::type_error(format!(
                        "error[invalid_data_op]: relational mutation body is only allowed in `mutation`, not '{}'",
                        exec.name
                    )));
                }
                let plan = lower_mutation_plan(exec, db, body, &type_index)?;
                exec.data_mutation = Some(plan);
            }
        } else if let Some(db_name) = target_db_name {
            return Err(GraphemeError::type_error(format!(
                "error[invalid_database_body]: '{}' targets database '{}' but does not have a relational query/mutation body",
                exec.name, db_name
            )));
        }
    }

    Ok(mir_databases)
}

fn lower_database_def(
    db: &DatabaseDef,
    types: &TypeIndex<'_>,
) -> Result<(MirDatabase, ResolvedDb), GraphemeError> {
    let mut mir_tables = Vec::new();
    let mut resolved_tables: HashMap<String, ResolvedTable> = HashMap::new();

    for table in &db.tables {
        if resolved_tables.contains_key(&table.name) {
            return Err(GraphemeError::type_error(format!(
                "error[duplicate_table]: table '{}' is declared more than once in database '{}'",
                table.name, db.name
            )));
        }
        let Some(row_struct) = types.structs.get(table.row_type.as_str()) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_row_type]: table '{}.{}' references unknown struct '{}'",
                db.name, table.name, table.row_type
            )));
        };

        let mut columns_map = HashMap::new();
        let mut mir_columns = Vec::new();
        let mut key_found: Option<(Type, bool)> = None;

        for field in &row_struct.fields {
            let ty = TypeIndex::field_type(field);
            if field.name == table.key_field {
                key_found = Some((ty.clone(), field.optional));
            }
            columns_map.insert(field.name.clone(), (ty, field.optional));
            mir_columns.push(MirColumn {
                name: field.name.clone(),
                type_name: type_ref_label(&field.type_ref),
                optional: field.optional || matches!(field.type_ref, TypeRef::Optional(_)),
            });
        }

        let Some((key_ty, key_optional)) = key_found else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_key_column]: table '{}.{}' key '{}' does not exist on struct '{}'",
                db.name, table.name, table.key_field, table.row_type
            )));
        };
        if key_optional || matches!(key_ty, Type::Optional(_)) {
            return Err(GraphemeError::type_error(format!(
                "error[optional_key_column]: table '{}.{}' key '{}' cannot be optional (type '{}')",
                db.name, table.name, table.key_field, key_ty
            )));
        }
        if !is_keyable(&key_ty, |name| types.is_unit_enum(name)) {
            return Err(GraphemeError::type_error(format!(
                "error[non_keyable_column]: table '{}.{}' key '{}' has non-keyable type '{}'",
                db.name, table.name, table.key_field, key_ty
            )));
        }

        mir_tables.push(MirTable {
            name: table.name.clone(),
            row_type: table.row_type.clone(),
            key_field: table.key_field.clone(),
            columns: mir_columns,
        });
        resolved_tables.insert(
            table.name.clone(),
            ResolvedTable {
                name: table.name.clone(),
                row_type: table.row_type.clone(),
                key_field: table.key_field.clone(),
                columns: columns_map,
            },
        );
    }

    let mut mir_relations = Vec::new();
    for rel in &db.relations {
        let Some(from_tbl) = resolved_tables.get(&rel.from_table) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_table]: relation in database '{}' references unknown table '{}'",
                db.name, rel.from_table
            )));
        };
        let Some(to_tbl) = resolved_tables.get(&rel.to_table) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_table]: relation in database '{}' references unknown table '{}'",
                db.name, rel.to_table
            )));
        };
        let Some((from_ty, _)) = from_tbl.columns.get(&rel.from_column) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_column]: relation references unknown column '{}.{}'",
                rel.from_table, rel.from_column
            )));
        };
        let Some((to_ty, _)) = to_tbl.columns.get(&rel.to_column) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_column]: relation references unknown column '{}.{}'",
                rel.to_table, rel.to_column
            )));
        };
        if rel.to_column != to_tbl.key_field {
            return Err(GraphemeError::type_error(format!(
                "error[relation_target_not_key]: relation target '{}.{}' must be the primary key '{}' of table '{}'",
                rel.to_table, rel.to_column, to_tbl.key_field, to_tbl.name
            )));
        }

        let unwrapped_from = match from_ty {
            Type::Optional(inner) => inner.as_ref(),
            other => other,
        };
        if unwrapped_from != to_ty {
            return Err(GraphemeError::type_error(format!(
                "error[relation_type_mismatch]: relation '{}.{}' (type '{}') is incompatible with '{}.{}' (type '{}')",
                rel.from_table, rel.from_column, from_ty, rel.to_table, rel.to_column, to_ty
            )));
        }

        mir_relations.push(MirRelation {
            from_table: rel.from_table.clone(),
            from_column: rel.from_column.clone(),
            to_table: rel.to_table.clone(),
            to_column: rel.to_column.clone(),
        });
    }

    Ok((
        MirDatabase {
            name: db.name.clone(),
            tables: mir_tables,
            relations: mir_relations,
        },
        ResolvedDb {
            name: db.name.clone(),
            tables: resolved_tables,
        },
    ))
}

struct AliasBinding<'a> {
    table: &'a ResolvedTable,
    nullable: bool,
}

struct ExprScope<'a> {
    op_name: &'a str,
    params: HashMap<&'a str, Type>,
    /// Query alias bindings (`alias -> table`). Empty in single-table mutations.
    aliases: HashMap<String, AliasBinding<'a>>,
    /// Direct table columns in scope (used in mutations where columns are referenced bare).
    bare_table: Option<(&'a str, &'a ResolvedTable)>,
    types: &'a TypeIndex<'a>,
}

impl<'a> ExprScope<'a> {
    fn from_params(op_name: &'a str, params: &'a [HirParam], types: &'a TypeIndex<'a>) -> Self {
        let map = params
            .iter()
            .map(|p| (p.name.as_str(), Type::from_type_ref(&p.type_ref)))
            .collect();
        Self {
            op_name,
            params: map,
            aliases: HashMap::new(),
            bare_table: None,
            types,
        }
    }

    fn lower_expr(
        &self,
        value: &Value,
        expected: Option<&Type>,
    ) -> Result<(MirDataExpr, Type), GraphemeError> {
        match value {
            Value::Int(n) => Ok((
                MirDataExpr::Literal {
                    value: JsonValue::from(*n),
                },
                Type::Int,
            )),
            Value::UInt(n) => Ok((
                MirDataExpr::Literal {
                    value: JsonValue::from(*n),
                },
                Type::Int,
            )),
            Value::SizedInt { bits, kind } => Ok((
                MirDataExpr::Literal {
                    value: if kind.is_signed_int() {
                        JsonValue::from(*bits as i64)
                    } else {
                        JsonValue::from(*bits)
                    },
                },
                Type::Sized(*kind),
            )),
            Value::Float(f) => Ok((
                MirDataExpr::Literal {
                    value: serde_json::Number::from_f64(*f)
                        .map(JsonValue::Number)
                        .unwrap_or(JsonValue::Null),
                },
                Type::Float,
            )),
            Value::SizedFloat { value, kind } => Ok((
                MirDataExpr::Literal {
                    value: serde_json::Number::from_f64(*value)
                        .map(JsonValue::Number)
                        .unwrap_or(JsonValue::Null),
                },
                Type::Sized(*kind),
            )),
            Value::Bool(b) => Ok((
                MirDataExpr::Literal {
                    value: JsonValue::Bool(*b),
                },
                Type::Bool,
            )),
            Value::String(s) => Ok((
                MirDataExpr::Literal {
                    value: JsonValue::String(s.clone()),
                },
                Type::String,
            )),
            Value::Char(c) => Ok((
                MirDataExpr::Literal {
                    value: JsonValue::String(c.to_string()),
                },
                Type::Char,
            )),
            Value::None => Ok((
                MirDataExpr::Literal {
                    value: JsonValue::Null,
                },
                Type::None,
            )),
            Value::Variable(name) => {
                if let Some(ty) = self.params.get(name.as_str()) {
                    Ok((MirDataExpr::Param { name: name.clone() }, ty.clone()))
                } else {
                    Err(GraphemeError::type_error(format!(
                        "error[unknown_data_param]: relational operation '{}' references unknown parameter '${name}'",
                        self.op_name
                    )))
                }
            }
            Value::Path(path) => {
                let parts: Vec<&str> = path.split('.').collect();
                if parts.len() != 2 {
                    return Err(GraphemeError::type_error(format!(
                        "error[invalid_data_path]: unsupported path '{path}' in relational operation '{}'",
                        self.op_name
                    )));
                }
                let (root, field) = (parts[0], parts[1]);
                if let Some(binding) = self.aliases.get(root) {
                    let Some((col_ty, _)) = binding.table.columns.get(field) else {
                        return Err(GraphemeError::type_error(format!(
                            "error[unknown_column]: alias '{root}' (table '{}', row '{}') has no column '{field}'",
                            binding.table.name, binding.table.row_type
                        )));
                    };
                    let ty = if binding.nullable {
                        Type::optional(col_ty.clone())
                    } else {
                        col_ty.clone()
                    };
                    return Ok((
                        MirDataExpr::Column {
                            alias: Some(root.to_string()),
                            field: field.to_string(),
                        },
                        ty,
                    ));
                }
                if let Some(variants) = self.types.unit_enums.get(root) {
                    if variants.contains(field) {
                        return Ok((
                            MirDataExpr::Literal {
                                value: JsonValue::String(field.to_string()),
                            },
                            Type::Named(root.to_string()),
                        ));
                    }
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_variant]: enum '{root}' has no variant '{field}'"
                    )));
                }
                Err(GraphemeError::type_error(format!(
                    "error[unknown_alias]: unknown table alias or enum '{root}' in '{path}' in relational operation '{}'",
                    self.op_name
                )))
            }
            Value::Variant {
                enum_name,
                variant,
                payload,
            } => {
                if !matches!(payload, ValueVariantPayload::Unit) {
                    return Err(GraphemeError::type_error(format!(
                        "error[unsupported_data_expr]: non-unit enum variant '{enum_name}::{variant}' is not supported in relational expressions"
                    )));
                }
                let Some(variants) = self.types.unit_enums.get(enum_name.as_str()) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_enum]: unknown unit enum '{enum_name}'"
                    )));
                };
                if !variants.contains(variant.as_str()) {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_variant]: enum '{enum_name}' has no variant '{variant}'"
                    )));
                }
                Ok((
                    MirDataExpr::Literal {
                        value: JsonValue::String(variant.clone()),
                    },
                    Type::Named(enum_name.clone()),
                ))
            }
            Value::Symbol(sym) => {
                // 1. Bare column on target table in mutations.
                if let Some((_, table)) = self.bare_table
                    && let Some((col_ty, _)) = table.columns.get(sym.as_str())
                {
                    return Ok((
                        MirDataExpr::Column {
                            alias: None,
                            field: sym.clone(),
                        },
                        col_ty.clone(),
                    ));
                }
                // 2. Contextual unit enum variant when expected type is a unit enum.
                if let Some(exp) = expected {
                    let unwrapped = match exp {
                        Type::Optional(inner) => inner.as_ref(),
                        other => other,
                    };
                    if let Type::Named(enum_name) = unwrapped
                        && let Some(variants) = self.types.unit_enums.get(enum_name.as_str())
                        && variants.contains(sym.as_str())
                    {
                        return Ok((
                            MirDataExpr::Literal {
                                value: JsonValue::String(sym.clone()),
                            },
                            Type::Named(enum_name.clone()),
                        ));
                    }
                }
                // 3. Unambiguous unit enum variant even without expected type.
                if let Some(enums) = self.types.variant_to_enums.get(sym.as_str())
                    && enums.len() == 1
                {
                    let enum_name = enums[0];
                    return Ok((
                        MirDataExpr::Literal {
                            value: JsonValue::String(sym.clone()),
                        },
                        Type::Named(enum_name.to_string()),
                    ));
                }
                // 4. Helpful diagnostic if user forgot `$` before a parameter name (RFC-0018).
                if self.params.contains_key(sym.as_str()) {
                    return Err(GraphemeError::type_error(format!(
                        "error[bare_data_param]: parameter '{sym}' must be referenced as '${sym}' in relational operation '{}'",
                        self.op_name
                    )));
                }
                Err(GraphemeError::type_error(format!(
                    "error[unknown_identifier]: unresolved identifier '{sym}' in relational operation '{}'",
                    self.op_name
                )))
            }
            Value::Expr(expr) => match expr.as_ref() {
                ValueExpr::Unary(op, inner) => {
                    let (inner_ir, inner_ty) = self.lower_expr(inner, None)?;
                    let (op_str, result_ty) = match op {
                        UnaryOp::Not => {
                            if inner_ty != Type::Bool {
                                return Err(GraphemeError::type_error(format!(
                                    "error[type_mismatch]: '!' expects Bool, got '{inner_ty}'"
                                )));
                            }
                            ("!", Type::Bool)
                        }
                        UnaryOp::Neg => {
                            if !matches!(inner_ty, Type::Int | Type::Float | Type::Sized(_)) {
                                return Err(GraphemeError::type_error(format!(
                                    "error[type_mismatch]: unary '-' expects numeric type, got '{inner_ty}'"
                                )));
                            }
                            ("neg", inner_ty)
                        }
                        UnaryOp::BitNot => {
                            return Err(GraphemeError::type_error(
                                "error[unsupported_data_expr]: bitwise '~' is not supported in relational expressions"
                                    .to_string(),
                            ));
                        }
                    };
                    Ok((
                        MirDataExpr::Unary {
                            op: op_str.to_string(),
                            expr: Box::new(inner_ir),
                        },
                        result_ty,
                    ))
                }
                ValueExpr::Binary(op, left, right) => self.lower_binary(*op, left, right),
                _ => Err(GraphemeError::type_error(format!(
                    "error[unsupported_data_expr]: expression is not supported in relational operation '{}'",
                    self.op_name
                ))),
            },
            _ => Err(GraphemeError::type_error(format!(
                "error[unsupported_data_expr]: unsupported literal/expression in relational operation '{}'",
                self.op_name
            ))),
        }
    }

    fn lower_binary(
        &self,
        op: BinaryOp,
        left: &Value,
        right: &Value,
    ) -> Result<(MirDataExpr, Type), GraphemeError> {
        let (l_ir, l_ty, r_ir, r_ty) = match op {
            BinaryOp::Eq | BinaryOp::Ne => {
                // Allow contextual enum variant resolution on either side of `==` / `!=`.
                match self.lower_expr(left, None) {
                    Ok((li, lt)) => {
                        let (ri, rt) = self.lower_expr(right, Some(&lt))?;
                        (li, lt, ri, rt)
                    }
                    Err(left_err) => {
                        let (ri, rt) = self.lower_expr(right, None).map_err(|_| left_err)?;
                        let (li, lt) = self.lower_expr(left, Some(&rt))?;
                        (li, lt, ri, rt)
                    }
                }
            }
            _ => {
                let (li, lt) = self.lower_expr(left, None)?;
                let (ri, rt) = self.lower_expr(right, None)?;
                (li, lt, ri, rt)
            }
        };

        let result_ty = match op {
            BinaryOp::And | BinaryOp::Or => {
                if l_ty != Type::Bool || r_ty != Type::Bool {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: '{}' expects Bool operands, got '{l_ty}' and '{r_ty}'",
                        op.as_str()
                    )));
                }
                Type::Bool
            }
            BinaryOp::Eq | BinaryOp::Ne => {
                let compatible = is_assignable(&l_ty, &r_ty)
                    || is_assignable(&r_ty, &l_ty)
                    || matches!((&l_ty, &r_ty), (Type::Optional(a), b) if is_assignable(b, a))
                    || matches!((&l_ty, &r_ty), (a, Type::Optional(b)) if is_assignable(a, b));
                if !compatible {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: cannot compare '{l_ty}' and '{r_ty}' with '{}'",
                        op.as_str()
                    )));
                }
                Type::Bool
            }
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                let compatible = is_assignable(&l_ty, &r_ty) || is_assignable(&r_ty, &l_ty);
                if !compatible {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: cannot order '{l_ty}' and '{r_ty}' with '{}'",
                        op.as_str()
                    )));
                }
                Type::Bool
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
                match (&l_ty, &r_ty) {
                    (Type::Int, Type::Int) => Type::Int,
                    (Type::Float, Type::Float)
                    | (Type::Int, Type::Float)
                    | (Type::Float, Type::Int) => Type::Float,
                    (Type::Sized(a), Type::Sized(b)) if a == b => Type::Sized(*a),
                    (Type::String, Type::String) if op == BinaryOp::Add => Type::String,
                    _ => {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: operator '{}' cannot be applied to '{l_ty}' and '{r_ty}'",
                            op.as_str()
                        )));
                    }
                }
            }
            BinaryOp::Coalesce => {
                crate::types::coalesce_type(&l_ty, &r_ty).map_err(GraphemeError::type_error)?
            }
            _ => {
                return Err(GraphemeError::type_error(format!(
                    "error[unsupported_data_expr]: operator '{}' is not supported in relational expressions",
                    op.as_str()
                )));
            }
        };

        Ok((
            MirDataExpr::Binary {
                op: op.as_str().to_string(),
                left: Box::new(l_ir),
                right: Box::new(r_ir),
            },
            result_ty,
        ))
    }
}

fn lower_query_plan(
    exec: &HirExecutable,
    db: &ResolvedDb,
    body: &DataQueryBody,
    types: &TypeIndex<'_>,
) -> Result<MirQueryPlan, GraphemeError> {
    let Some(from_table) = db.tables.get(&body.table) else {
        return Err(GraphemeError::type_error(format!(
            "error[unknown_table]: query '{}' references unknown table '{}' in database '{}'",
            exec.name, body.table, db.name
        )));
    };

    let mut scope = ExprScope::from_params(&exec.name, &exec.params, types);
    scope.aliases.insert(
        body.alias.clone(),
        AliasBinding {
            table: from_table,
            nullable: false,
        },
    );

    let mut mir_joins = Vec::new();
    for join in &body.joins {
        if scope.aliases.contains_key(&join.alias) {
            return Err(GraphemeError::type_error(format!(
                "error[duplicate_alias]: join alias '{}' is already bound in query '{}'",
                join.alias, exec.name
            )));
        }
        let Some(join_table) = db.tables.get(&join.table) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_table]: query '{}' join references unknown table '{}' in database '{}'",
                exec.name, join.table, db.name
            )));
        };
        let nullable = join.kind == DataJoinKind::Left;
        // Temporarily bind non-nullable while checking `on` predicate (standard SQL join semantics),
        // then lift to nullable for subsequent clauses if `left join`.
        scope.aliases.insert(
            join.alias.clone(),
            AliasBinding {
                table: join_table,
                nullable: false,
            },
        );
        let (on_ir, on_ty) = scope.lower_expr(&join.on, Some(&Type::Bool))?;
        if on_ty != Type::Bool {
            return Err(GraphemeError::type_error(format!(
                "error[type_mismatch]: join `on` predicate in query '{}' must be Bool, got '{on_ty}'",
                exec.name
            )));
        }
        if nullable {
            scope.aliases.get_mut(&join.alias).unwrap().nullable = true;
        }
        mir_joins.push(MirJoin {
            kind: match join.kind {
                DataJoinKind::Inner => MirJoinKind::Inner,
                DataJoinKind::Left => MirJoinKind::Left,
            },
            alias: join.alias.clone(),
            table: join.table.clone(),
            on: on_ir,
        });
    }

    let filter = match &body.filter {
        Some(f) => {
            let (f_ir, f_ty) = scope.lower_expr(f, Some(&Type::Bool))?;
            if f_ty != Type::Bool {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: `where` clause in query '{}' must be Bool, got '{f_ty}'",
                    exec.name
                )));
            }
            Some(f_ir)
        }
        None => None,
    };

    let mut order_by = Vec::new();
    for item in &body.order_by {
        let (expr_ir, _expr_ty) = scope.lower_expr(&item.expr, None)?;
        order_by.push(MirOrderBy {
            expr: expr_ir,
            dir: match item.dir {
                DataSortDir::Asc => MirSortDir::Asc,
                DataSortDir::Desc => MirSortDir::Desc,
            },
        });
    }

    let skip = match &body.skip {
        Some(s) => {
            let (s_ir, s_ty) = scope.lower_expr(s, Some(&Type::Int))?;
            if !is_assignable(&s_ty, &Type::Int) {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: `skip` in query '{}' expects Int, got '{s_ty}'",
                    exec.name
                )));
            }
            Some(s_ir)
        }
        None => None,
    };

    let take = match &body.take {
        Some(t) => {
            let (t_ir, t_ty) = scope.lower_expr(t, Some(&Type::Int))?;
            if !is_assignable(&t_ty, &Type::Int) {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: `take` in query '{}' expects Int, got '{t_ty}'",
                    exec.name
                )));
            }
            Some(t_ir)
        }
        None => None,
    };

    let (select_ir, selected_ty) = match &body.select {
        DataSelect::Value(Value::Symbol(sym)) if scope.aliases.contains_key(sym.as_str()) => {
            let binding = scope.aliases.get(sym.as_str()).unwrap();
            let base = Type::Named(binding.table.row_type.clone());
            let ty = if binding.nullable {
                Type::optional(base)
            } else {
                base
            };
            (MirSelect::Alias { alias: sym.clone() }, ty)
        }
        DataSelect::Value(val) => {
            let (expr_ir, ty) = scope.lower_expr(val, None)?;
            (MirSelect::Expr { expr: expr_ir }, ty)
        }
        DataSelect::Struct { type_name, fields } => {
            let Some(target_struct) = types.structs.get(type_name.as_str()) else {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_struct]: `select` projection in query '{}' references unknown struct '{type_name}'",
                    exec.name
                )));
            };
            let struct_fields: HashMap<&str, (&crate::hir::HirStructField, Type)> = target_struct
                .fields
                .iter()
                .map(|f| (f.name.as_str(), (f, TypeIndex::field_type(f))))
                .collect();
            let mut seen = HashSet::new();
            let mut lowered_fields = Vec::new();
            for (fname, fval) in fields {
                if !seen.insert(fname.as_str()) {
                    return Err(GraphemeError::type_error(format!(
                        "error[duplicate_field]: duplicate field '{fname}' in `select {type_name}` in query '{}'",
                        exec.name
                    )));
                }
                let Some((_, expected_ty)) = struct_fields.get(fname.as_str()) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_field]: struct '{type_name}' has no field '{fname}' in query '{}'",
                        exec.name
                    )));
                };
                let (val_ir, val_ty) = scope.lower_expr(fval, Some(expected_ty))?;
                if !is_assignable(&val_ty, expected_ty) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: field '{type_name}.{fname}' expects '{expected_ty}', got '{val_ty}' in query '{}'",
                        exec.name
                    )));
                }
                lowered_fields.push((fname.clone(), val_ir));
            }
            for f in &target_struct.fields {
                if !f.optional
                    && !matches!(f.type_ref, TypeRef::Optional(_))
                    && !seen.contains(f.name.as_str())
                {
                    return Err(GraphemeError::type_error(format!(
                        "error[missing_field]: `select {type_name}` in query '{}' is missing required field '{}'",
                        exec.name, f.name
                    )));
                }
            }
            (
                MirSelect::Struct {
                    type_name: type_name.clone(),
                    fields: lowered_fields,
                },
                Type::Named(type_name.clone()),
            )
        }
    };

    // Validate query return type `[SelectedType]`.
    let Some(ret_ref) = &exec.output_type else {
        return Err(GraphemeError::type_error(format!(
            "error[missing_return_type]: relational query '{}' must declare return type `-> [T]`",
            exec.name
        )));
    };
    let ret_ty = Type::from_type_ref(ret_ref);
    let expected_ret = Type::List(Box::new(selected_ty.clone()));
    if !is_assignable(&expected_ret, &ret_ty) {
        return Err(GraphemeError::type_error(format!(
            "error[type_mismatch]: query '{}' selects '{expected_ret}', which is incompatible with declared return type '{ret_ty}'",
            exec.name
        )));
    }

    Ok(MirQueryPlan {
        database: db.name.clone(),
        alias: body.alias.clone(),
        table: body.table.clone(),
        joins: mir_joins,
        filter,
        order_by,
        skip,
        take,
        select: select_ir,
        return_type: type_ref_label(ret_ref),
    })
}

fn lower_mutation_plan(
    exec: &HirExecutable,
    db: &ResolvedDb,
    body: &DataMutationBody,
    types: &TypeIndex<'_>,
) -> Result<MirMutationPlan, GraphemeError> {
    let Some(table) = db.tables.get(&body.table) else {
        return Err(GraphemeError::type_error(format!(
            "error[unknown_table]: mutation '{}' references unknown table '{}' in database '{}'",
            exec.name, body.table, db.name
        )));
    };
    let row_struct = types.structs.get(table.row_type.as_str()).unwrap();

    let mut scope = ExprScope::from_params(&exec.name, &exec.params, types);
    scope.bare_table = Some((table.name.as_str(), table));

    let filter = match body.kind {
        DataMutationKind::Insert => None,
        DataMutationKind::Update | DataMutationKind::Delete => {
            let Some(f) = &body.filter else {
                return Err(GraphemeError::type_error(format!(
                    "error[unfiltered_mutation]: {} mutation '{}' requires an explicit `where` clause in v1 (use `where true` for full-table writes)",
                    if body.kind == DataMutationKind::Update {
                        "update"
                    } else {
                        "delete"
                    },
                    exec.name
                )));
            };
            let (f_ir, f_ty) = scope.lower_expr(f, Some(&Type::Bool))?;
            if f_ty != Type::Bool {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: `where` clause in mutation '{}' must be Bool, got '{f_ty}'",
                    exec.name
                )));
            }
            Some(f_ir)
        }
    };

    let mut assignments = Vec::new();
    match body.kind {
        DataMutationKind::Insert => {
            let mut seen = HashSet::new();
            for (col, val) in &body.assignments {
                if !seen.insert(col.as_str()) {
                    return Err(GraphemeError::type_error(format!(
                        "error[duplicate_field]: duplicate column '{col}' in `insert` mutation '{}'",
                        exec.name
                    )));
                }
                let Some((col_ty, _)) = table.columns.get(col.as_str()) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_column]: table '{}' has no column '{col}' in mutation '{}'",
                        table.name, exec.name
                    )));
                };
                let (v_ir, v_ty) = scope.lower_expr(val, Some(col_ty))?;
                if !is_assignable(&v_ty, col_ty) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: column '{}.{col}' expects '{col_ty}', got '{v_ty}' in mutation '{}'",
                        table.name, exec.name
                    )));
                }
                assignments.push((col.clone(), v_ir));
            }
            for f in &row_struct.fields {
                if !f.optional
                    && !matches!(f.type_ref, TypeRef::Optional(_))
                    && !seen.contains(f.name.as_str())
                {
                    return Err(GraphemeError::type_error(format!(
                        "error[missing_field]: `insert {}` in mutation '{}' is missing required column '{}'",
                        table.name, exec.name, f.name
                    )));
                }
            }
        }
        DataMutationKind::Update => {
            if body.assignments.is_empty() {
                return Err(GraphemeError::type_error(format!(
                    "error[empty_set]: `update` mutation '{}' must assign at least one column in `set {{ ... }}`",
                    exec.name
                )));
            }
            let mut seen = HashSet::new();
            for (col, val) in &body.assignments {
                if !seen.insert(col.as_str()) {
                    return Err(GraphemeError::type_error(format!(
                        "error[duplicate_field]: duplicate column '{col}' in `set` of mutation '{}'",
                        exec.name
                    )));
                }
                let Some((col_ty, _)) = table.columns.get(col.as_str()) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_column]: table '{}' has no column '{col}' in mutation '{}'",
                        table.name, exec.name
                    )));
                };
                let (v_ir, v_ty) = scope.lower_expr(val, Some(col_ty))?;
                if !is_assignable(&v_ty, col_ty) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: column '{}.{col}' expects '{col_ty}', got '{v_ty}' in mutation '{}'",
                        table.name, exec.name
                    )));
                }
                assignments.push((col.clone(), v_ir));
            }
        }
        DataMutationKind::Delete => {}
    }

    let returning = match body.returning.unwrap_or(DataReturning::None) {
        DataReturning::One => MirReturning::One,
        DataReturning::Many => MirReturning::Many,
        DataReturning::Count => MirReturning::Count,
        DataReturning::None => MirReturning::None,
    };

    let row_ty = Type::Named(table.row_type.clone());
    let expected_ret = match (&body.kind, &returning) {
        (DataMutationKind::Insert, MirReturning::One) => row_ty.clone(),
        (_, MirReturning::One) => Type::optional(row_ty.clone()),
        (_, MirReturning::Many) => Type::List(Box::new(row_ty.clone())),
        (_, MirReturning::Count) => Type::Int,
        (_, MirReturning::None) => Type::None,
    };

    let return_type_label = match &exec.output_type {
        Some(ret_ref) => {
            let ret_ty = Type::from_type_ref(ret_ref);
            if !is_assignable(&expected_ret, &ret_ty) {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: mutation '{}' returns '{expected_ret}', which is incompatible with declared return type '{ret_ty}'",
                    exec.name
                )));
            }
            type_ref_label(ret_ref)
        }
        None => {
            if returning != MirReturning::None {
                return Err(GraphemeError::type_error(format!(
                    "error[missing_return_type]: mutation '{}' uses `returning` and must declare return type `-> {expected_ret}`",
                    exec.name
                )));
            }
            "None".to_string()
        }
    };

    Ok(MirMutationPlan {
        database: db.name.clone(),
        kind: match body.kind {
            DataMutationKind::Insert => MirMutationKind::Insert,
            DataMutationKind::Update => MirMutationKind::Update,
            DataMutationKind::Delete => MirMutationKind::Delete,
        },
        table: body.table.clone(),
        filter,
        assignments,
        returning,
        return_type: return_type_label,
    })
}
