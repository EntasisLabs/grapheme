//! Deterministic in-memory execution of `grapheme-data/1` plans (RFC-0018 Phase 2).
//!
//! Lives next to the Data IR so `grapheme-runtime` and the Stage B AOT walker
//! can share one evaluator. No SQL, no I/O.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde_json::{Map, Value as JsonValue};

use crate::mir::{
    MirDataExpr, MirDatabase, MirJoinKind, MirMutationKind, MirMutationPlan, MirQueryPlan,
    MirReturning, MirSelect, MirSortDir, MirTable,
};

type Row = Map<String, JsonValue>;

/// In-memory tables for every `database` declared by a program.
#[derive(Debug, Clone, Default)]
pub struct MemoryDataStore {
    databases: BTreeMap<String, MemoryDatabase>,
}

#[derive(Debug, Clone)]
struct MemoryDatabase {
    schema: MirDatabase,
    tables: BTreeMap<String, Vec<Row>>,
}

#[derive(Clone)]
struct EvalScope<'a> {
    params: &'a BTreeMap<String, JsonValue>,
    /// Query aliases. `None` is a `left join` miss.
    aliases: BTreeMap<String, Option<Row>>,
    /// Bare mutation columns (`id`, `revision`).
    current: Option<&'a Row>,
}

impl MemoryDataStore {
    /// Empty tables for each declared database.
    pub fn new(databases: &[MirDatabase]) -> Self {
        let mut store = Self::default();
        store.ensure_schemas(databases);
        store
    }

    /// Install schemas that are not already present. Existing rows stay.
    pub fn ensure_schemas(&mut self, databases: &[MirDatabase]) {
        for schema in databases {
            self.databases
                .entry(schema.name.clone())
                .or_insert_with(|| MemoryDatabase {
                    schema: schema.clone(),
                    tables: schema
                        .tables
                        .iter()
                        .map(|table| (table.name.clone(), Vec::new()))
                        .collect(),
                });
        }
    }

    /// Replace named tables from a `given { table: [rows...] }` object, then
    /// check primary keys and foreign keys for the whole database.
    pub fn seed_tables(
        &mut self,
        database: &str,
        tables: &Map<String, JsonValue>,
    ) -> Result<(), String> {
        let db = self
            .databases
            .get_mut(database)
            .ok_or_else(|| format!("unknown database '{database}'"))?;
        for (name, value) in tables {
            let table = db
                .schema
                .tables
                .iter()
                .find(|table| table.name == *name)
                .ok_or_else(|| format!("database '{database}' has no table '{name}'"))?;
            let rows = value
                .as_array()
                .ok_or_else(|| format!("given table '{name}' must be a list of rows"))?;
            let mut loaded = Vec::with_capacity(rows.len());
            for (index, row) in rows.iter().enumerate() {
                loaded.push(normalize_row(table, row, index)?);
            }
            db.tables.insert(name.clone(), loaded);
        }
        check_database_integrity(db)
    }

    /// Snapshot of one table, in insertion order.
    pub fn table_rows(&self, database: &str, table: &str) -> Result<Vec<JsonValue>, String> {
        let db = self.database(database)?;
        let rows = db
            .tables
            .get(table)
            .ok_or_else(|| format!("database '{database}' has no table '{table}'"))?;
        Ok(rows.iter().cloned().map(JsonValue::Object).collect())
    }

    pub fn execute_query(
        &self,
        plan: &MirQueryPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        let db = self.database(&plan.database)?;
        let from_rows = db.table_rows(&plan.table)?;
        let mut scopes: Vec<EvalScope<'_>> = from_rows
            .iter()
            .map(|row| {
                let mut aliases = BTreeMap::new();
                aliases.insert(plan.alias.clone(), Some(row.clone()));
                EvalScope {
                    params,
                    aliases,
                    current: None,
                }
            })
            .collect();

        for join in &plan.joins {
            let right_rows = db.table_rows(&join.table)?;
            let mut next = Vec::new();
            for scope in scopes {
                let mut matched = false;
                for right in right_rows {
                    let mut candidate = scope.clone();
                    candidate
                        .aliases
                        .insert(join.alias.clone(), Some(right.clone()));
                    if is_true(&eval_expr(&join.on, &candidate)?) {
                        next.push(candidate);
                        matched = true;
                    }
                }
                if !matched && join.kind == MirJoinKind::Left {
                    let mut candidate = scope;
                    candidate.aliases.insert(join.alias.clone(), None);
                    next.push(candidate);
                }
            }
            scopes = next;
        }

        if let Some(filter) = &plan.filter {
            let mut kept = Vec::new();
            for scope in scopes {
                if is_true(&eval_expr(filter, &scope)?) {
                    kept.push(scope);
                }
            }
            scopes = kept;
        }

        if !plan.order_by.is_empty() {
            let mut keyed = Vec::with_capacity(scopes.len());
            for scope in scopes {
                let mut keys = Vec::with_capacity(plan.order_by.len());
                for item in &plan.order_by {
                    keys.push(eval_expr(&item.expr, &scope)?);
                }
                keyed.push((keys, scope));
            }
            keyed.sort_by(|left, right| {
                for (index, item) in plan.order_by.iter().enumerate() {
                    let ord = compare_order(&left.0[index], &right.0[index]);
                    let ord = match item.dir {
                        MirSortDir::Asc => ord,
                        MirSortDir::Desc => ord.reverse(),
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            scopes = keyed.into_iter().map(|(_, scope)| scope).collect();
        }

        if let Some(skip) = &plan.skip {
            let n = eval_nonneg_int(skip, params, "skip")?;
            if n >= scopes.len() {
                scopes.clear();
            } else {
                scopes.drain(0..n);
            }
        }
        if let Some(take) = &plan.take {
            let n = eval_nonneg_int(take, params, "take")?;
            scopes.truncate(n);
        }

        let mut out = Vec::with_capacity(scopes.len());
        for scope in &scopes {
            out.push(project_select(&plan.select, scope)?);
        }
        Ok(JsonValue::Array(out))
    }

    pub fn execute_mutation(
        &mut self,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        match plan.kind {
            MirMutationKind::Insert => self.execute_insert(plan, params),
            MirMutationKind::Update => self.execute_update(plan, params),
            MirMutationKind::Delete => self.execute_delete(plan, params),
        }
    }

    fn execute_insert(
        &mut self,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        let table_schema = self.table_schema(&plan.database, &plan.table)?.clone();
        let mut row = Row::new();
        let scope = EvalScope {
            params,
            aliases: BTreeMap::new(),
            current: None,
        };
        for (column, expr) in &plan.assignments {
            row.insert(column.clone(), eval_expr(expr, &scope)?);
        }
        for column in &table_schema.columns {
            if !row.contains_key(&column.name) {
                if column.optional {
                    row.insert(column.name.clone(), JsonValue::Null);
                } else {
                    return Err(format!(
                        "insert into '{}.{}' is missing required column '{}'",
                        plan.database, plan.table, column.name
                    ));
                }
            }
        }
        let snapshot = self.database(&plan.database)?.clone();
        let insert_result = (|| {
            let db = self.database_mut(&plan.database)?;
            {
                let rows = db.table_rows_mut(&plan.table)?;
                let key = row_key(&table_schema, &row)?;
                if rows
                    .iter()
                    .any(|existing| row_key(&table_schema, existing).ok().as_ref() == Some(&key))
                {
                    return Err(format!(
                        "primary key conflict on '{}.{}'",
                        plan.database, plan.table
                    ));
                }
                rows.push(row.clone());
            }
            check_database_integrity(db)
        })();
        if let Err(err) = insert_result {
            *self.database_mut(&plan.database)? = snapshot;
            return Err(err);
        }
        Ok(returning_insert(plan.returning, row))
    }

    fn execute_update(
        &mut self,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        let table_schema = self.table_schema(&plan.database, &plan.table)?.clone();
        let filter = plan
            .filter
            .as_ref()
            .ok_or_else(|| "update requires a where clause".to_string())?;
        let matched_indexes = {
            let db = self.database(&plan.database)?;
            matching_indexes(db.table_rows(&plan.table)?, filter, params)?
        };
        let mut updated = Vec::with_capacity(matched_indexes.len());
        let snapshot = self.database(&plan.database)?.clone();
        let update_result = (|| {
            let db = self.database_mut(&plan.database)?;
            {
                let rows = db.table_rows_mut(&plan.table)?;
                for index in &matched_indexes {
                    let current = rows[*index].clone();
                    let mut next = current.clone();
                    let scope = EvalScope {
                        params,
                        aliases: BTreeMap::new(),
                        current: Some(&current),
                    };
                    for (column, expr) in &plan.assignments {
                        if column == &table_schema.key_field {
                            return Err(format!(
                                "cannot update primary key '{}' on '{}.{}'",
                                column, plan.database, plan.table
                            ));
                        }
                        next.insert(column.clone(), eval_expr(expr, &scope)?);
                    }
                    rows[*index] = next.clone();
                    updated.push(next);
                }
            }
            check_database_integrity(db)
        })();
        if let Err(err) = update_result {
            *self.database_mut(&plan.database)? = snapshot;
            return Err(err);
        }
        returning_rows(plan.returning, updated, "update")
    }

    fn execute_delete(
        &mut self,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        let filter = plan
            .filter
            .as_ref()
            .ok_or_else(|| "delete requires a where clause".to_string())?;
        let matched_indexes = {
            let db = self.database(&plan.database)?;
            matching_indexes(db.table_rows(&plan.table)?, filter, params)?
        };
        let mut deleted = Vec::with_capacity(matched_indexes.len());
        let snapshot = self.database(&plan.database)?.clone();
        let delete_result = (|| {
            let db = self.database_mut(&plan.database)?;
            {
                let rows = db.table_rows_mut(&plan.table)?;
                for index in matched_indexes.iter().rev() {
                    deleted.push(rows.remove(*index));
                }
                deleted.reverse();
            }
            check_database_integrity(db)
        })();
        if let Err(err) = delete_result {
            *self.database_mut(&plan.database)? = snapshot;
            return Err(err);
        }
        returning_rows(plan.returning, deleted, "delete")
    }

    fn database(&self, name: &str) -> Result<&MemoryDatabase, String> {
        self.databases
            .get(name)
            .ok_or_else(|| format!("unknown database '{name}'"))
    }

    fn database_mut(&mut self, name: &str) -> Result<&mut MemoryDatabase, String> {
        self.databases
            .get_mut(name)
            .ok_or_else(|| format!("unknown database '{name}'"))
    }

    fn table_schema(&self, database: &str, table: &str) -> Result<&MirTable, String> {
        self.database(database)?
            .schema
            .tables
            .iter()
            .find(|candidate| candidate.name == table)
            .ok_or_else(|| format!("database '{database}' has no table '{table}'"))
    }
}

impl MemoryDatabase {
    fn table_rows(&self, table: &str) -> Result<&[Row], String> {
        self.tables
            .get(table)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("database '{}' has no table '{table}'", self.schema.name))
    }

    fn table_rows_mut(&mut self, table: &str) -> Result<&mut Vec<Row>, String> {
        let db_name = self.schema.name.clone();
        self.tables
            .get_mut(table)
            .ok_or_else(|| format!("database '{db_name}' has no table '{table}'"))
    }
}

fn matching_indexes(
    rows: &[Row],
    filter: &MirDataExpr,
    params: &BTreeMap<String, JsonValue>,
) -> Result<Vec<usize>, String> {
    let mut matched = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let scope = EvalScope {
            params,
            aliases: BTreeMap::new(),
            current: Some(row),
        };
        if is_true(&eval_expr(filter, &scope)?) {
            matched.push(index);
        }
    }
    Ok(matched)
}

fn returning_insert(returning: MirReturning, row: Row) -> JsonValue {
    match returning {
        MirReturning::One | MirReturning::Many => {
            if returning == MirReturning::Many {
                JsonValue::Array(vec![JsonValue::Object(row)])
            } else {
                JsonValue::Object(row)
            }
        }
        MirReturning::Count => JsonValue::from(1),
        MirReturning::None => JsonValue::Null,
    }
}

fn returning_rows(returning: MirReturning, rows: Vec<Row>, op: &str) -> Result<JsonValue, String> {
    match returning {
        MirReturning::One => match rows.len() {
            0 => Ok(JsonValue::Null),
            1 => Ok(JsonValue::Object(rows.into_iter().next().unwrap())),
            n => Err(format!(
                "returning one matched {n} rows on {op}; expected at most 1"
            )),
        },
        MirReturning::Many => Ok(JsonValue::Array(
            rows.into_iter().map(JsonValue::Object).collect(),
        )),
        MirReturning::Count => Ok(JsonValue::from(rows.len() as i64)),
        MirReturning::None => Ok(JsonValue::Null),
    }
}

fn project_select(select: &MirSelect, scope: &EvalScope<'_>) -> Result<JsonValue, String> {
    match select {
        MirSelect::Alias { alias } => match scope.aliases.get(alias) {
            Some(Some(row)) => Ok(JsonValue::Object(row.clone())),
            Some(None) => Ok(JsonValue::Null),
            None => Err(format!("select alias '{alias}' is not bound")),
        },
        MirSelect::Expr { expr } => eval_expr(expr, scope),
        MirSelect::Struct { fields, .. } => {
            let mut out = Map::new();
            for (name, expr) in fields {
                out.insert(name.clone(), eval_expr(expr, scope)?);
            }
            Ok(JsonValue::Object(out))
        }
    }
}

fn eval_expr(expr: &MirDataExpr, scope: &EvalScope<'_>) -> Result<JsonValue, String> {
    match expr {
        MirDataExpr::Literal { value } => Ok(value.clone()),
        MirDataExpr::Param { name } => scope
            .params
            .get(name)
            .cloned()
            .ok_or_else(|| format!("missing relational parameter '${name}'")),
        MirDataExpr::Column { alias, field } => {
            if let Some(alias) = alias {
                match scope.aliases.get(alias) {
                    Some(Some(row)) => row
                        .get(field)
                        .cloned()
                        .ok_or_else(|| format!("row alias '{alias}' has no column '{field}'")),
                    Some(None) => Ok(JsonValue::Null),
                    None => Err(format!("unknown row alias '{alias}'")),
                }
            } else {
                let row = scope
                    .current
                    .ok_or_else(|| format!("bare column '{field}' used outside a mutation row"))?;
                row.get(field)
                    .cloned()
                    .ok_or_else(|| format!("current row has no column '{field}'"))
            }
        }
        MirDataExpr::Unary { op, expr } => {
            let value = eval_expr(expr, scope)?;
            match op.as_str() {
                "!" => Ok(JsonValue::Bool(!is_true(&value))),
                "neg" => negate_number(&value),
                other => Err(format!("unsupported relational unary operator '{other}'")),
            }
        }
        MirDataExpr::Binary { op, left, right } => {
            if op == "&&" {
                let left = eval_expr(left, scope)?;
                if !is_true(&left) {
                    return Ok(JsonValue::Bool(false));
                }
                return Ok(JsonValue::Bool(is_true(&eval_expr(right, scope)?)));
            }
            if op == "||" {
                let left = eval_expr(left, scope)?;
                if is_true(&left) {
                    return Ok(JsonValue::Bool(true));
                }
                return Ok(JsonValue::Bool(is_true(&eval_expr(right, scope)?)));
            }
            if op == "??" {
                let left = eval_expr(left, scope)?;
                if left.is_null() {
                    return eval_expr(right, scope);
                }
                return Ok(left);
            }
            let left = eval_expr(left, scope)?;
            let right = eval_expr(right, scope)?;
            match op.as_str() {
                "==" => Ok(JsonValue::Bool(left == right)),
                "!=" => Ok(JsonValue::Bool(left != right)),
                "<" => Ok(JsonValue::Bool(
                    compare_order(&left, &right) == Ordering::Less,
                )),
                "<=" => Ok(JsonValue::Bool(
                    compare_order(&left, &right) != Ordering::Greater,
                )),
                ">" => Ok(JsonValue::Bool(
                    compare_order(&left, &right) == Ordering::Greater,
                )),
                ">=" => Ok(JsonValue::Bool(
                    compare_order(&left, &right) != Ordering::Less,
                )),
                "+" | "-" | "*" | "/" | "%" => arith(op, &left, &right),
                other => Err(format!("unsupported relational binary operator '{other}'")),
            }
        }
    }
}

fn eval_nonneg_int(
    expr: &MirDataExpr,
    params: &BTreeMap<String, JsonValue>,
    label: &str,
) -> Result<usize, String> {
    let scope = EvalScope {
        params,
        aliases: BTreeMap::new(),
        current: None,
    };
    let value = eval_expr(expr, &scope)?;
    let n = json_to_i64(&value).ok_or_else(|| format!("{label} must be an Int, got {value}"))?;
    if n < 0 {
        return Err(format!("{label} must be >= 0, got {n}"));
    }
    Ok(n as usize)
}

fn is_true(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Bool(true))
}

fn json_to_i64(value: &JsonValue) -> Option<i64> {
    match value {
        JsonValue::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)),
        _ => None,
    }
}

fn json_to_f64(value: &JsonValue) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| json_to_i64(value).map(|n| n as f64))
}

fn negate_number(value: &JsonValue) -> Result<JsonValue, String> {
    if let Some(n) = json_to_i64(value)
        && value.as_i64().is_some()
    {
        return Ok(JsonValue::from(-n));
    }
    let n = json_to_f64(value).ok_or_else(|| format!("cannot negate {value}"))?;
    serde_json::Number::from_f64(-n)
        .map(JsonValue::Number)
        .ok_or_else(|| "negation produced a non-finite float".to_string())
}

fn arith(op: &str, left: &JsonValue, right: &JsonValue) -> Result<JsonValue, String> {
    if op == "+"
        && let (Some(a), Some(b)) = (left.as_str(), right.as_str())
    {
        return Ok(JsonValue::String(format!("{a}{b}")));
    }
    if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
        let result = match op {
            "+" => a.checked_add(b),
            "-" => a.checked_sub(b),
            "*" => a.checked_mul(b),
            "/" => {
                if b == 0 {
                    return Err("division by zero".to_string());
                }
                a.checked_div(b)
            }
            "%" => {
                if b == 0 {
                    return Err("remainder by zero".to_string());
                }
                a.checked_rem(b)
            }
            _ => None,
        };
        return result
            .map(JsonValue::from)
            .ok_or_else(|| format!("integer overflow in '{op}'"));
    }
    let a = json_to_f64(left).ok_or_else(|| format!("cannot apply '{op}' to {left}"))?;
    let b = json_to_f64(right).ok_or_else(|| format!("cannot apply '{op}' to {right}"))?;
    let result = match op {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" => {
            if b == 0.0 {
                return Err("division by zero".to_string());
            }
            a / b
        }
        "%" => {
            if b == 0.0 {
                return Err("remainder by zero".to_string());
            }
            a % b
        }
        _ => return Err(format!("unsupported arithmetic operator '{op}'")),
    };
    serde_json::Number::from_f64(result)
        .map(JsonValue::Number)
        .ok_or_else(|| format!("'{op}' produced a non-finite float"))
}

fn compare_order(left: &JsonValue, right: &JsonValue) -> Ordering {
    match (left, right) {
        (JsonValue::Null, JsonValue::Null) => Ordering::Equal,
        (JsonValue::Null, _) => Ordering::Greater,
        (_, JsonValue::Null) => Ordering::Less,
        _ => {
            if let (Some(a), Some(b)) = (json_to_f64(left), json_to_f64(right))
                && (left.is_number() && right.is_number())
            {
                return a.partial_cmp(&b).unwrap_or(Ordering::Equal);
            }
            match (left, right) {
                (JsonValue::String(a), JsonValue::String(b)) => a.cmp(b),
                (JsonValue::Bool(a), JsonValue::Bool(b)) => a.cmp(b),
                _ => left.to_string().cmp(&right.to_string()),
            }
        }
    }
}

fn normalize_row(table: &MirTable, value: &JsonValue, index: usize) -> Result<Row, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("row {index} of table '{}' must be an object", table.name))?;
    let mut row = Row::new();
    for column in &table.columns {
        match object.get(&column.name) {
            Some(value) => {
                row.insert(column.name.clone(), value.clone());
            }
            None if column.optional => {
                row.insert(column.name.clone(), JsonValue::Null);
            }
            None => {
                return Err(format!(
                    "row {index} of table '{}' is missing column '{}'",
                    table.name, column.name
                ));
            }
        }
    }
    Ok(row)
}

fn row_key(table: &MirTable, row: &Row) -> Result<String, String> {
    let value = row.get(&table.key_field).ok_or_else(|| {
        format!(
            "row on table '{}' is missing primary key '{}'",
            table.name, table.key_field
        )
    })?;
    if value.is_null() {
        return Err(format!(
            "primary key '{}' on table '{}' cannot be null",
            table.key_field, table.name
        ));
    }
    Ok(value.to_string())
}

fn check_database_integrity(db: &MemoryDatabase) -> Result<(), String> {
    for table in &db.schema.tables {
        let rows = db.table_rows(&table.name)?;
        let mut seen = BTreeMap::new();
        for row in rows {
            let key = row_key(table, row)?;
            if seen.insert(key.clone(), ()).is_some() {
                return Err(format!(
                    "primary key conflict on '{}.{}' ({key})",
                    db.schema.name, table.name
                ));
            }
        }
    }
    for relation in &db.schema.relations {
        let from_rows = db.table_rows(&relation.from_table)?;
        let to_table = db
            .schema
            .tables
            .iter()
            .find(|table| table.name == relation.to_table)
            .ok_or_else(|| {
                format!(
                    "relation target table '{}' is missing from database '{}'",
                    relation.to_table, db.schema.name
                )
            })?;
        let to_rows = db.table_rows(&relation.to_table)?;
        let mut targets = BTreeMap::new();
        for row in to_rows {
            targets.insert(row_key(to_table, row)?, ());
        }
        for row in from_rows {
            let Some(value) = row.get(&relation.from_column) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            if !targets.contains_key(&value.to_string()) {
                return Err(format!(
                    "foreign key '{}.{}' -> '{}.{}' references missing key {value}",
                    relation.from_table,
                    relation.from_column,
                    relation.to_table,
                    relation.to_column
                ));
            }
        }
    }
    Ok(())
}

/// Bind function locals as `$param` values for a data plan.
pub fn params_from_locals(locals: &Map<String, JsonValue>) -> BTreeMap<String, JsonValue> {
    locals
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::{MirColumn, MirJoin, MirMutationKind, MirOrderBy, MirRelation, MirSelect};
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

    fn seeded() -> MemoryDataStore {
        let mut store = MemoryDataStore::new(&[billing()]);
        store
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
        store
    }

    #[test]
    fn query_filters_orders_and_takes() {
        let store = seeded();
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
        let result = store.execute_query(&plan, &params).unwrap();
        assert_eq!(
            result,
            json!([{ "id": "c1", "patient": "p1", "status": "Pending", "revision": 1 }])
        );
    }

    #[test]
    fn left_join_lifts_missing_right_row_to_null() {
        let mut store = MemoryDataStore::new(&[billing()]);
        store
            .seed_tables(
                "Billing",
                json!({
                    "patients": [{ "id": "p1", "name": "Ada" }],
                    "claims": [
                        { "id": "c1", "patient": "p1", "status": "Pending", "revision": 1 }
                    ]
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        // Bypass FK so a dangling claim can exercise left join nulls.
        store
            .databases
            .get_mut("Billing")
            .unwrap()
            .tables
            .get_mut("claims")
            .unwrap()
            .push(
                json!({ "id": "c9", "patient": "missing", "status": "Pending", "revision": 1 })
                    .as_object()
                    .unwrap()
                    .clone(),
            );
        let plan = MirQueryPlan {
            database: "Billing".to_string(),
            table: "claims".to_string(),
            alias: "c".to_string(),
            joins: vec![MirJoin {
                kind: MirJoinKind::Left,
                table: "patients".to_string(),
                alias: "p".to_string(),
                on: MirDataExpr::Binary {
                    op: "==".to_string(),
                    left: Box::new(MirDataExpr::Column {
                        alias: Some("c".to_string()),
                        field: "patient".to_string(),
                    }),
                    right: Box::new(MirDataExpr::Column {
                        alias: Some("p".to_string()),
                        field: "id".to_string(),
                    }),
                },
            }],
            filter: None,
            order_by: vec![MirOrderBy {
                expr: MirDataExpr::Column {
                    alias: Some("c".to_string()),
                    field: "id".to_string(),
                },
                dir: MirSortDir::Asc,
            }],
            skip: None,
            take: None,
            select: MirSelect::Struct {
                type_name: "LeftRow".to_string(),
                fields: vec![
                    (
                        "claim_id".to_string(),
                        MirDataExpr::Column {
                            alias: Some("c".to_string()),
                            field: "id".to_string(),
                        },
                    ),
                    (
                        "patient_name".to_string(),
                        MirDataExpr::Column {
                            alias: Some("p".to_string()),
                            field: "name".to_string(),
                        },
                    ),
                ],
            },
            return_type: "[LeftRow]".to_string(),
        };
        let result = store.execute_query(&plan, &BTreeMap::new()).unwrap();
        assert_eq!(
            result,
            json!([
                { "claim_id": "c1", "patient_name": "Ada" },
                { "claim_id": "c9", "patient_name": null }
            ])
        );
    }

    #[test]
    fn update_returning_one_traps_when_multiple_rows_match() {
        let mut store = seeded();
        let plan = MirMutationPlan {
            database: "Billing".to_string(),
            kind: MirMutationKind::Update,
            table: "claims".to_string(),
            filter: Some(MirDataExpr::Literal { value: json!(true) }),
            assignments: vec![(
                "status".to_string(),
                MirDataExpr::Literal {
                    value: json!("Denied"),
                },
            )],
            returning: MirReturning::One,
            return_type: "Claim?".to_string(),
        };
        let err = store
            .execute_mutation(&plan, &BTreeMap::new())
            .expect_err("returning one must trap");
        assert!(err.contains("returning one matched"), "{err}");
    }

    #[test]
    fn insert_rejects_missing_foreign_key() {
        let mut store = seeded();
        let plan = MirMutationPlan {
            database: "Billing".to_string(),
            kind: MirMutationKind::Insert,
            table: "claims".to_string(),
            filter: None,
            assignments: vec![
                (
                    "id".to_string(),
                    MirDataExpr::Literal { value: json!("c4") },
                ),
                (
                    "patient".to_string(),
                    MirDataExpr::Literal {
                        value: json!("nope"),
                    },
                ),
                (
                    "status".to_string(),
                    MirDataExpr::Literal {
                        value: json!("Pending"),
                    },
                ),
                (
                    "revision".to_string(),
                    MirDataExpr::Literal { value: json!(1) },
                ),
            ],
            returning: MirReturning::One,
            return_type: "Claim".to_string(),
        };
        let err = store
            .execute_mutation(&plan, &BTreeMap::new())
            .expect_err("missing FK");
        assert!(err.contains("foreign key"), "{err}");
    }
}
