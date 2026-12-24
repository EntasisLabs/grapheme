//! Pluggable executor for `grapheme-data/1` plans (RFC-0018).
//!
//! `grapheme-runtime` wraps this as `DataDriver`. The Stage B walker uses the
//! same contract so a host can swap the in-memory store for another executor.

use std::collections::BTreeMap;

use serde_json::Value as JsonValue;

use crate::mir::{MirMutationPlan, MirQueryPlan};

/// Executes portable Data IR against a backing store.
pub trait DataPlanExecutor: Send {
    fn execute_query(
        &mut self,
        plan: &MirQueryPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String>;

    fn execute_mutation(
        &mut self,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String>;
}

impl DataPlanExecutor for crate::data_exec::MemoryDataStore {
    fn execute_query(
        &mut self,
        plan: &MirQueryPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        crate::data_exec::MemoryDataStore::execute_query(self, plan, params)
    }

    fn execute_mutation(
        &mut self,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, String> {
        crate::data_exec::MemoryDataStore::execute_mutation(self, plan, params)
    }
}
