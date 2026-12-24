//! Compile `grapheme-data/1` plans to parameterized SQL (RFC-0018 Phase 3).
//!
//! Parameter values travel only as bind slots (`$1` / `?1`). SQL text never
//! interpolates `$param` values, literals, or identifiers from untrusted input.

use std::collections::BTreeMap;

use grapheme_artifact::{
    MirDataExpr, MirDatabase, MirJoinKind, MirMutationKind, MirMutationPlan, MirQueryPlan,
    MirReturning, MirSelect, MirSortDir, MirTable,
};
use serde_json::Value as JsonValue;

/// SQL dialect for placeholder style and a few statement differences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDialect {
    Postgres,
    Sqlite,
}

impl SqlDialect {
    pub fn from_connection_url(url: &str) -> Self {
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("postgres:") || lower.starts_with("postgresql:") {
            Self::Postgres
        } else {
            Self::Sqlite
        }
    }

    fn placeholder(self, index: usize) -> String {
        match self {
            Self::Postgres => format!("${index}"),
            Self::Sqlite => format!("?{index}"),
        }
    }
}

/// Parameterized SQL plus bind values, in placeholder order.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledSql {
    pub sql: String,
    pub params: Vec<JsonValue>,
}

struct Compiler<'a> {
    dialect: SqlDialect,
    db: &'a MirDatabase,
    params_in: &'a BTreeMap<String, JsonValue>,
    binds: Vec<JsonValue>,
    mutation_table: Option<&'a str>,
}

impl<'a> Compiler<'a> {
    fn new(
        dialect: SqlDialect,
        db: &'a MirDatabase,
        params_in: &'a BTreeMap<String, JsonValue>,
    ) -> Self {
        Self {
            dialect,
            db,
            params_in,
            binds: Vec::new(),
            mutation_table: None,
        }
    }

    fn bind(&mut self, value: JsonValue) -> String {
        self.binds.push(value);
        self.dialect.placeholder(self.binds.len())
    }

    fn table(&self, name: &str) -> Result<&'a MirTable, String> {
        self.db
            .tables
            .iter()
            .find(|table| table.name == name)
            .ok_or_else(|| format!("database '{}' has no table '{name}'", self.db.name))
    }
}

/// Compile a query plan. Literals and `$param` values become bind slots.
pub fn compile_query(
    dialect: SqlDialect,
    db: &MirDatabase,
    plan: &MirQueryPlan,
    params: &BTreeMap<String, JsonValue>,
) -> Result<CompiledSql, String> {
    if db.name != plan.database {
        return Err(format!(
            "query plan database '{}' does not match schema '{}'",
            plan.database, db.name
        ));
    }
    let mut compiler = Compiler::new(dialect, db, params);
    let from_table = compiler.table(&plan.table)?.clone();
    let select_sql = compile_select(&mut compiler, plan, &from_table)?;
    let mut sql = format!(
        "SELECT {select_sql} FROM {} AS {}",
        quote_ident(&plan.table)?,
        quote_ident(&plan.alias)?
    );
    for join in &plan.joins {
        compiler.table(&join.table)?;
        let kind = match join.kind {
            MirJoinKind::Inner => "INNER JOIN",
            MirJoinKind::Left => "LEFT JOIN",
        };
        let on_sql = compile_expr(&mut compiler, &join.on)?;
        sql.push_str(&format!(
            " {kind} {} AS {} ON {on_sql}",
            quote_ident(&join.table)?,
            quote_ident(&join.alias)?
        ));
    }
    if let Some(filter) = &plan.filter {
        let where_sql = compile_expr(&mut compiler, filter)?;
        sql.push_str(&format!(" WHERE {where_sql}"));
    }
    if !plan.order_by.is_empty() {
        let mut parts = Vec::new();
        for item in &plan.order_by {
            let expr = compile_expr(&mut compiler, &item.expr)?;
            let dir = match item.dir {
                MirSortDir::Asc => "ASC",
                MirSortDir::Desc => "DESC",
            };
            parts.push(format!("{expr} {dir}"));
        }
        sql.push_str(&format!(" ORDER BY {}", parts.join(", ")));
    }
    match (&plan.take, &plan.skip) {
        (Some(take), skip) => {
            let take_sql = compile_limit_expr(&mut compiler, take, "take")?;
            sql.push_str(&format!(" LIMIT {take_sql}"));
            if let Some(skip) = skip {
                let skip_sql = compile_limit_expr(&mut compiler, skip, "skip")?;
                sql.push_str(&format!(" OFFSET {skip_sql}"));
            }
        }
        (None, Some(skip)) => {
            let skip_sql = compile_limit_expr(&mut compiler, skip, "skip")?;
            match dialect {
                SqlDialect::Sqlite => sql.push_str(&format!(" LIMIT -1 OFFSET {skip_sql}")),
                SqlDialect::Postgres => sql.push_str(&format!(" OFFSET {skip_sql}")),
            }
        }
        (None, None) => {}
    }
    Ok(CompiledSql {
        sql,
        params: compiler.binds,
    })
}

/// Compile a mutation plan, including `RETURNING` when rows or a count are needed.
pub fn compile_mutation(
    dialect: SqlDialect,
    db: &MirDatabase,
    plan: &MirMutationPlan,
    params: &BTreeMap<String, JsonValue>,
) -> Result<CompiledSql, String> {
    if db.name != plan.database {
        return Err(format!(
            "mutation plan database '{}' does not match schema '{}'",
            plan.database, db.name
        ));
    }
    let mut compiler = Compiler::new(dialect, db, params);
    compiler.mutation_table = Some(plan.table.as_str());
    let table = compiler.table(&plan.table)?.clone();
    let sql = match plan.kind {
        MirMutationKind::Insert => compile_insert(&mut compiler, plan, &table)?,
        MirMutationKind::Update => compile_update(&mut compiler, plan, &table)?,
        MirMutationKind::Delete => compile_delete(&mut compiler, plan, &table)?,
    };
    Ok(CompiledSql {
        sql,
        params: compiler.binds,
    })
}

/// `CREATE TABLE IF NOT EXISTS` statements for a declared database.
pub fn compile_schema(dialect: SqlDialect, db: &MirDatabase) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for table in &db.tables {
        let mut cols = Vec::new();
        for column in &table.columns {
            let sql_ty = sql_type(dialect, &column.type_name);
            let null = if column.optional { "" } else { " NOT NULL" };
            let pk = if column.name == table.key_field {
                " PRIMARY KEY"
            } else {
                ""
            };
            cols.push(format!("{} {sql_ty}{null}{pk}", quote_ident(&column.name)?));
        }
        for relation in db
            .relations
            .iter()
            .filter(|rel| rel.from_table == table.name)
        {
            cols.push(format!(
                "FOREIGN KEY ({}) REFERENCES {} ({})",
                quote_ident(&relation.from_column)?,
                quote_ident(&relation.to_table)?,
                quote_ident(&relation.to_column)?
            ));
        }
        out.push(format!(
            "CREATE TABLE IF NOT EXISTS {} ({})",
            quote_ident(&table.name)?,
            cols.join(", ")
        ));
    }
    Ok(out)
}

fn compile_select(
    compiler: &mut Compiler<'_>,
    plan: &MirQueryPlan,
    from_table: &MirTable,
) -> Result<String, String> {
    match &plan.select {
        MirSelect::Alias { alias } => {
            let table = table_for_alias(compiler.db, plan, alias)?;
            let mut parts = Vec::new();
            for column in &table.columns {
                parts.push(format!(
                    "{}.{} AS {}",
                    quote_ident(alias)?,
                    quote_ident(&column.name)?,
                    quote_ident(&column.name)?
                ));
            }
            if parts.is_empty() {
                return Err(format!("table '{}' has no columns", table.name));
            }
            let _ = from_table;
            Ok(parts.join(", "))
        }
        MirSelect::Expr { expr } => {
            let compiled = compile_expr(compiler, expr)?;
            Ok(format!("{compiled} AS {}", quote_ident("value")?))
        }
        MirSelect::Struct { fields, .. } => {
            let mut parts = Vec::new();
            for (name, expr) in fields {
                let compiled = compile_expr(compiler, expr)?;
                parts.push(format!("{compiled} AS {}", quote_ident(name)?));
            }
            Ok(parts.join(", "))
        }
    }
}

fn table_for_alias<'a>(
    db: &'a MirDatabase,
    plan: &MirQueryPlan,
    alias: &str,
) -> Result<&'a MirTable, String> {
    let table_name = if alias == plan.alias {
        plan.table.as_str()
    } else {
        plan.joins
            .iter()
            .find(|join| join.alias == alias)
            .map(|join| join.table.as_str())
            .ok_or_else(|| format!("select alias '{alias}' is not bound"))?
    };
    db.tables
        .iter()
        .find(|table| table.name == table_name)
        .ok_or_else(|| format!("database '{}' has no table '{table_name}'", db.name))
}

fn compile_insert(
    compiler: &mut Compiler<'_>,
    plan: &MirMutationPlan,
    table: &MirTable,
) -> Result<String, String> {
    if plan.assignments.is_empty() {
        return Err("insert requires at least one column".to_string());
    }
    let mut cols = Vec::new();
    let mut values = Vec::new();
    for (name, expr) in &plan.assignments {
        if !table.columns.iter().any(|column| column.name == *name) {
            return Err(format!("table '{}' has no column '{name}'", table.name));
        }
        cols.push(quote_ident(name)?);
        values.push(compile_expr(compiler, expr)?);
    }
    let mut sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote_ident(&plan.table)?,
        cols.join(", "),
        values.join(", ")
    );
    sql.push_str(&returning_clause(plan.returning, table)?);
    Ok(sql)
}

fn compile_update(
    compiler: &mut Compiler<'_>,
    plan: &MirMutationPlan,
    table: &MirTable,
) -> Result<String, String> {
    let filter = plan
        .filter
        .as_ref()
        .ok_or_else(|| "update requires a where clause".to_string())?;
    if plan.assignments.is_empty() {
        return Err("update requires a set clause".to_string());
    }
    let mut sets = Vec::new();
    for (name, expr) in &plan.assignments {
        if *name == table.key_field {
            return Err(format!("cannot update primary key column '{name}'"));
        }
        sets.push(format!(
            "{} = {}",
            quote_ident(name)?,
            compile_expr(compiler, expr)?
        ));
    }
    let mut sql = format!(
        "UPDATE {} SET {}",
        quote_ident(&plan.table)?,
        sets.join(", ")
    );
    sql.push_str(&format!(" WHERE {}", compile_expr(compiler, filter)?));
    sql.push_str(&returning_clause(plan.returning, table)?);
    Ok(sql)
}

fn compile_delete(
    compiler: &mut Compiler<'_>,
    plan: &MirMutationPlan,
    table: &MirTable,
) -> Result<String, String> {
    let filter = plan
        .filter
        .as_ref()
        .ok_or_else(|| "delete requires a where clause".to_string())?;
    let mut sql = format!("DELETE FROM {}", quote_ident(&plan.table)?);
    sql.push_str(&format!(" WHERE {}", compile_expr(compiler, filter)?));
    sql.push_str(&returning_clause(plan.returning, table)?);
    Ok(sql)
}

fn returning_clause(returning: MirReturning, table: &MirTable) -> Result<String, String> {
    match returning {
        MirReturning::None | MirReturning::Count => Ok(String::new()),
        MirReturning::One | MirReturning::Many => {
            let cols = table
                .columns
                .iter()
                .map(|column| quote_ident(&column.name))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!(" RETURNING {}", cols.join(", ")))
        }
    }
}

fn compile_limit_expr(
    compiler: &mut Compiler<'_>,
    expr: &MirDataExpr,
    label: &str,
) -> Result<String, String> {
    match expr {
        MirDataExpr::Literal { value } => {
            let n = json_to_i64(value).ok_or_else(|| format!("{label} must be an Int"))?;
            if n < 0 {
                return Err(format!("{label} must be >= 0, got {n}"));
            }
            Ok(compiler.bind(JsonValue::from(n)))
        }
        MirDataExpr::Param { name } => {
            let value = compiler
                .params_in
                .get(name)
                .cloned()
                .ok_or_else(|| format!("missing relational parameter '${name}'"))?;
            let n = json_to_i64(&value).ok_or_else(|| format!("{label} must be an Int"))?;
            if n < 0 {
                return Err(format!("{label} must be >= 0, got {n}"));
            }
            Ok(compiler.bind(JsonValue::from(n)))
        }
        other => compile_expr(compiler, other),
    }
}

fn compile_expr(compiler: &mut Compiler<'_>, expr: &MirDataExpr) -> Result<String, String> {
    match expr {
        MirDataExpr::Literal { value } => Ok(compiler.bind(value.clone())),
        MirDataExpr::Param { name } => {
            let value = compiler
                .params_in
                .get(name)
                .cloned()
                .ok_or_else(|| format!("missing relational parameter '${name}'"))?;
            Ok(compiler.bind(value))
        }
        MirDataExpr::Column { alias, field } => {
            if let Some(alias) = alias {
                Ok(format!("{}.{}", quote_ident(alias)?, quote_ident(field)?))
            } else if compiler.mutation_table.is_some() {
                quote_ident(field)
            } else {
                Err(format!(
                    "bare column '{field}' is only valid in a mutation body"
                ))
            }
        }
        MirDataExpr::Unary { op, expr } => {
            let inner = compile_expr(compiler, expr)?;
            match op.as_str() {
                "!" => Ok(format!("(NOT {inner})")),
                "neg" => Ok(format!("(-{inner})")),
                other => Err(format!("unsupported relational unary operator '{other}'")),
            }
        }
        MirDataExpr::Binary { op, left, right } => compile_binary(compiler, op, left, right),
    }
}

fn compile_binary(
    compiler: &mut Compiler<'_>,
    op: &str,
    left: &MirDataExpr,
    right: &MirDataExpr,
) -> Result<String, String> {
    if matches!(op, "==" | "!=") {
        if is_null_literal(right) {
            let left_sql = compile_expr(compiler, left)?;
            return Ok(if op == "==" {
                format!("({left_sql} IS NULL)")
            } else {
                format!("({left_sql} IS NOT NULL)")
            });
        }
        if is_null_literal(left) {
            let right_sql = compile_expr(compiler, right)?;
            return Ok(if op == "==" {
                format!("({right_sql} IS NULL)")
            } else {
                format!("({right_sql} IS NOT NULL)")
            });
        }
    }
    let left_sql = compile_expr(compiler, left)?;
    let right_sql = compile_expr(compiler, right)?;
    let sql_op = match op {
        "==" => "=",
        "!=" => "<>",
        "<" => "<",
        "<=" => "<=",
        ">" => ">",
        ">=" => ">=",
        "&&" => "AND",
        "||" => "OR",
        "+" => "+",
        "-" => "-",
        "*" => "*",
        "/" => "/",
        "%" => "%",
        "??" => {
            return Ok(format!("COALESCE({left_sql}, {right_sql})"));
        }
        other => {
            return Err(format!("unsupported relational binary operator '{other}'"));
        }
    };
    Ok(format!("({left_sql} {sql_op} {right_sql})"))
}

fn is_null_literal(expr: &MirDataExpr) -> bool {
    matches!(expr, MirDataExpr::Literal { value } if value.is_null())
}

fn sql_type(dialect: SqlDialect, type_name: &str) -> &'static str {
    let base = type_name.trim_end_matches('?');
    if base.starts_with("Id<") {
        return "TEXT";
    }
    match base {
        "Int" | "Bool" => "INTEGER",
        "Float" => "REAL",
        "Bytes" => "BLOB",
        "Json" | "JsonValue" => match dialect {
            SqlDialect::Postgres => "JSONB",
            SqlDialect::Sqlite => "TEXT",
        },
        _ => "TEXT",
    }
}

pub fn quote_ident(name: &str) -> Result<String, String> {
    if !is_safe_ident(name) {
        return Err(format!("unsafe SQL identifier '{name}'"));
    }
    Ok(format!("\"{name}\""))
}

fn is_safe_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn json_to_i64(value: &JsonValue) -> Option<i64> {
    match value {
        JsonValue::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapheme_artifact::{
        MirColumn, MirDataExpr, MirJoin, MirJoinKind, MirMutationKind, MirOrderBy, MirQueryPlan,
        MirRelation, MirSelect, MirSortDir,
    };
    use serde_json::json;

    fn billing() -> MirDatabase {
        MirDatabase {
            name: "Billing".to_string(),
            tables: vec![
                MirTable {
                    name: "patients".to_string(),
                    row_type: "Patient".to_string(),
                    key_field: "id".to_string(),
                    columns: vec![
                        MirColumn {
                            name: "id".to_string(),
                            type_name: "Id<Patient>".to_string(),
                            optional: false,
                        },
                        MirColumn {
                            name: "name".to_string(),
                            type_name: "String".to_string(),
                            optional: false,
                        },
                    ],
                },
                MirTable {
                    name: "claims".to_string(),
                    row_type: "Claim".to_string(),
                    key_field: "id".to_string(),
                    columns: vec![
                        MirColumn {
                            name: "id".to_string(),
                            type_name: "Id<Claim>".to_string(),
                            optional: false,
                        },
                        MirColumn {
                            name: "patient".to_string(),
                            type_name: "Id<Patient>".to_string(),
                            optional: false,
                        },
                        MirColumn {
                            name: "status".to_string(),
                            type_name: "ClaimStatus".to_string(),
                            optional: false,
                        },
                        MirColumn {
                            name: "revision".to_string(),
                            type_name: "Int".to_string(),
                            optional: false,
                        },
                    ],
                },
            ],
            relations: vec![MirRelation {
                from_table: "claims".to_string(),
                from_column: "patient".to_string(),
                to_table: "patients".to_string(),
                to_column: "id".to_string(),
            }],
        }
    }

    fn pending_plan() -> MirQueryPlan {
        MirQueryPlan {
            database: "Billing".to_string(),
            table: "claims".to_string(),
            alias: "claim".to_string(),
            joins: vec![],
            filter: Some(MirDataExpr::Binary {
                op: "&&".to_string(),
                left: Box::new(MirDataExpr::Binary {
                    op: "==".to_string(),
                    left: Box::new(MirDataExpr::Column {
                        alias: Some("claim".to_string()),
                        field: "patient".to_string(),
                    }),
                    right: Box::new(MirDataExpr::Param {
                        name: "patientId".to_string(),
                    }),
                }),
                right: Box::new(MirDataExpr::Binary {
                    op: "==".to_string(),
                    left: Box::new(MirDataExpr::Column {
                        alias: Some("claim".to_string()),
                        field: "status".to_string(),
                    }),
                    right: Box::new(MirDataExpr::Literal {
                        value: json!("Pending"),
                    }),
                }),
            }),
            order_by: vec![MirOrderBy {
                expr: MirDataExpr::Column {
                    alias: Some("claim".to_string()),
                    field: "id".to_string(),
                },
                dir: MirSortDir::Asc,
            }],
            skip: None,
            take: Some(MirDataExpr::Literal { value: json!(100) }),
            select: MirSelect::Alias {
                alias: "claim".to_string(),
            },
            return_type: "[Claim]".to_string(),
        }
    }

    #[test]
    fn postgres_and_sqlite_placeholders_never_interpolate_params() {
        let db = billing();
        let plan = pending_plan();
        let mut params = BTreeMap::new();
        params.insert("patientId".to_string(), json!("p1'; DROP TABLE claims;--"));

        let pg = compile_query(SqlDialect::Postgres, &db, &plan, &params).unwrap();
        let sqlite = compile_query(SqlDialect::Sqlite, &db, &plan, &params).unwrap();

        assert!(
            pg.sql.contains("$1"),
            "postgres SQL must use $1 placeholders"
        );
        assert!(
            pg.sql.contains("$2"),
            "postgres SQL must use $2 placeholders"
        );
        assert!(
            sqlite.sql.contains("?1"),
            "sqlite SQL must use ?1 placeholders"
        );
        assert!(
            sqlite.sql.contains("?2"),
            "sqlite SQL must use ?2 placeholders"
        );
        for compiled in [&pg, &sqlite] {
            assert!(!compiled.sql.contains("p1"), "param value leaked into SQL");
            assert!(!compiled.sql.contains("Pending"), "literal leaked into SQL");
            assert!(
                !compiled.sql.contains("DROP TABLE"),
                "injection payload leaked into SQL"
            );
        }
        assert_eq!(pg.params[0], json!("p1'; DROP TABLE claims;--"));
        assert_eq!(sqlite.params[1], json!("Pending"));
    }

    #[test]
    fn inner_and_left_join_compile() {
        let db = billing();
        let mut plan = pending_plan();
        plan.joins = vec![MirJoin {
            kind: MirJoinKind::Inner,
            table: "patients".to_string(),
            alias: "patient".to_string(),
            on: MirDataExpr::Binary {
                op: "==".to_string(),
                left: Box::new(MirDataExpr::Column {
                    alias: Some("claim".to_string()),
                    field: "patient".to_string(),
                }),
                right: Box::new(MirDataExpr::Column {
                    alias: Some("patient".to_string()),
                    field: "id".to_string(),
                }),
            },
        }];
        plan.select = MirSelect::Struct {
            type_name: "PendingSummary".to_string(),
            fields: vec![
                (
                    "claimId".to_string(),
                    MirDataExpr::Column {
                        alias: Some("claim".to_string()),
                        field: "id".to_string(),
                    },
                ),
                (
                    "patientName".to_string(),
                    MirDataExpr::Column {
                        alias: Some("patient".to_string()),
                        field: "name".to_string(),
                    },
                ),
            ],
        };
        let compiled = compile_query(SqlDialect::Sqlite, &db, &plan, &BTreeMap::new());
        // pending_plan still needs patientId
        assert!(compiled.is_err());

        let mut params = BTreeMap::new();
        params.insert("patientId".to_string(), json!("p1"));
        let compiled = compile_query(SqlDialect::Postgres, &db, &plan, &params).unwrap();
        assert!(compiled.sql.contains("INNER JOIN"), "expected INNER JOIN");
        assert!(compiled.sql.contains("LEFT JOIN") == false);

        plan.joins[0].kind = MirJoinKind::Left;
        let compiled = compile_query(SqlDialect::Sqlite, &db, &plan, &params).unwrap();
        assert!(compiled.sql.contains("LEFT JOIN"), "expected LEFT JOIN");
    }

    #[test]
    fn update_returning_uses_bare_columns_and_bind_slots() {
        let db = billing();
        let plan = MirMutationPlan {
            database: "Billing".to_string(),
            kind: MirMutationKind::Update,
            table: "claims".to_string(),
            filter: Some(MirDataExpr::Binary {
                op: "&&".to_string(),
                left: Box::new(MirDataExpr::Binary {
                    op: "==".to_string(),
                    left: Box::new(MirDataExpr::Column {
                        alias: None,
                        field: "id".to_string(),
                    }),
                    right: Box::new(MirDataExpr::Param {
                        name: "id".to_string(),
                    }),
                }),
                right: Box::new(MirDataExpr::Binary {
                    op: "==".to_string(),
                    left: Box::new(MirDataExpr::Column {
                        alias: None,
                        field: "revision".to_string(),
                    }),
                    right: Box::new(MirDataExpr::Param {
                        name: "expected".to_string(),
                    }),
                }),
            }),
            assignments: vec![
                (
                    "status".to_string(),
                    MirDataExpr::Literal {
                        value: json!("Approved"),
                    },
                ),
                (
                    "revision".to_string(),
                    MirDataExpr::Binary {
                        op: "+".to_string(),
                        left: Box::new(MirDataExpr::Column {
                            alias: None,
                            field: "revision".to_string(),
                        }),
                        right: Box::new(MirDataExpr::Literal { value: json!(1) }),
                    },
                ),
            ],
            returning: MirReturning::One,
            return_type: "Claim?".to_string(),
        };
        let mut params = BTreeMap::new();
        params.insert("id".to_string(), json!("c1"));
        params.insert("expected".to_string(), json!(1));
        let compiled = compile_mutation(SqlDialect::Postgres, &db, &plan, &params).unwrap();
        assert!(
            compiled.sql.starts_with("UPDATE \"claims\" SET"),
            "expected UPDATE claims"
        );
        assert!(compiled.sql.contains("RETURNING"), "expected RETURNING");
        assert!(
            !compiled.sql.contains("Approved"),
            "literal leaked into SQL"
        );
        assert!(!compiled.sql.contains("c1"), "param value leaked into SQL");
        assert!(compiled.params.contains(&json!("Approved")));
        assert!(compiled.params.contains(&json!("c1")));
    }
}
