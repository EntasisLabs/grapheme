//! Default sqlx executor for Postgres and SQLite (RFC-0018 Phase 3).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use grapheme_artifact::{
    MirDatabase, MirJoinKind, MirMutationKind, MirMutationPlan, MirQueryPlan, MirReturning,
    MirSelect, MirTable,
};
use serde_json::{Map, Value as JsonValue};
use sqlx::{AnyPool, Column, Row};

use crate::sql::{bind_params, decode_row_value, ensure_any_drivers, resolve_connection};
use crate::sql_plan::{SqlDialect, compile_mutation, compile_query, compile_schema, quote_ident};

static MEMORY_DB_IDS: AtomicU64 = AtomicU64::new(1);

/// Executes `grapheme-data/1` plans through sqlx using parameterized SQL.
pub struct SqlxDataDriver {
    dialect: SqlDialect,
    schemas: Vec<MirDatabase>,
    url: String,
    runtime: tokio::runtime::Runtime,
    pool: Mutex<Option<AnyPool>>,
}

impl SqlxDataDriver {
    /// Connect using the same connection names and URLs as `sql.query`.
    pub fn connect(connection: &str, schemas: &[MirDatabase]) -> Result<Self, String> {
        let resolved = resolve_connection(connection)?;
        let dialect = SqlDialect::from_connection_url(&resolved);
        let url = sqlite_memory_url(&resolved).unwrap_or(resolved);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime init failed: {e}"))?;
        Ok(Self {
            dialect,
            schemas: schemas.to_vec(),
            url,
            runtime,
            pool: Mutex::new(None),
        })
    }

    pub fn dialect(&self) -> SqlDialect {
        self.dialect
    }

    fn schema(&self, name: &str) -> Result<&MirDatabase, String> {
        self.schemas
            .iter()
            .find(|db| db.name == name)
            .ok_or_else(|| format!("unknown database '{name}'"))
    }

    fn pool(&self) -> Result<AnyPool, String> {
        let mut slot = self.pool.lock().expect("sqlx pool lock");
        if let Some(pool) = slot.as_ref() {
            return Ok(pool.clone());
        }
        let pool = self.runtime.block_on(async {
            ensure_any_drivers();
            AnyPool::connect(&self.url)
                .await
                .map_err(|e| format!("connect failed: {e}"))
        })?;
        self.runtime.block_on(self.apply_schema(&pool))?;
        *slot = Some(pool.clone());
        Ok(pool)
    }

    async fn apply_schema(&self, pool: &AnyPool) -> Result<(), String> {
        if self.dialect == SqlDialect::Sqlite {
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(pool)
                .await
                .map_err(|e| format!("sqlite foreign_keys pragma failed: {e}"))?;
        }
        for db in &self.schemas {
            for stmt in compile_schema(self.dialect, db)? {
                sqlx::query(sqlx::AssertSqlSafe(stmt.as_str()))
                    .execute(pool)
                    .await
                    .map_err(|e| format!("schema apply failed: {e}"))?;
            }
        }
        Ok(())
    }

    /// Replace named tables with the given rows. Used by tests.
    pub fn seed_tables(
        &self,
        database: &str,
        tables: &Map<String, JsonValue>,
    ) -> Result<(), String> {
        let db = self.schema(database)?.clone();
        let pool = self.pool()?;
        self.runtime.block_on(async {
            // Delete children first, insert parents first, so FK checks succeed.
            let mut names: Vec<String> = tables.keys().cloned().collect();
            names.sort_by_key(|name| seed_rank(&db, name));
            for name in names.iter().rev() {
                if !db.tables.iter().any(|table| table.name == *name) {
                    return Err(format!("database '{database}' has no table '{name}'"));
                }
                let delete = format!("DELETE FROM {}", quote_ident(name)?);
                sqlx::query(sqlx::AssertSqlSafe(delete.as_str()))
                    .execute(&pool)
                    .await
                    .map_err(|e| format!("seed clear failed: {e}"))?;
            }
            for name in &names {
                let table = db
                    .tables
                    .iter()
                    .find(|table| table.name == *name)
                    .expect("table checked above");
                let rows = tables
                    .get(name)
                    .and_then(|value| value.as_array())
                    .ok_or_else(|| format!("seed table '{name}' must be a list of rows"))?;
                for row in rows {
                    insert_row(&pool, self.dialect, table, row).await?;
                }
            }
            Ok(())
        })
    }

    pub fn execute_query(
        &self,
        db: &MirDatabase,
        plan: &MirQueryPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        let compiled = compile_query(self.dialect, db, plan, params)?;
        let pool = self.pool()?;
        self.runtime.block_on(async {
            let query = bind_any_query(&compiled.sql, &compiled.params)?;
            let rows = query
                .fetch_all(&pool)
                .await
                .map_err(|e| format!("query failed: {e}"))?;
            project_query_rows(db, plan, rows)
        })
    }

    pub fn execute_mutation(
        &self,
        db: &MirDatabase,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        let compiled = compile_mutation(self.dialect, db, plan, params)?;
        let pool = self.pool()?;
        self.runtime.block_on(async {
            // One mutation is one transaction so a post-write trap (returning
            // one matching more than one row, a decode error, insert returning
            // no row) cannot leave the statement's writes committed.
            let mut tx = pool
                .begin()
                .await
                .map_err(|e| format!("mutation begin failed: {e}"))?;
            let result = run_mutation_in_tx(&mut tx, db, plan, &compiled).await;
            match result {
                Ok(value) => {
                    tx.commit()
                        .await
                        .map_err(|e| format!("mutation commit failed: {e}"))?;
                    Ok(value)
                }
                Err(err) => {
                    let _ = tx.rollback().await;
                    Err(err)
                }
            }
        })
    }
}

async fn run_mutation_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    db: &MirDatabase,
    plan: &MirMutationPlan,
    compiled: &crate::sql_plan::CompiledSql,
) -> Result<JsonValue, String> {
    match plan.returning {
        MirReturning::None => {
            let query = bind_any_query(&compiled.sql, &compiled.params)?;
            query
                .execute(&mut **tx)
                .await
                .map_err(|e| format!("mutation failed: {e}"))?;
            Ok(JsonValue::Null)
        }
        MirReturning::Count => {
            let query = bind_any_query(&compiled.sql, &compiled.params)?;
            let outcome = query
                .execute(&mut **tx)
                .await
                .map_err(|e| format!("mutation failed: {e}"))?;
            Ok(JsonValue::from(outcome.rows_affected() as i64))
        }
        MirReturning::One | MirReturning::Many => {
            let query = bind_any_query(&compiled.sql, &compiled.params)?;
            let rows = query
                .fetch_all(&mut **tx)
                .await
                .map_err(|e| format!("mutation failed: {e}"))?;
            let table = db
                .tables
                .iter()
                .find(|table| table.name == plan.table)
                .ok_or_else(|| format!("unknown table '{}'", plan.table))?;
            let mapped = rows
                .into_iter()
                .map(|row| row_to_object(&row, table))
                .collect::<Result<Vec<_>, _>>()?;
            returning_rows(plan, mapped)
        }
    }
}

fn seed_rank(db: &MirDatabase, table: &str) -> usize {
    // Parents (referenced tables) sort before children.
    if db.relations.iter().any(|rel| rel.from_table == table) {
        1
    } else {
        0
    }
}

fn sqlite_memory_url(resolved: &str) -> Option<String> {
    let lower = resolved.to_ascii_lowercase();
    if lower == "sqlite::memory:" || lower == "sqlite://:memory:" {
        let id = MEMORY_DB_IDS.fetch_add(1, Ordering::Relaxed);
        Some(format!(
            "sqlite:file:grapheme-data-{id}?mode=memory&cache=shared"
        ))
    } else {
        None
    }
}

fn bind_any_query<'q>(
    sql: &'q str,
    params: &'q [JsonValue],
) -> Result<sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments>, String> {
    bind_params(sqlx::query(sqlx::AssertSqlSafe(sql)), params)
}

async fn insert_row(
    pool: &AnyPool,
    dialect: SqlDialect,
    table: &MirTable,
    row: &JsonValue,
) -> Result<(), String> {
    let obj = row
        .as_object()
        .ok_or_else(|| format!("seed row for '{}' must be an object", table.name))?;
    let mut cols = Vec::new();
    let mut placeholders = Vec::new();
    let mut values = Vec::new();
    for (index, column) in table.columns.iter().enumerate() {
        cols.push(quote_ident(&column.name)?);
        placeholders.push(dialect_placeholder(dialect, index + 1));
        values.push(obj.get(&column.name).cloned().unwrap_or(JsonValue::Null));
    }
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote_ident(&table.name)?,
        cols.join(", "),
        placeholders.join(", ")
    );
    let query = bind_params(sqlx::query(sqlx::AssertSqlSafe(sql.as_str())), &values)?;
    query
        .execute(pool)
        .await
        .map_err(|e| format!("seed insert failed: {e}"))?;
    Ok(())
}

fn dialect_placeholder(dialect: SqlDialect, index: usize) -> String {
    match dialect {
        SqlDialect::Postgres => format!("${index}"),
        SqlDialect::Sqlite => format!("?{index}"),
    }
}

fn project_query_rows(
    db: &MirDatabase,
    plan: &MirQueryPlan,
    rows: Vec<sqlx::any::AnyRow>,
) -> Result<JsonValue, String> {
    match &plan.select {
        MirSelect::Expr { .. } => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                out.push(decode_row_value(&row, 0));
            }
            Ok(JsonValue::Array(out))
        }
        MirSelect::Struct { fields, .. } => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut obj = Map::new();
                for (index, (name, _)) in fields.iter().enumerate() {
                    obj.insert(name.clone(), decode_named_or_index(&row, name, index));
                }
                out.push(JsonValue::Object(obj));
            }
            Ok(JsonValue::Array(out))
        }
        MirSelect::Alias { alias } => {
            let table = table_for_alias(db, plan, alias)?;
            let left_join_alias = plan
                .joins
                .iter()
                .any(|join| join.alias == *alias && join.kind == MirJoinKind::Left);
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let obj = row_to_object(&row, table)?;
                if left_join_alias
                    && obj
                        .get(&table.key_field)
                        .map(JsonValue::is_null)
                        .unwrap_or(true)
                {
                    out.push(JsonValue::Null);
                } else {
                    out.push(JsonValue::Object(obj));
                }
            }
            Ok(JsonValue::Array(out))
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

fn row_to_object(
    row: &sqlx::any::AnyRow,
    table: &MirTable,
) -> Result<Map<String, JsonValue>, String> {
    let mut obj = Map::new();
    for column in &table.columns {
        let value = decode_named_or_index(row, &column.name, column_index(row, &column.name));
        obj.insert(column.name.clone(), value);
    }
    Ok(obj)
}

fn column_index(row: &sqlx::any::AnyRow, name: &str) -> usize {
    row.columns()
        .iter()
        .position(|col| col.name() == name)
        .unwrap_or(0)
}

fn decode_named_or_index(row: &sqlx::any::AnyRow, name: &str, index: usize) -> JsonValue {
    if let Ok(v) = row.try_get::<Option<i64>, _>(name) {
        return v.map(JsonValue::from).unwrap_or(JsonValue::Null);
    }
    if let Ok(v) = row.try_get::<Option<f64>, _>(name) {
        return v.map(JsonValue::from).unwrap_or(JsonValue::Null);
    }
    if let Ok(v) = row.try_get::<Option<bool>, _>(name) {
        return v.map(JsonValue::from).unwrap_or(JsonValue::Null);
    }
    if let Ok(v) = row.try_get::<Option<String>, _>(name) {
        return v.map(JsonValue::from).unwrap_or(JsonValue::Null);
    }
    decode_row_value(row, index)
}

fn returning_rows(
    plan: &MirMutationPlan,
    rows: Vec<Map<String, JsonValue>>,
) -> Result<JsonValue, String> {
    match plan.returning {
        MirReturning::One => match rows.len() {
            0 => {
                if plan.kind == MirMutationKind::Insert {
                    Err("insert returning one produced no row".to_string())
                } else {
                    Ok(JsonValue::Null)
                }
            }
            1 => Ok(JsonValue::Object(rows.into_iter().next().unwrap())),
            n => Err(format!(
                "returning one matched {n} rows on {:?}; expected at most 1",
                plan.kind
            )),
        },
        MirReturning::Many => Ok(JsonValue::Array(
            rows.into_iter().map(JsonValue::Object).collect(),
        )),
        MirReturning::Count => Ok(JsonValue::from(rows.len() as i64)),
        MirReturning::None => Ok(JsonValue::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapheme_artifact::{
        MirColumn, MirDataExpr, MirJoin, MirMutationKind, MirOrderBy, MirRelation, MirSortDir,
        MirTable,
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

    fn seeded() -> (SqlxDataDriver, MirDatabase) {
        let db = billing();
        let driver = SqlxDataDriver::connect("sqlite::memory:", std::slice::from_ref(&db)).unwrap();
        driver
            .seed_tables(
                "Billing",
                json!({
                    "patients": [
                        { "id": "p1", "name": "Ada" },
                        { "id": "p2", "name": "Grace" }
                    ],
                    "claims": [
                        { "id": "c1", "patient": "p1", "status": "Pending", "revision": 1 },
                        { "id": "c2", "patient": "p1", "status": "Approved", "revision": 1 },
                        { "id": "c3", "patient": "p2", "status": "Pending", "revision": 3 }
                    ]
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        (driver, db)
    }

    #[test]
    fn sqlite_query_filters_orders_and_takes() {
        let (driver, db) = seeded();
        let plan = MirQueryPlan {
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
        };
        let mut params = BTreeMap::new();
        params.insert("patientId".to_string(), json!("p1"));
        let result = driver.execute_query(&db, &plan, &params).unwrap();
        assert_eq!(
            result,
            json!([{ "id": "c1", "patient": "p1", "status": "Pending", "revision": 1 }])
        );
    }

    #[test]
    fn sqlite_inner_join_projects_struct() {
        let (driver, db) = seeded();
        let plan = MirQueryPlan {
            database: "Billing".to_string(),
            table: "claims".to_string(),
            alias: "claim".to_string(),
            joins: vec![MirJoin {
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
            }],
            filter: Some(MirDataExpr::Binary {
                op: "==".to_string(),
                left: Box::new(MirDataExpr::Column {
                    alias: Some("claim".to_string()),
                    field: "status".to_string(),
                }),
                right: Box::new(MirDataExpr::Literal {
                    value: json!("Pending"),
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
            take: None,
            select: MirSelect::Struct {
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
            },
            return_type: "[PendingSummary]".to_string(),
        };
        let result = driver.execute_query(&db, &plan, &BTreeMap::new()).unwrap();
        assert_eq!(
            result,
            json!([
                { "claimId": "c1", "patientName": "Ada" },
                { "claimId": "c3", "patientName": "Grace" }
            ])
        );
    }

    #[test]
    fn sqlite_update_returning_one_and_trap() {
        let (driver, db) = seeded();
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
        let updated = driver.execute_mutation(&db, &plan, &params).unwrap();
        assert_eq!(updated["status"], json!("Approved"));
        assert_eq!(updated["revision"], json!(2));

        let trap = MirMutationPlan {
            database: "Billing".to_string(),
            kind: MirMutationKind::Update,
            table: "patients".to_string(),
            filter: Some(MirDataExpr::Literal { value: json!(true) }),
            assignments: vec![(
                "name".to_string(),
                MirDataExpr::Literal { value: json!("x") },
            )],
            returning: MirReturning::One,
            return_type: "Patient?".to_string(),
        };
        let err = driver
            .execute_mutation(&db, &trap, &BTreeMap::new())
            .expect_err("returning one must trap");
        assert!(
            err.contains("returning one matched"),
            "returning one must trap when multiple rows match"
        );
        assert_eq!(
            patient_names(&driver, &db),
            vec!["Ada".to_string(), "Grace".to_string()],
            "returning one trap must roll back the update"
        );
    }

    #[test]
    fn sqlite_delete_returning_one_trap_rolls_back() {
        let (driver, db) = seeded();
        let trap = MirMutationPlan {
            database: "Billing".to_string(),
            kind: MirMutationKind::Delete,
            table: "claims".to_string(),
            filter: Some(MirDataExpr::Literal { value: json!(true) }),
            assignments: vec![],
            returning: MirReturning::One,
            return_type: "Claim?".to_string(),
        };
        let err = driver
            .execute_mutation(&db, &trap, &BTreeMap::new())
            .expect_err("returning one must trap");
        assert!(
            err.contains("returning one matched"),
            "returning one must trap when multiple rows match"
        );
        assert_eq!(
            claim_ids(&driver, &db),
            vec!["c1".to_string(), "c2".to_string(), "c3".to_string()],
            "returning one trap must roll back the delete"
        );
        assert_eq!(
            patient_names(&driver, &db),
            vec!["Ada".to_string(), "Grace".to_string()]
        );
    }

    fn patient_names(driver: &SqlxDataDriver, db: &MirDatabase) -> Vec<String> {
        table_field(driver, db, "patients", "patient", "name")
    }

    fn claim_ids(driver: &SqlxDataDriver, db: &MirDatabase) -> Vec<String> {
        table_field(driver, db, "claims", "claim", "id")
    }

    fn table_field(
        driver: &SqlxDataDriver,
        db: &MirDatabase,
        table: &str,
        alias: &str,
        field: &str,
    ) -> Vec<String> {
        let plan = MirQueryPlan {
            database: "Billing".to_string(),
            table: table.to_string(),
            alias: alias.to_string(),
            joins: vec![],
            filter: None,
            order_by: vec![MirOrderBy {
                expr: MirDataExpr::Column {
                    alias: Some(alias.to_string()),
                    field: "id".to_string(),
                },
                dir: MirSortDir::Asc,
            }],
            skip: None,
            take: None,
            select: MirSelect::Expr {
                expr: MirDataExpr::Column {
                    alias: Some(alias.to_string()),
                    field: field.to_string(),
                },
            },
            return_type: "[String]".to_string(),
        };
        driver
            .execute_query(db, &plan, &BTreeMap::new())
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect()
    }
}
