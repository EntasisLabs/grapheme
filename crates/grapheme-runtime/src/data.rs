//! `DataDriver` and the in-memory driver for `grapheme-data/1` plans (RFC-0018).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use grapheme_artifact::{
    MemoryDataStore, MirDatabase, MirMutationPlan, MirQueryPlan, params_from_locals,
};
use serde_json::{Map, Value as JsonValue};

use crate::error::RuntimeError;

/// Executes portable Data IR against a backing store.
pub trait DataDriver: Send + Sync {
    fn execute_query(
        &self,
        db: &MirDatabase,
        plan: &MirQueryPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError>;

    fn execute_mutation(
        &self,
        db: &MirDatabase,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError>;
}

/// Headless in-memory database session. Shared by [`RuntimeEngine`],
/// [`crate::StoreSession`], and `test` blocks.
#[derive(Clone, Default)]
pub struct DataSession {
    inner: Arc<Mutex<MemoryDataStore>>,
}

impl std::fmt::Debug for DataSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DataSession")
    }
}

impl DataSession {
    /// Empty tables for each declared database.
    pub fn in_memory(databases: &[MirDatabase]) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MemoryDataStore::new(databases))),
        }
    }

    /// Keep existing rows and install any schemas that are not loaded yet.
    pub fn ensure_schemas(&self, databases: &[MirDatabase]) {
        self.inner
            .lock()
            .expect("data session lock")
            .ensure_schemas(databases);
    }

    /// Replace named tables, then enforce primary keys and foreign keys.
    pub fn seed_tables(
        &self,
        database: &str,
        tables: &Map<String, JsonValue>,
    ) -> Result<(), RuntimeError> {
        self.inner
            .lock()
            .expect("data session lock")
            .seed_tables(database, tables)
            .map_err(RuntimeError::RuntimeError)
    }

    pub fn execute_query(
        &self,
        plan: &MirQueryPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError> {
        self.inner
            .lock()
            .expect("data session lock")
            .execute_query(plan, params)
            .map_err(RuntimeError::RuntimeError)
    }

    pub fn execute_mutation(
        &self,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError> {
        self.inner
            .lock()
            .expect("data session lock")
            .execute_mutation(plan, params)
            .map_err(RuntimeError::RuntimeError)
    }

    /// Deep copy of the current tables, for `forall` restore in tests.
    pub fn snapshot_store(&self) -> MemoryDataStore {
        self.inner.lock().expect("data session lock").clone()
    }

    /// Replace tables with a previous [`Self::snapshot_store`].
    pub fn restore_store(&self, store: MemoryDataStore) {
        *self.inner.lock().expect("data session lock") = store;
    }

    pub fn execute_query_with_locals(
        &self,
        plan: &MirQueryPlan,
        locals: &Map<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError> {
        self.execute_query(plan, &params_from_locals(locals))
    }

    pub fn execute_mutation_with_locals(
        &self,
        plan: &MirMutationPlan,
        locals: &Map<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError> {
        self.execute_mutation(plan, &params_from_locals(locals))
    }
}

/// Deterministic in-memory [`DataDriver`] backed by a [`DataSession`].
#[derive(Clone, Debug, Default)]
pub struct InMemoryDataDriver {
    session: DataSession,
}

impl InMemoryDataDriver {
    pub fn new(databases: &[MirDatabase]) -> Self {
        Self {
            session: DataSession::in_memory(databases),
        }
    }

    pub fn session(&self) -> &DataSession {
        &self.session
    }
}

impl DataDriver for InMemoryDataDriver {
    fn execute_query(
        &self,
        db: &MirDatabase,
        plan: &MirQueryPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError> {
        if db.name != plan.database {
            return Err(RuntimeError::RuntimeError(format!(
                "query plan database '{}' does not match driver schema '{}'",
                plan.database, db.name
            )));
        }
        self.session.execute_query(plan, params)
    }

    fn execute_mutation(
        &self,
        db: &MirDatabase,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError> {
        if db.name != plan.database {
            return Err(RuntimeError::RuntimeError(format!(
                "mutation plan database '{}' does not match driver schema '{}'",
                plan.database, db.name
            )));
        }
        self.session.execute_mutation(plan, params)
    }
}

/// Capability label recorded on a query step (`db.read:<DB>.<table>`).
pub fn query_capability(plan: &MirQueryPlan) -> String {
    format!("db.read:{}.{}", plan.database, plan.table)
}

/// Capability label recorded on a mutation step (`db.write:<DB>.<table>`).
pub fn mutation_capability(plan: &MirMutationPlan) -> String {
    format!("db.write:{}.{}", plan.database, plan.table)
}

/// Every `db.read` scope required by a query, including join tables.
pub fn query_capabilities(plan: &MirQueryPlan) -> Vec<String> {
    let mut caps = vec![query_capability(plan)];
    for join in &plan.joins {
        let cap = format!("db.read:{}.{}", plan.database, join.table);
        if !caps.contains(&cap) {
            caps.push(cap);
        }
    }
    caps
}

/// `db.write` plus `db.read` when the mutation reads via `where` / `returning`.
pub fn mutation_capabilities(plan: &MirMutationPlan) -> Vec<String> {
    let mut caps = vec![mutation_capability(plan)];
    let reads =
        plan.filter.is_some() || !matches!(plan.returning, grapheme_artifact::MirReturning::None);
    if reads {
        caps.push(format!("db.read:{}.{}", plan.database, plan.table));
    }
    caps
}

/// Payload handed to a `grapheme.capability/v1` data adapter.
pub fn capability_query_payload(
    db: &MirDatabase,
    plan: &MirQueryPlan,
    params: &BTreeMap<String, JsonValue>,
) -> JsonValue {
    serde_json::json!({
        "$ir": grapheme_artifact::DATA_IR_VERSION,
        "kind": "query",
        "database": db,
        "plan": plan,
        "params": params,
    })
}

/// Payload handed to a `grapheme.capability/v1` data adapter.
pub fn capability_mutation_payload(
    db: &MirDatabase,
    plan: &MirMutationPlan,
    params: &BTreeMap<String, JsonValue>,
) -> JsonValue {
    serde_json::json!({
        "$ir": grapheme_artifact::DATA_IR_VERSION,
        "kind": "mutation",
        "database": db,
        "plan": plan,
        "params": params,
    })
}

/// Shared driver handle stored on [`crate::RuntimeOptions`].
#[derive(Clone)]
pub struct SharedDataDriver(pub Arc<dyn DataDriver>);

impl std::fmt::Debug for SharedDataDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DataDriver")
    }
}
