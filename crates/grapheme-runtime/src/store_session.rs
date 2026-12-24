//! Headless state-store session (RFC-0007 Part A.3).
//!
//! A store is a runtime object separate from the pipeline [`AgentState`](crate::AgentState).
//! Each invoked mutation runs against the store's latest committed fields and
//! commits as one transaction: one revision, with a complete runtime diff and a
//! history diff that omits `transient` fields. A failed mutation commits nothing.
//! A task commits each of its own `apply` steps immediately and keeps those
//! revisions if a later step fails. A mutation the task calls is still one
//! transaction.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use grapheme_artifact::{
    ArtifactEnvelope, ExecutionOutcome, MirFunctionKind, MirStore, MirStoreField,
    MirStoreFieldKind, MirUiGlyph, MirView, MirViewNode,
};
use grapheme_signatures::{SignatureEffect, find_op_spec};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};

use crate::error::RuntimeError;
use crate::eval_tree::{
    self, EvalNode, EvalTree, NodeId, PropMap, StringInterner, TreeBuilder, collect_store_reads,
    field_set,
};
use crate::fuel::{FuelBudget, FuelMeter, FuelSpan};
use crate::host::{CapabilityCall, CapabilityHost, HostCallError};
use crate::runtime::{RuntimeEngine, RuntimeOptions};
use crate::store_exec::{self, ExecFailure, FieldWrite};
use crate::store_value::{StoreFields, StoreValue, eval_view, view_type_name};

/// Why a store revision was committed (RFC-0007 A.8 / A.9).
///
/// `kind` is `mutation`, `task`, or `reload`. `name` is the mutation or task.
/// A reload has no name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionCause {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl RevisionCause {
    /// A mutation transaction.
    pub fn mutation(name: impl Into<String>) -> Self {
        Self {
            kind: "mutation".to_string(),
            name: Some(name.into()),
        }
    }

    /// One `apply` or `transition` inside a task.
    pub fn task(name: impl Into<String>) -> Self {
        Self {
            kind: "task".to_string(),
            name: Some(name.into()),
        }
    }

    /// Hot-reload migration (RFC-0007 A.9).
    pub fn reload() -> Self {
        Self {
            kind: "reload".to_string(),
            name: None,
        }
    }

    /// [`StoreSession::restore`] of a checkpoint.
    pub fn restore() -> Self {
        Self {
            kind: "restore".to_string(),
            name: None,
        }
    }

    fn label(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.kind.clone())
    }
}

/// One committed transaction on one store instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreRevision {
    pub store: String,
    pub revision: u64,
    /// What produced this revision. `kind` is `mutation`, `task`, `reload`, or `restore`.
    pub cause: RevisionCause,
    /// Every changed field as `[old, new]`, transient fields included.
    pub diff: Map<String, JsonValue>,
    /// `diff` filtered by history policy: transient fields removed.
    pub history_diff: Map<String, JsonValue>,
}

/// A field the reload reset because its type changed (RFC-0007 A.9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadDiagnostic {
    pub store: String,
    pub field: String,
    pub message: String,
}

/// Result of [`StoreSession::reload`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReloadOutcome {
    /// One revision per store whose stored fields changed. `cause.kind` is `reload`.
    pub revisions: Vec<StoreRevision>,
    /// Fields reset because their type changed.
    pub diagnostics: Vec<ReloadDiagnostic>,
    /// Tasks that were in flight when the reload fenced them.
    pub cancelled: Vec<String>,
}

/// Stored field values of every store, taken by [`StoreSession::checkpoint`]
/// so a host can put them back with [`StoreSession::restore`], for example
/// after rolling back a reload. It is only meaningful for the session that
/// took it.
#[derive(Debug, Clone)]
pub struct StoreCheckpoint {
    stores: BTreeMap<String, Vec<CheckpointField>>,
}

#[derive(Debug, Clone)]
struct CheckpointField {
    name: String,
    type_name: String,
    value: StoreValue,
}

/// Whether `value` is a state of `field`'s state machine, if it has one.
fn in_lifecycle(field: &MirStoreField, value: &StoreValue) -> bool {
    let Some(lifecycle) = &field.lifecycle else {
        return true;
    };
    let Some(state) = value.as_str() else {
        return false;
    };
    lifecycle
        .transitions
        .iter()
        .any(|(from, to)| from == state || to == state)
        || lifecycle.terminals.iter().any(|t| t == state)
}

/// Why a task made a capability call (RFC-0007 F.4). `generation` is unset in
/// this slice: concurrency fencing is not implemented yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectCause {
    /// Action id when the task was started from a view or `expose` action.
    pub action: Option<String>,
    pub task: String,
    pub generation: Option<u64>,
}

/// One capability call a store task made (RFC-0007 F.4).
///
/// Pure core helpers (`core.value`, `core.echo`, `core.set_fields`) are not
/// receipts. A call refused before dispatch is `failed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectReceipt {
    pub effect: u64,
    pub op: String,
    pub args: JsonValue,
    pub cause: EffectCause,
    pub store: String,
    pub revision: u64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Receipts carried by [`RuntimeError::TaskFailed`], if `err` is that failure.
pub fn task_failure_effects(err: &RuntimeError) -> Option<Vec<EffectReceipt>> {
    let RuntimeError::TaskFailed { effects, .. } = err else {
        return None;
    };
    serde_json::from_value(effects.clone()).ok()
}

/// The result of invoking a store mutation or task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreCommit {
    pub store: String,
    /// The store's revision after the invoke. Unchanged when nothing changed.
    pub revision: u64,
    /// `None` when the run changed no field, so no revision was committed.
    /// For tasks, this is the *last* committed revision of the run.
    pub committed: Option<StoreRevision>,
    /// Capability-call receipts from a task (RFC-0007 F.4). Empty for mutations
    /// and when the task only called pure core helpers. A failed task returns
    /// the same list on [`RuntimeError::TaskFailed`] instead of here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<EffectReceipt>,
    /// `Some("cancelled")` when a reload fenced this task (RFC-0007 A.9 / F.2).
    /// The task's later writes are dropped. Earlier commits stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone)]
struct StoreInstance {
    schema: MirStore,
    /// Typed field values. Lists and records are shared, so cloning the map
    /// does not copy rows. Snapshots and diffs convert to JSON at the edge.
    fields: StoreFields,
    revision: u64,
}

/// One event bound in a rendered view (RFC-0007 I.2). `id` is opaque and is
/// valid only while the binding's epoch is current.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewAction {
    pub id: String,
    pub key: String,
    pub event: String,
    pub target: String,
    pub bound_args: Map<String, JsonValue>,
    pub payload_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// A view evaluated against its store's latest revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewSnapshot {
    pub view: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Typed evaluated tree. [`Self::ir`] is its JSON export.
    #[serde(skip)]
    pub tree: EvalTree,
    /// The evaluated tree as `{ "$ir": "grapheme-ui/1", "root": node }`.
    /// Same bytes as [`Self::ir_json`].
    pub ir: JsonValue,
    pub actions: Vec<ViewAction>,
}

impl ViewSnapshot {
    /// JSON export of [`Self::tree`]: `{ "$ir": "grapheme-ui/1", "root": node }`.
    ///
    /// Equal to [`Self::ir`] for a snapshot this session built. A deserialized
    /// snapshot restores `ir` and leaves `tree` empty, and this method returns
    /// `ir` in that case.
    pub fn ir_json(&self) -> JsonValue {
        if self.tree.is_evaluated() {
            self.tree.to_json()
        } else {
            self.ir.clone()
        }
    }
}

/// A UI glyph evaluated as an app session snapshot (RFC-0007 I.2 / Part H).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub glyph: String,
    pub store: String,
    pub revision: u64,
    /// Typed evaluated tree. [`Self::ir`] is its JSON export.
    #[serde(skip)]
    pub tree: EvalTree,
    /// The evaluated tree as `{ "$ir": "grapheme-ui/1", "root": node }`.
    /// Same bytes as [`Self::ir_json`]. Existing readers, including grapheme-ui,
    /// keep using this field.
    pub ir: JsonValue,
    /// Event bindings in the tree, plus `expose`d mutations as `expose:<Name>` actions.
    pub actions: Vec<ViewAction>,
}

impl AppSnapshot {
    /// JSON export of [`Self::tree`]: `{ "$ir": "grapheme-ui/1", "root": node }`.
    ///
    /// Equal to [`Self::ir`] for a snapshot this session built. A deserialized
    /// snapshot restores `ir` and leaves `tree` empty, and this method returns
    /// `ir` in that case.
    pub fn ir_json(&self) -> JsonValue {
        if self.tree.is_evaluated() {
            self.tree.to_json()
        } else {
            self.ir.clone()
        }
    }
}

/// A node event binding and its epoch (RFC-0007 I.3).
#[derive(Debug, Clone)]
struct Binding {
    view: String,
    target: String,
    args: Map<String, JsonValue>,
    payload_params: Vec<String>,
    epoch: u64,
    mounted: bool,
}

/// An event binding found while evaluating a view, before it has an epoch.
struct BoundEvent {
    key: String,
    event: String,
    target: String,
    args: Map<String, JsonValue>,
    payload_params: Vec<String>,
    role: Option<String>,
    label: Option<String>,
}

const MAX_VIEW_DEPTH: usize = 64;

/// Called after each task commit, once that revision is visible to
/// [`StoreSession::snapshot`] and [`StoreSession::app_snapshot`].
///
/// Runs on the invoking thread, before the task continues and before
/// [`StoreSession::invoke`] returns. The callback may read the session
/// (`snapshot`, `app_snapshot`, `revision`, `revisions`). It must not call
/// [`StoreSession::invoke`], [`StoreSession::invoke_action`],
/// [`StoreSession::query`], [`StoreSession::mount`], or
/// [`StoreSession::set_commit_observer`].
///
/// Top-level mutations do not notify: they commit once, and `invoke` returns
/// that revision. A task notifies on every `apply` and on every mutation it
/// commits. Renderer-free: the argument is the committed revision, not a view.
pub type CommitObserver = Arc<dyn Fn(&StoreSession, &StoreRevision) + Send + Sync>;

/// How many revisions [`StoreSession::revisions`] keeps.
pub const REVISION_LOG_LIMIT: usize = 1024;

/// Owns one instance of every store declared by an artifact.
#[derive(Debug, Clone)]
pub struct StoreSession {
    artifact: RefCell<ArtifactEnvelope>,
    stores: RefCell<BTreeMap<String, StoreInstance>>,
    /// The latest [`REVISION_LOG_LIMIT`] revisions, oldest first.
    log: RefCell<VecDeque<StoreRevision>>,
    bindings: RefCell<BTreeMap<(String, String), Binding>>,
    rendered: RefCell<BTreeSet<String>>,
    /// Currently mounted UI glyph, if any.
    mounted: Option<String>,
    commit_observer: CommitObserverSlot,
    /// Set while the commit observer is running, so a callback that invokes
    /// the session fails instead of re-entering the task.
    notifying: Cell<bool>,
    /// Bumped by [`StoreSession::reload`]. A task captures it at start and
    /// stops committing once it no longer matches (RFC-0007 F.2).
    generation: Cell<u64>,
    /// Name of the task inside [`StoreSession::invoke`], if any.
    inflight: RefCell<Option<String>>,
    /// Bumped on every [`Self::bind`]. A mounted snapshot stamp is fresh only
    /// while this still matches the value recorded with that snapshot.
    bind_generation: Cell<u64>,
    /// Last successful [`Self::app_snapshot`]. [`Self::invoke_action`] skips
    /// its pre-invoke re-render while the stamp still matches: that render
    /// would not move epochs, and the caller snapshots again after the commit.
    snapshot_stamp: RefCell<Option<SnapshotStamp>>,
    /// Strings the loaded program names. Frozen per load: each evaluated tree
    /// layers its own table over it, so evaluation never copies or grows it.
    program_strings: RefCell<Arc<StringInterner>>,
    /// When false, [`Self::render`] and [`Self::app_snapshot`] leave `ir` as
    /// JSON null. [`ViewSnapshot::ir_json`] and [`AppSnapshot::ir_json`] still
    /// export the tree. Default is true, so `ir` stays populated.
    export_ir: bool,
    /// Host fuel copied into each evaluation. Unset does not count or time.
    fuel: FuelBudget,
    /// In-memory relational databases for this session (RFC-0018). Tasks that
    /// call `query`/`mutation on Database` read and write these tables.
    data: crate::data::DataSession,
}

/// Inputs of the last successful app snapshot. Compared, not reused: the tree
/// is evaluated again whenever the caller asks for one.
#[derive(Debug, Clone)]
struct SnapshotStamp {
    glyph: String,
    store: String,
    revision: u64,
    generation: u64,
    bind_generation: u64,
}

#[derive(Clone)]
struct CommitObserverSlot(Option<CommitObserver>);

impl std::fmt::Debug for CommitObserverSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(_) => f.write_str("Some(..)"),
            None => f.write_str("None"),
        }
    }
}

fn session_error(message: impl Into<String>) -> RuntimeError {
    RuntimeError::RuntimeError(message.into())
}

fn exec_error(name: &str, err: ExecFailure) -> RuntimeError {
    match err {
        ExecFailure::Fuel(fuel) => RuntimeError::FuelExhausted(fuel),
        ExecFailure::Other(message) => {
            session_error(format!("'{name}' failed; nothing committed: {message}"))
        }
    }
}

impl StoreSession {
    /// Creates revision 0 of every store from its field defaults.
    pub fn new(artifact: ArtifactEnvelope) -> Result<Self, RuntimeError> {
        Self::with_consts(artifact, &Map::new())
    }

    /// Like [`StoreSession::new`], with host-supplied values for `const` fields,
    /// keyed `{ "Store": { "field": value } }`.
    pub fn with_consts(
        artifact: ArtifactEnvelope,
        consts: &Map<String, JsonValue>,
    ) -> Result<Self, RuntimeError> {
        let program = program_strings(&artifact.payload.mir.views, &artifact.payload.mir.stores);
        let mut stores = BTreeMap::new();
        let empty = StoreFields::default();
        for schema in &artifact.payload.mir.stores {
            let seeds = consts.get(&schema.name).and_then(JsonValue::as_object);
            let mut fields = StoreFields::default();
            for field in stored_fields(schema) {
                let value = match seeds.and_then(|s| s.get(&field.name)) {
                    Some(seed) if field.kind == MirStoreFieldKind::Const => {
                        StoreValue::from_json(seed)
                    }
                    Some(_) => {
                        return Err(session_error(format!(
                            "state '{}': only const fields can be seeded, not '{}'",
                            schema.name, field.name
                        )));
                    }
                    None => eval_store_value(&field.value, &empty).map_err(|e| {
                        session_error(format!(
                            "state '{}': default of '{}': {e}",
                            schema.name, field.name
                        ))
                    })?,
                };
                fields.insert(field.name.clone(), value);
            }
            if let Some(unknown) = seeds.and_then(|s| s.keys().find(|k| fields.get(k).is_none())) {
                return Err(session_error(format!(
                    "state '{}' has no const field '{unknown}'",
                    schema.name
                )));
            }
            stores.insert(
                schema.name.clone(),
                StoreInstance {
                    schema: schema.clone(),
                    fields,
                    revision: 0,
                },
            );
        }
        if let Some(unknown) = consts.keys().find(|k| !stores.contains_key(*k)) {
            return Err(session_error(format!("no state named '{unknown}'")));
        }
        let data = crate::data::DataSession::in_memory(&artifact.payload.mir.databases);
        Ok(Self {
            artifact: RefCell::new(artifact),
            stores: RefCell::new(stores),
            log: RefCell::new(VecDeque::new()),
            bindings: RefCell::new(BTreeMap::new()),
            rendered: RefCell::new(BTreeSet::new()),
            mounted: None,
            commit_observer: CommitObserverSlot(None),
            notifying: Cell::new(false),
            generation: Cell::new(0),
            inflight: RefCell::new(None),
            bind_generation: Cell::new(0),
            snapshot_stamp: RefCell::new(None),
            program_strings: RefCell::new(Arc::new(program)),
            export_ir: true,
            fuel: FuelBudget::unset(),
            data,
        })
    }

    /// Set the fuel budget for later evaluations.
    ///
    /// Each [`Self::render`], [`Self::mount`], [`Self::app_snapshot`],
    /// [`Self::invoke`], [`Self::invoke_action`], and [`Self::query`] starts a
    /// fresh meter from this budget. Exhausting it returns
    /// [`RuntimeError::FuelExhausted`] and leaves the session able to run the
    /// next call. Unset (the default) does not count steps or read a clock.
    /// A per-call [`RuntimeOptions::fuel`] that is set overrides this budget
    /// for that invoke or query.
    pub fn set_fuel(&mut self, budget: FuelBudget) {
        self.fuel = budget;
    }

    /// The fuel budget later evaluations start from.
    pub fn fuel(&self) -> FuelBudget {
        self.fuel
    }

    fn with_session_fuel(&self, mut options: RuntimeOptions) -> RuntimeOptions {
        if options.fuel.is_unset() {
            options.fuel = self.fuel;
        }
        if options.data_session.is_none() {
            options.data_session = Some(self.data.clone());
        }
        options
    }

    /// Seed tables on a declared database. Used by tests and headless sessions.
    pub fn seed_database(
        &self,
        database: &str,
        tables: &Map<String, JsonValue>,
    ) -> Result<(), RuntimeError> {
        self.data.seed_tables(database, tables)
    }

    /// The relational data session owned by this store session.
    pub fn data_session(&self) -> &crate::data::DataSession {
        &self.data
    }

    /// When `export` is false, [`Self::render`] and [`Self::app_snapshot`] skip
    /// the `grapheme-ui/1` JSON export and leave `ir` as JSON null.
    ///
    /// [`ViewSnapshot::ir_json`] and [`AppSnapshot::ir_json`] still build that
    /// document from the typed tree. The default is `true`.
    pub fn set_export_ir(&mut self, export: bool) {
        self.export_ir = export;
    }

    /// Whether snapshots materialize [`AppSnapshot::ir`] / [`ViewSnapshot::ir`].
    pub fn export_ir(&self) -> bool {
        self.export_ir
    }

    /// Migrate this session onto `artifact` (RFC-0007 A.9).
    ///
    /// Plain and non-transient lifecycle fields are kept. `transient` fields,
    /// including transient lifecycle fields, reset to their defaults. `const`
    /// fields are kept unless their default changed. Added fields take their
    /// default, removed fields are dropped, and a field whose type changed is
    /// reset with a diagnostic. Derives are not stored; the next snapshot
    /// evaluates the new expressions. The migration of each changed store is
    /// one revision with `cause.kind` `"reload"`, and the revision counter
    /// continues.
    ///
    /// A task that is inside [`StoreSession::invoke`] is fenced: its generation
    /// is no longer current, further commits are dropped, and the invoke
    /// returns with `status: "cancelled"`. Calling this from the commit
    /// observer is supported. It does not re-enter the observer.
    pub fn reload(&self, artifact: ArtifactEnvelope) -> Result<ReloadOutcome, RuntimeError> {
        let cancelled = self
            .inflight
            .borrow()
            .clone()
            .into_iter()
            .collect::<Vec<_>>();
        self.generation.set(self.generation.get().saturating_add(1));
        let (revisions, diagnostics) = self.migrate(&artifact)?;
        *self.program_strings.borrow_mut() = Arc::new(program_strings(
            &artifact.payload.mir.views,
            &artifact.payload.mir.stores,
        ));
        self.data.ensure_schemas(&artifact.payload.mir.databases);
        *self.artifact.borrow_mut() = artifact;
        Ok(ReloadOutcome {
            revisions,
            diagnostics,
            cancelled,
        })
    }

    /// Every store's stored fields (transient and const included, derives
    /// not), with each field's type.
    pub fn checkpoint(&self) -> StoreCheckpoint {
        let stores = self
            .stores
            .borrow()
            .iter()
            .map(|(name, instance)| {
                let fields = stored_fields(&instance.schema)
                    .filter_map(|field| {
                        Some(CheckpointField {
                            name: field.name.clone(),
                            type_name: field.type_name.clone(),
                            value: instance.fields.get(&field.name)?.clone(),
                        })
                    })
                    .collect();
                (name.clone(), fields)
            })
            .collect();
        StoreCheckpoint { stores }
    }

    /// Put back the field values of `checkpoint`.
    ///
    /// A field is restored when the current program still has it as a stored
    /// field of the same type and, for a lifecycle field, its state machine
    /// still has the saved state. Other fields keep their current value. No
    /// lifecycle check runs: the values were already valid when taken. Each
    /// store that changed commits one revision with `cause.kind` `"restore"`,
    /// and the revision counter continues. Unlike a commit, it does not call
    /// the commit observer.
    pub fn restore(&self, checkpoint: &StoreCheckpoint) -> Vec<StoreRevision> {
        let mut revisions = Vec::new();
        let mut stores = self.stores.borrow_mut();
        for (name, instance) in stores.iter_mut() {
            let Some(saved) = checkpoint.stores.get(name) else {
                continue;
            };
            let mut next = instance.fields.clone();
            let mut diff = Map::new();
            let mut history_diff = Map::new();
            for field in stored_fields(&instance.schema) {
                let Some(saved) = saved.iter().find(|s| {
                    s.name == field.name
                        && s.type_name == field.type_name
                        && in_lifecycle(field, &s.value)
                }) else {
                    continue;
                };
                let current = instance.fields.get(&field.name);
                if current.is_some_and(|value| value.json_eq(&saved.value)) {
                    continue;
                }
                let change = JsonValue::Array(vec![
                    current.map_or(JsonValue::Null, |value| value.to_json()),
                    saved.value.to_json(),
                ]);
                if field.kind != MirStoreFieldKind::Transient {
                    history_diff.insert(field.name.clone(), change.clone());
                }
                diff.insert(field.name.clone(), change);
                next.insert(field.name.clone(), saved.value.clone());
            }
            if diff.is_empty() {
                continue;
            }
            instance.fields = next;
            instance.revision += 1;
            revisions.push(StoreRevision {
                store: name.clone(),
                revision: instance.revision,
                cause: RevisionCause::restore(),
                diff,
                history_diff,
            });
        }
        drop(stores);
        self.record(revisions.iter().cloned());
        revisions
    }

    /// Apply A.9 field rules and commit one reload revision per changed store.
    fn migrate(
        &self,
        artifact: &ArtifactEnvelope,
    ) -> Result<(Vec<StoreRevision>, Vec<ReloadDiagnostic>), RuntimeError> {
        let mut diagnostics = Vec::new();
        let mut revisions = Vec::new();
        let mut stores = self.stores.borrow_mut();
        let new_schemas = &artifact.payload.mir.stores;
        let stale: Vec<String> = stores
            .keys()
            .filter(|name| !new_schemas.iter().any(|schema| &schema.name == *name))
            .cloned()
            .collect();
        for name in stale {
            stores.remove(&name);
        }

        for schema in new_schemas {
            if !stores.contains_key(&schema.name) {
                let mut fields = StoreFields::default();
                let empty = StoreFields::default();
                for field in stored_fields(schema) {
                    let value = eval_store_value(&field.value, &empty).map_err(|e| {
                        session_error(format!(
                            "state '{}': default of '{}': {e}",
                            schema.name, field.name
                        ))
                    })?;
                    fields.insert(field.name.clone(), value);
                }
                stores.insert(
                    schema.name.clone(),
                    StoreInstance {
                        schema: schema.clone(),
                        fields,
                        revision: 0,
                    },
                );
                continue;
            }

            let instance = stores.get_mut(&schema.name).expect("store just checked");
            let old_schema = instance.schema.clone();
            let old_fields = instance.fields.clone();
            let mut next = StoreFields::default();
            let mut diff = Map::new();
            let mut history_diff = Map::new();
            let empty = StoreFields::default();
            for field in stored_fields(schema) {
                let previous = old_schema.fields.iter().find(|old| old.name == field.name);
                let default_value = eval_store_value(&field.value, &empty).map_err(|e| {
                    session_error(format!(
                        "state '{}': default of '{}': {e}",
                        schema.name, field.name
                    ))
                })?;
                let old_value = old_fields.get(&field.name).cloned();
                let new_value = match previous {
                    None => default_value.clone(),
                    Some(prev) if prev.type_name != field.type_name => {
                        diagnostics.push(ReloadDiagnostic {
                            store: schema.name.clone(),
                            field: field.name.clone(),
                            message: format!(
                                "field '{}' type changed from {} to {}; reset to its default",
                                field.name, prev.type_name, field.type_name
                            ),
                        });
                        default_value.clone()
                    }
                    Some(_) if field.kind == MirStoreFieldKind::Transient => default_value.clone(),
                    Some(_) if field.kind == MirStoreFieldKind::Const => {
                        let kept = old_value.clone().unwrap_or_else(|| default_value.clone());
                        if !kept.json_eq(&default_value) {
                            default_value.clone()
                        } else {
                            kept
                        }
                    }
                    Some(_) => old_value.clone().unwrap_or(default_value.clone()),
                };
                if let Some(old_value) = old_value.as_ref() {
                    if !old_value.json_eq(&new_value) {
                        let change =
                            JsonValue::Array(vec![old_value.to_json(), new_value.to_json()]);
                        if field.kind != MirStoreFieldKind::Transient {
                            history_diff.insert(field.name.clone(), change.clone());
                        }
                        diff.insert(field.name.clone(), change);
                    }
                } else {
                    let change = JsonValue::Array(vec![JsonValue::Null, new_value.to_json()]);
                    if field.kind != MirStoreFieldKind::Transient {
                        history_diff.insert(field.name.clone(), change.clone());
                    }
                    diff.insert(field.name.clone(), change);
                }
                next.insert(field.name.clone(), new_value);
            }
            instance.fields = next;
            instance.schema = schema.clone();
            if diff.is_empty() {
                continue;
            }
            instance.revision += 1;
            revisions.push(StoreRevision {
                store: schema.name.clone(),
                revision: instance.revision,
                cause: RevisionCause::reload(),
                diff,
                history_diff,
            });
        }
        drop(stores);
        self.record(revisions.iter().cloned());
        Ok((revisions, diagnostics))
    }

    /// Install `observer` for later task commits, or clear it.
    ///
    /// See [`CommitObserver`]. Replaces any observer already installed.
    pub fn set_commit_observer(&mut self, observer: Option<CommitObserver>) {
        self.commit_observer = CommitObserverSlot(observer);
    }

    fn ensure_not_notifying(&self) -> Result<(), RuntimeError> {
        if self.notifying.get() {
            return Err(session_error(
                "commit observer must not invoke, query, or mount the session",
            ));
        }
        Ok(())
    }

    /// Publish one task commit into the session and run the observer.
    ///
    /// The task executor calls this before the next step. The session log
    /// already contains `revision` when the observer runs.
    fn publish_task_commit(
        &self,
        store_name: &str,
        fields: &StoreFields,
        revision: &StoreRevision,
    ) {
        if let Some(instance) = self.stores.borrow_mut().get_mut(store_name) {
            instance.fields.clone_from(fields);
            instance.revision = revision.revision;
        }
        self.record([revision.clone()]);
        self.emit_commit(revision);
    }

    fn emit_commit(&self, revision: &StoreRevision) {
        let Some(observer) = self.commit_observer.0.clone() else {
            return;
        };
        self.notifying.set(true);
        observer(self, revision);
        self.notifying.set(false);
    }

    pub fn store_names(&self) -> Vec<String> {
        self.stores.borrow().keys().cloned().collect()
    }

    /// UI glyphs declared by the program (`glyph Name on Store { … }`).
    pub fn ui_glyphs(&self) -> Vec<MirUiGlyph> {
        self.artifact.borrow().payload.mir.ui_glyphs.clone()
    }

    /// Currently mounted UI glyph, if any.
    pub fn mounted_glyph(&self) -> Option<&str> {
        self.mounted.as_deref()
    }

    pub fn revision(&self, store: &str) -> Option<u64> {
        self.stores.borrow().get(store).map(|s| s.revision)
    }

    /// The latest committed revisions, oldest first. Only the last
    /// [`REVISION_LOG_LIMIT`] are kept.
    pub fn revisions(&self) -> Vec<StoreRevision> {
        self.log.borrow().iter().cloned().collect()
    }

    fn record(&self, revisions: impl IntoIterator<Item = StoreRevision>) {
        let mut log = self.log.borrow_mut();
        for revision in revisions {
            if log.len() == REVISION_LOG_LIMIT {
                log.pop_front();
            }
            log.push_back(revision);
        }
    }

    /// The store's stored fields plus its derives, evaluated at the latest revision.
    pub fn snapshot(&self, store: &str) -> Result<JsonValue, RuntimeError> {
        let fields = self.snapshot_fields(store)?;
        Ok(JsonValue::Object(fields.to_json()))
    }

    /// Hydrate mutable stored fields of `store` from a JSON object (such as
    /// pre-evaluated server loader state or client state passed into a server
    /// action). Unknown keys, `const` fields, and `derive` fields are ignored
    /// so callers can pass a full `snapshot()` object safely.
    pub fn hydrate_state(
        &mut self,
        store: &str,
        values: &Map<String, JsonValue>,
    ) -> Result<(), RuntimeError> {
        let mut stores = self.stores.borrow_mut();
        let instance = stores
            .get_mut(store)
            .ok_or_else(|| session_error(format!("no state named '{store}'")))?;
        let mut changed = false;
        for field in stored_fields(&instance.schema) {
            if field.kind == MirStoreFieldKind::Const {
                continue;
            }
            if let Some(raw) = values.get(&field.name) {
                instance
                    .fields
                    .insert(field.name.clone(), StoreValue::from_json(raw));
                changed = true;
            }
        }
        if changed {
            instance.revision += 1;
            self.snapshot_stamp.borrow_mut().take();
        }
        Ok(())
    }

    /// Stored fields plus derives, still typed. Derives read the stored fields,
    /// not each other.
    fn snapshot_fields(&self, store: &str) -> Result<StoreFields, RuntimeError> {
        let (mut out, derives) = {
            let stores = self.stores.borrow();
            let instance = stores
                .get(store)
                .ok_or_else(|| session_error(format!("no state named '{store}'")))?;
            let derives: Vec<(String, JsonValue)> = instance
                .schema
                .fields
                .iter()
                .filter(|field| field.kind == MirStoreFieldKind::Derive)
                .map(|field| (field.name.clone(), field.value.clone()))
                .collect();
            (instance.fields.clone(), derives)
        };
        if !derives.is_empty() {
            let stored = out.clone();
            for (name, value) in &derives {
                let value = eval_store_value(value, &stored)
                    .map_err(|e| session_error(format!("derive '{name}': {e}")))?;
                out.insert(name.clone(), value);
            }
        }
        Ok(out)
    }

    /// Runs a store query against the store's latest fields and returns its
    /// result. Queries are read-only: nothing is committed.
    pub fn query(
        &self,
        query: &str,
        args: Option<JsonValue>,
        options: RuntimeOptions,
        host: &mut dyn CapabilityHost,
    ) -> Result<JsonValue, RuntimeError> {
        let options = self.with_session_fuel(options);
        self.ensure_not_notifying()?;
        let (store, kind) = self.bound_store(query)?;
        if !matches!(kind, MirFunctionKind::Query) {
            return Err(session_error(format!(
                "'{query}' is a mutation; use invoke to run it"
            )));
        }
        let functions = self.artifact.borrow().payload.mir.functions.clone();
        if store_exec::can_execute_typed(&functions, query) {
            let lane = self
                .stores
                .borrow()
                .get(&store)
                .map(|instance| instance.fields.clone())
                .ok_or_else(|| session_error(format!("no state named '{store}'")))?;
            let output = self
                .run_typed(
                    &functions,
                    query,
                    lane,
                    args.as_ref(),
                    &options,
                    host,
                    |_, _| Ok(()),
                    // Queries do not commit, so a `set` is not a lifecycle write.
                    |_writes| Ok(()),
                    &|| false,
                )
                .map_err(|err| exec_error(query, err))?;
            return Ok(output.current.to_json());
        }
        let (state, _) = self.run(query, &store, args, options, host)?;
        Ok(state.current)
    }

    /// Runs a relational `query ... on Database` against this session's tables.
    pub fn query_data(
        &self,
        query: &str,
        args: Option<JsonValue>,
        mut options: RuntimeOptions,
        host: &mut dyn CapabilityHost,
    ) -> Result<JsonValue, RuntimeError> {
        options = self.with_session_fuel(options);
        self.ensure_not_notifying()?;
        self.bound_database(query, MirFunctionKind::Query)?;
        let mut artifact = self.artifact.borrow().clone();
        artifact.entrypoint = query.to_string();
        options.entrypoint_args = args;
        let (state, result) = RuntimeEngine::new(options).execute_artifact(&artifact, host)?;
        if !matches!(result.outcome, ExecutionOutcome::Succeeded) {
            return Err(session_error(format!(
                "'{query}' failed: {}",
                result.message.unwrap_or_default()
            )));
        }
        Ok(state.current)
    }

    /// Runs a relational `mutation ... on Database` against this session's tables.
    pub fn invoke_data(
        &self,
        mutation: &str,
        args: Option<JsonValue>,
        mut options: RuntimeOptions,
        host: &mut dyn CapabilityHost,
    ) -> Result<JsonValue, RuntimeError> {
        options = self.with_session_fuel(options);
        self.ensure_not_notifying()?;
        self.bound_database(mutation, MirFunctionKind::Mutation)?;
        let mut artifact = self.artifact.borrow().clone();
        artifact.entrypoint = mutation.to_string();
        options.entrypoint_args = args;
        let (state, result) = RuntimeEngine::new(options).execute_artifact(&artifact, host)?;
        if !matches!(result.outcome, ExecutionOutcome::Succeeded) {
            return Err(session_error(format!(
                "'{mutation}' failed: {}",
                result.message.unwrap_or_default()
            )));
        }
        Ok(state.current)
    }

    fn bound_database(
        &self,
        name: &str,
        expected: MirFunctionKind,
    ) -> Result<String, RuntimeError> {
        let artifact = self.artifact.borrow();
        let function = artifact
            .payload
            .mir
            .functions
            .iter()
            .find(|f| f.name == name)
            .ok_or_else(|| session_error(format!("'{name}' is not declared")))?;
        let kind_ok = match expected {
            MirFunctionKind::Query => matches!(function.kind, MirFunctionKind::Query),
            MirFunctionKind::Mutation => matches!(function.kind, MirFunctionKind::Mutation),
            _ => false,
        };
        if !kind_ok {
            return Err(session_error(format!(
                "'{name}' is not a {}",
                match expected {
                    MirFunctionKind::Query => "query",
                    MirFunctionKind::Mutation => "mutation",
                    _ => "data operation",
                }
            )));
        }
        function
            .database
            .clone()
            .ok_or_else(|| session_error(format!("'{name}' is not declared on a database")))
    }

    /// Evaluates `view` against its store's latest revision and returns the
    /// tree plus its action list. Rendering is read-only for stores; it only
    /// advances binding epochs whose node was remounted or rebound.
    pub fn render(&self, view: &str) -> Result<ViewSnapshot, RuntimeError> {
        let (built, events) = self.evaluate_view(view)?;
        self.rendered.borrow_mut().insert(view.to_string());
        let actions = self.bind(view, events);
        Ok(self.seal(built, actions))
    }

    /// Mounts a UI glyph and returns its app snapshot (RFC-0007 Part H / I.2).
    /// When `glyph` is `None`, mounts the program's sole UI glyph.
    pub fn mount(&mut self, glyph: Option<&str>) -> Result<AppSnapshot, RuntimeError> {
        self.ensure_not_notifying()?;
        let selected = self.resolve_ui_glyph(glyph)?.name.clone();
        self.mounted = Some(selected);
        self.app_snapshot()
    }

    /// Re-evaluates the mounted UI glyph: View IR, tree actions and `expose` actions.
    pub fn app_snapshot(&self) -> Result<AppSnapshot, RuntimeError> {
        // Drop the stamp first so a failed render cannot look current.
        self.snapshot_stamp.borrow_mut().take();
        let glyph_name = self
            .mounted
            .clone()
            .ok_or_else(|| session_error("no UI glyph is mounted; call mount first"))?;
        let glyph = self.find_ui_glyph(&glyph_name)?.clone();
        let mut view = self.render(&glyph.root)?;
        let mut actions = std::mem::take(&mut view.actions);
        actions.extend(self.expose_actions(&glyph)?);
        let revision = self.revision(&glyph.store).ok_or_else(|| {
            session_error(format!(
                "glyph '{}': no state named '{}'",
                glyph.name, glyph.store
            ))
        })?;
        let snap = AppSnapshot {
            glyph: glyph.name,
            store: glyph.store,
            revision,
            tree: view.tree,
            ir: view.ir,
            actions,
        };
        self.note_snapshot_stamp(&snap);
        Ok(snap)
    }

    /// `true` when re-rendering the mounted glyph would bind the same epochs.
    /// Store fields, the loaded program and the binding table are unchanged
    /// since the last successful [`Self::app_snapshot`].
    fn mounted_snapshot_is_fresh(&self) -> bool {
        let Some(mounted) = &self.mounted else {
            return false;
        };
        let stamp = self.snapshot_stamp.borrow();
        let Some(stamp) = stamp.as_ref() else {
            return false;
        };
        stamp.glyph == *mounted
            && stamp.generation == self.generation.get()
            && stamp.bind_generation == self.bind_generation.get()
            && self.revision(&stamp.store) == Some(stamp.revision)
    }

    fn note_snapshot_stamp(&self, snap: &AppSnapshot) {
        *self.snapshot_stamp.borrow_mut() = Some(SnapshotStamp {
            glyph: snap.glyph.clone(),
            store: snap.store.clone(),
            revision: snap.revision,
            generation: self.generation.get(),
            bind_generation: self.bind_generation.get(),
        });
    }

    /// Invokes the action `id` from a rendered view's current action list, or
    /// an `expose:<Name>` action from a mounted UI glyph. Rendered views are
    /// re-evaluated first when their bindings may have moved, so an id whose
    /// binding changed since it was handed out is rejected with `stale_action`.
    /// A mounted snapshot that is still current is not evaluated again.
    ///
    /// `payload` supplies arguments listed in the action's `payload_params`
    /// (e.g. TextField `change` → `value`). Bound args from the view win only
    /// for names not in the payload object; payload keys overlay when present.
    pub fn invoke_action(
        &mut self,
        id: &str,
        payload: Option<JsonValue>,
        options: RuntimeOptions,
        host: &mut dyn CapabilityHost,
    ) -> Result<StoreCommit, RuntimeError> {
        self.ensure_not_notifying()?;
        if self.mounted.is_some() {
            // The caller snapshots again after the commit. Re-render now only
            // when that snapshot would bind different epochs than the one the
            // action id came from.
            if !self.mounted_snapshot_is_fresh() {
                let _ = self.app_snapshot()?;
            }
        } else {
            for view in self.rendered.borrow().clone() {
                let (_, events) = self.evaluate_view(&view)?;
                self.bind(&view, events);
            }
        }
        if let Some(name) = id.strip_prefix("expose:") {
            let glyph_name = self.mounted.clone().ok_or_else(|| {
                session_error(format!(
                    "stale_action: '{id}' is an expose action but no UI glyph is mounted"
                ))
            })?;
            let glyph = self.find_ui_glyph(&glyph_name)?.clone();
            if !glyph.expose.iter().any(|e| e == name) {
                return Err(session_error(format!(
                    "stale_action: '{id}' is not in the current action list"
                )));
            }
            let (store, kind) = self.bound_store(name)?;
            if store != glyph.store {
                return Err(session_error(format!(
                    "expose '{name}' is not on glyph store '{}'",
                    glyph.store
                )));
            }
            if matches!(kind, MirFunctionKind::Query) {
                return Err(session_error(format!(
                    "'{name}' is a query; use query() to read exposed queries"
                )));
            }
            let artifact = self.artifact.borrow().clone();
            let required = artifact
                .payload
                .mir
                .functions
                .iter()
                .find(|f| f.name == name)
                .map(|f| {
                    f.params
                        .iter()
                        .filter(|p| p.required)
                        .map(|p| p.name.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let args =
                merge_action_args(&artifact, name, Map::new(), &required, payload.as_ref(), id)?;
            return self.invoke_calling(name, args, options, host, Some(id));
        }
        let Some(binding) = self
            .bindings
            .borrow()
            .iter()
            .find(|((key, event), b)| b.mounted && action_id(key, event, b.epoch) == id)
            .map(|(_, b)| b.clone())
        else {
            return Err(session_error(format!(
                "stale_action: '{id}' is not in the current action list"
            )));
        };
        let artifact = self.artifact.borrow().clone();
        let args = merge_action_args(
            &artifact,
            &binding.target,
            binding.args.clone(),
            &binding.payload_params,
            payload.as_ref(),
            id,
        )?;
        self.invoke_calling(&binding.target, args, options, host, Some(id))
    }

    fn resolve_ui_glyph(&self, glyph: Option<&str>) -> Result<MirUiGlyph, RuntimeError> {
        match glyph {
            Some(name) => self.find_ui_glyph(name),
            None => {
                let glyphs = self.artifact.borrow().payload.mir.ui_glyphs.clone();
                match glyphs.len() {
                    0 => Err(session_error(
                        "program has no UI glyph (`glyph Name on Store {{ … }}`)",
                    )),
                    1 => Ok(glyphs.into_iter().next().expect("one glyph")),
                    _ => Err(session_error(format!(
                        "program has multiple UI glyphs ({}); pass a name to mount",
                        glyphs
                            .iter()
                            .map(|g| g.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))),
                }
            }
        }
    }

    fn find_ui_glyph(&self, name: &str) -> Result<MirUiGlyph, RuntimeError> {
        self.artifact
            .borrow()
            .payload
            .mir
            .ui_glyphs
            .iter()
            .find(|g| g.name == name)
            .cloned()
            .ok_or_else(|| session_error(format!("no UI glyph named '{name}'")))
    }

    fn expose_actions(&self, glyph: &MirUiGlyph) -> Result<Vec<ViewAction>, RuntimeError> {
        let functions = self.artifact.borrow().payload.mir.functions.clone();
        let mut actions = Vec::new();
        for name in &glyph.expose {
            if let Some(func) = functions.iter().find(|f| &f.name == name) {
                if matches!(func.kind, MirFunctionKind::Query) {
                    // Exposed queries are readable via query(); they are not actions.
                    continue;
                }
                let payload_params = func
                    .params
                    .iter()
                    .filter(|p| p.required)
                    .map(|p| p.name.clone())
                    .collect();
                actions.push(ViewAction {
                    id: format!("expose:{name}"),
                    key: format!("expose/{name}"),
                    event: "invoke".to_string(),
                    target: name.clone(),
                    bound_args: Map::new(),
                    payload_params,
                    role: None,
                    label: Some(name.clone()),
                });
            }
            // Exposed views are mountable in a host slot; they are not actions.
        }
        Ok(actions)
    }

    fn evaluate_view(&self, name: &str) -> Result<(BuiltView, Vec<BoundEvent>), RuntimeError> {
        let view = self.find_view(name)?;
        let (scope, revision) = match &view.store {
            Some(store) => (self.snapshot_fields(store)?, self.revision(store)),
            None => (StoreFields::default(), None),
        };
        let root_scope = Scope::root(&scope);
        let mut events = Vec::new();
        let mut builder = TreeBuilder::default();
        let mut fuel = FuelMeter::start(self.fuel);
        let mut intern = StringInterner::layered(Arc::clone(&self.program_strings.borrow()));
        let root = self.evaluate_node(
            &view,
            &view.root,
            &Place {
                key: &view.root.key,
                scope: &root_scope,
                depth: 0,
            },
            &mut events,
            &mut intern,
            &mut builder,
            &mut fuel,
        )?;
        Ok((
            BuiltView {
                view: name.to_string(),
                store: view.store.clone(),
                revision,
                builder,
                intern,
                root,
            },
            events,
        ))
    }

    /// Intern action ids, write them onto the tree, and export `ir`.
    fn seal(&self, mut built: BuiltView, actions: Vec<ViewAction>) -> ViewSnapshot {
        for action in &actions {
            built.intern.intern(&action.id);
        }
        let mut tree = built.builder.finish(built.root, Arc::new(built.intern));
        eval_tree::attach_action_ids(&mut tree, &actions);
        // Opted-out hosts read `tree`. `ir_json()` still exports on demand.
        let ir = if self.export_ir {
            tree.to_json()
        } else {
            JsonValue::Null
        };
        ViewSnapshot {
            view: built.view,
            store: built.store,
            revision: built.revision,
            tree,
            ir,
            actions,
        }
    }

    fn find_view(&self, name: &str) -> Result<MirView, RuntimeError> {
        self.artifact
            .borrow()
            .payload
            .mir
            .views
            .iter()
            .find(|v| v.name == name)
            .cloned()
            .ok_or_else(|| session_error(format!("no view named '{name}'")))
    }

    /// Expands `if` / `for` children into realized nodes (RFC-0007 C.7).
    fn evaluate_children(
        &self,
        view: &MirView,
        node: &MirViewNode,
        place: &Place<'_>,
        sink: &mut ChildSink<'_>,
    ) -> Result<(), RuntimeError> {
        self.expand_list(view, &node.key, &node.children, place, sink)
    }

    /// Splices `nodes` into `sink.out`. `struct_key` is the compiler key of their
    /// parent; `place.key` is that parent's key in this render.
    fn expand_list(
        &self,
        view: &MirView,
        struct_key: &str,
        nodes: &[MirViewNode],
        place: &Place<'_>,
        sink: &mut ChildSink<'_>,
    ) -> Result<(), RuntimeError> {
        for child in nodes {
            let suffix = child.key.strip_prefix(struct_key).unwrap_or(&child.key);
            let child_key = format!("{}{suffix}", place.key);
            if let Some(when) = &child.when {
                collect_store_reads(when, sink.reads);
                let branch = self.if_branch(view, child, &child_key, place.scope)?;
                let branch_place = Place {
                    key: &child_key,
                    scope: place.scope,
                    depth: place.depth,
                };
                self.expand_list(view, &child.key, branch, &branch_place, sink)?;
                continue;
            }
            if let Some(repeat) = &child.repeat {
                collect_store_reads(&repeat.source, sink.reads);
                collect_store_reads(&repeat.key, sink.reads);
                self.expand_for(view, child, &child_key, place, sink)?;
                continue;
            }
            let child_id = self.evaluate_node(
                view,
                child,
                &Place {
                    key: &child_key,
                    scope: place.scope,
                    depth: place.depth,
                },
                sink.events,
                sink.intern,
                sink.builder,
                sink.fuel,
            )?;
            sink.out.push(child_id);
        }
        Ok(())
    }

    fn expand_for(
        &self,
        view: &MirView,
        node: &MirViewNode,
        child_key: &str,
        place: &Place<'_>,
        sink: &mut ChildSink<'_>,
    ) -> Result<(), RuntimeError> {
        let Some(repeat) = &node.repeat else {
            return Ok(());
        };
        let fail = |message: String| {
            session_error(format!(
                "view '{}', element '{child_key}': {message}",
                view.name
            ))
        };
        // A plain `$path` aliases the list already in the store or an outer
        // row. Anything computed (a filter, a concat) is materialized once.
        let source_owned;
        let source_ref = if let Some(path) = pure_var_path(&repeat.source)
            && let Some(found) = borrow_path(place.scope, path)
        {
            found
        } else {
            source_owned = eval_view_value(&repeat.source, place.scope)
                .map_err(|e| fail(format!("for source: {e}")))?;
            &source_owned
        };
        let items = source_ref.as_list().ok_or_else(|| {
            fail(format!(
                "for source must be a list, found {}",
                view_type_name(source_ref)
            ))
        })?;
        let mut seen_keys = BTreeSet::new();
        for (index, item_value) in items.iter().enumerate() {
            sink.fuel
                .charge(FuelSpan::from_mir(node.span))
                .map_err(RuntimeError::FuelExhausted)?;
            // `$item` borrows the row. `$index` is the only value this frame owns.
            let mut borrowed = [None, None];
            borrowed[0] = Some((repeat.item.as_str(), item_value));
            let owned = repeat.index.as_ref().map(|index_name| {
                let index = match i64::try_from(index) {
                    Ok(value) => StoreValue::Int(value),
                    Err(_) => StoreValue::UInt(index as u64),
                };
                (index_name.as_str(), index)
            });
            let row_scope = Scope::frame(place.scope, borrowed, owned);
            let item_key = eval_view_value(&repeat.key, &row_scope)
                .map_err(|e| fail(format!("for key: {e}")))?;
            let item_key = match item_key.row_key() {
                Ok(key) => escape_key_segment(&key),
                Err(message) => return Err(fail(message)),
            };
            if !seen_keys.insert(item_key.clone()) {
                return Err(fail(format!("duplicate for key '{item_key}'")));
            }
            let row_key = format!("{child_key}/{item_key}");
            let row = Place {
                key: &row_key,
                scope: &row_scope,
                depth: place.depth,
            };
            self.evaluate_children(view, node, &row, sink)?;
        }
        Ok(())
    }

    /// The `if` branch to expand. The condition must be `Bool`; `0` is not true.
    fn if_branch<'a>(
        &self,
        view: &MirView,
        node: &'a MirViewNode,
        key: &str,
        scope: &Scope<'_>,
    ) -> Result<&'a [MirViewNode], RuntimeError> {
        let fail = |message: String| {
            session_error(format!("view '{}', element '{key}': {message}", view.name))
        };
        let cond = node
            .when
            .as_ref()
            .ok_or_else(|| fail("if is missing a condition".to_string()))?;
        let value = eval_view_value(cond, scope).map_err(|e| fail(format!("if condition: {e}")))?;
        match value {
            StoreValue::Bool(true) => Ok(&node.children),
            StoreValue::Bool(false) => Ok(&node.else_children),
            other => Err(fail(format!(
                "if condition must be Bool, found {}",
                view_type_name(&other)
            ))),
        }
    }

    /// Evaluates `node` with its key rebased from the view's root key onto `key`,
    /// expanding view references in place.
    #[allow(clippy::too_many_arguments)]
    fn evaluate_node(
        &self,
        view: &MirView,
        node: &MirViewNode,
        place: &Place<'_>,
        events: &mut Vec<BoundEvent>,
        intern: &mut StringInterner,
        builder: &mut TreeBuilder,
        fuel: &mut FuelMeter,
    ) -> Result<NodeId, RuntimeError> {
        let fail = |message: String| {
            session_error(format!(
                "view '{}', element '{}': {message}",
                view.name, place.key
            ))
        };
        if let Some(name) = &node.view {
            fuel.charge(FuelSpan::from_mir(node.span))
                .map_err(RuntimeError::FuelExhausted)?;
            if place.depth >= MAX_VIEW_DEPTH {
                return Err(fail(format!(
                    "view references nest deeper than {MAX_VIEW_DEPTH}"
                )));
            }
            let referenced = self.find_view(name)?;
            let nested = Place {
                key: place.key,
                scope: place.scope,
                depth: place.depth + 1,
            };
            let id = self.evaluate_node(
                &referenced,
                &referenced.root,
                &nested,
                events,
                intern,
                builder,
                fuel,
            )?;
            builder.set_view(id, intern.intern(name));
            return Ok(id);
        }

        let mut reads = BTreeSet::new();
        let mut prop_entries = Vec::new();
        let mut label = None;
        for (name, value) in &node.props {
            collect_store_reads(value, &mut reads);
            let value = eval_view_value(value, place.scope)
                .map_err(|e| fail(format!("prop '{name}': {e}")))?;
            if name == "label" {
                label = Some(value.display());
            }
            prop_entries.push((intern.intern(name), value.to_prop(intern)));
        }
        let mut children = Vec::new();
        self.evaluate_children(
            view,
            node,
            place,
            &mut ChildSink {
                events,
                reads: &mut reads,
                builder,
                out: &mut children,
                intern,
                fuel,
            },
        )?;
        if label.is_none() {
            label = first_text_in(builder, intern, &children);
        }
        let mut event_entries = Vec::new();
        for (event, binding) in &node.events {
            let mut args = Map::new();
            let mut arg_entries = Vec::new();
            for (name, value) in &binding.args {
                collect_store_reads(value, &mut reads);
                let value = eval_view_value(value, place.scope)
                    .map_err(|e| fail(format!("argument '{name}' of '{}': {e}", binding.target)))?;
                args.insert(name.clone(), value.to_json());
                arg_entries.push((intern.intern(name), value.to_prop(intern)));
            }
            event_entries.push((
                intern.intern(event),
                crate::eval_tree::EventBinding {
                    target: intern.intern(&binding.target),
                    args: PropMap {
                        entries: arg_entries,
                    },
                    payload_params: binding
                        .payload_params
                        .iter()
                        .map(|param| intern.intern(param))
                        .collect(),
                    id: None,
                },
            ));
            events.push(BoundEvent {
                key: place.key.to_string(),
                event: event.clone(),
                target: binding.target.clone(),
                args,
                payload_params: binding.payload_params.clone(),
                role: node.role.clone(),
                label: label.clone(),
            });
        }
        let read_set = field_set(&reads, intern);
        Ok(builder.push(EvalNode {
            prim: node.prim.as_deref().map(|prim| intern.intern(prim)),
            key: intern.intern(place.key),
            role: node.role.as_deref().map(|role| intern.intern(role)),
            view: None,
            props: PropMap {
                entries: prop_entries,
            },
            events: crate::eval_tree::EventMap {
                entries: event_entries,
            },
            children,
            reads: read_set,
        }))
    }

    /// Assigns epochs: a binding keeps its epoch while its node stays mounted
    /// with the same target, arguments and payload params; otherwise the epoch
    /// advances.
    fn bind(&self, view: &str, events: Vec<BoundEvent>) -> Vec<ViewAction> {
        self.bind_generation
            .set(self.bind_generation.get().wrapping_add(1));
        let mut seen = BTreeSet::new();
        let mut actions = Vec::new();
        let mut bindings = self.bindings.borrow_mut();
        for event in events {
            let slot = (event.key.clone(), event.event.clone());
            let binding = bindings.entry(slot.clone()).or_insert_with(|| Binding {
                view: view.to_string(),
                target: event.target.clone(),
                args: event.args.clone(),
                payload_params: event.payload_params.clone(),
                epoch: 0,
                mounted: false,
            });
            if !binding.mounted
                || binding.view != view
                || binding.target != event.target
                || binding.args != event.args
                || binding.payload_params != event.payload_params
            {
                binding.epoch += 1;
            }
            binding.view = view.to_string();
            binding.target = event.target.clone();
            binding.args = event.args.clone();
            binding.payload_params = event.payload_params.clone();
            binding.mounted = true;
            actions.push(ViewAction {
                id: action_id(&event.key, &event.event, binding.epoch),
                key: event.key,
                event: event.event,
                target: event.target,
                bound_args: event.args,
                payload_params: event.payload_params,
                role: event.role,
                label: event.label,
            });
            seen.insert(slot);
        }
        for (slot, binding) in &mut *bindings {
            if binding.view == view && !seen.contains(slot) {
                binding.mounted = false;
            }
        }
        actions
    }

    fn bound_store(&self, name: &str) -> Result<(String, MirFunctionKind), RuntimeError> {
        self.artifact
            .borrow()
            .payload
            .mir
            .functions
            .iter()
            .find(|f| f.name == name)
            .and_then(|f| f.store.clone().map(|s| (s, f.kind.clone())))
            .ok_or_else(|| session_error(format!("'{name}' is not declared on a state store")))
    }

    fn run(
        &self,
        name: &str,
        store: &str,
        args: Option<JsonValue>,
        mut options: RuntimeOptions,
        host: &mut dyn CapabilityHost,
    ) -> Result<(crate::AgentState, Vec<FieldWrite>), RuntimeError> {
        let instance = self
            .stores
            .borrow()
            .get(store)
            .cloned()
            .ok_or_else(|| session_error(format!("no state named '{store}'")))?;
        let mut artifact = self.artifact.borrow().clone();
        artifact.entrypoint = name.to_string();
        let fields = JsonValue::Object(encode_fields(&instance.fields));
        options.initial_state_current = Some(fields.clone());
        options.initial_state_lane = Some(fields);
        options.entrypoint_args = args;
        let mut recorder = WriteRecorder {
            inner: host,
            writes: Vec::new(),
        };
        let (state, result) =
            RuntimeEngine::new(options).execute_artifact(&artifact, &mut recorder)?;
        if !matches!(result.outcome, ExecutionOutcome::Succeeded) {
            return Err(session_error(format!(
                "'{name}' failed; nothing committed: {}",
                result.message.unwrap_or_default()
            )));
        }
        Ok((state, recorder.writes))
    }

    /// Runs a mutation or task (declared `on` a store) against the store's
    /// latest fields. Mutations commit one revision for the whole run. Tasks
    /// commit one revision per `apply`/`transition` and may call capabilities.
    /// A mutation called from a task commits once, when that call returns.
    pub fn invoke(
        &mut self,
        mutation: &str,
        args: Option<JsonValue>,
        options: RuntimeOptions,
        host: &mut dyn CapabilityHost,
    ) -> Result<StoreCommit, RuntimeError> {
        self.invoke_calling(mutation, args, options, host, None)
    }

    fn invoke_calling(
        &mut self,
        mutation: &str,
        args: Option<JsonValue>,
        options: RuntimeOptions,
        host: &mut dyn CapabilityHost,
        action: Option<&str>,
    ) -> Result<StoreCommit, RuntimeError> {
        let options = self.with_session_fuel(options);
        self.ensure_not_notifying()?;
        let (store_name, kind) = self.bound_store(mutation)?;
        if matches!(kind, MirFunctionKind::Query) {
            return Err(session_error(format!(
                "'{mutation}' is a query; queries are read-only"
            )));
        }
        self.check_from_states(mutation, &store_name)?;
        if matches!(kind, MirFunctionKind::Task) {
            return self.invoke_task(mutation, &store_name, args, options, host, action);
        }
        let functions = self.artifact.borrow().payload.mir.functions.clone();
        if store_exec::can_execute_typed(&functions, mutation) {
            let schema = self
                .stores
                .borrow()
                .get(&store_name)
                .map(|instance| instance.schema.clone())
                .ok_or_else(|| session_error(format!("no state named '{store_name}'")))?;
            let lane = self
                .stores
                .borrow()
                .get(&store_name)
                .map(|instance| instance.fields.clone())
                .ok_or_else(|| session_error(format!("no state named '{store_name}'")))?;
            let output = self
                .run_typed(
                    &functions,
                    mutation,
                    lane,
                    args.as_ref(),
                    &options,
                    host,
                    |_, _| Ok(()),
                    |writes| validate_writes(&schema, mutation, writes),
                    &|| false,
                )
                .map_err(|err| exec_error(mutation, err))?;
            return self.commit_fields(
                &store_name,
                &RevisionCause::mutation(mutation),
                &output.lane,
                &output.writes,
            );
        }
        let (state, writes) = self.run(mutation, &store_name, args, options, host)?;
        let next = state
            .state_lane
            .as_ref()
            .or(Some(&state.current))
            .and_then(JsonValue::as_object)
            .cloned()
            .unwrap_or_default();
        let next = parse_fields(&next);
        self.commit_fields(
            &store_name,
            &RevisionCause::mutation(mutation),
            &next,
            &writes,
        )
    }

    /// Refuses `name` before it runs when a lifecycle field is in a state the
    /// compiler found it cannot run from (`MirFunction::from_states`).
    fn check_from_states(&self, name: &str, store_name: &str) -> Result<(), RuntimeError> {
        let artifact = self.artifact.borrow();
        let Some(function) = artifact
            .payload
            .mir
            .functions
            .iter()
            .find(|f| f.name == name)
        else {
            return Ok(());
        };
        if function.from_states.is_empty() {
            return Ok(());
        }
        let stores = self.stores.borrow();
        let Some(instance) = stores.get(store_name) else {
            return Ok(());
        };
        for (field, states) in &function.from_states {
            // Store strings own their text. The session no longer has an interner.
            let current = instance
                .fields
                .get(field)
                .and_then(StoreValue::as_str)
                .unwrap_or("");
            if !states.iter().any(|s| s == current) {
                let legal = if states.is_empty() {
                    "no state".to_string()
                } else {
                    states.join(", ")
                };
                return Err(session_error(format!(
                    "invalid_transition: '{name}' cannot run while '{field}' is '{current}'; it runs from {legal}; nothing committed"
                )));
            }
        }
        Ok(())
    }

    fn invoke_task(
        &self,
        task: &str,
        store_name: &str,
        args: Option<JsonValue>,
        mut options: RuntimeOptions,
        host: &mut dyn CapabilityHost,
        action: Option<&str>,
    ) -> Result<StoreCommit, RuntimeError> {
        let (fields, mut sink) = {
            let instance = self
                .stores
                .borrow()
                .get(store_name)
                .cloned()
                .ok_or_else(|| session_error(format!("no state named '{store_name}'")))?;
            (
                JsonValue::Object(encode_fields(&instance.fields)),
                TaskCommitSink {
                    store: store_name.to_string(),
                    schema: instance.schema.clone(),
                    fields: instance.fields.clone(),
                    revision: instance.revision,
                    log: Vec::new(),
                    last_committed: None,
                },
            )
        };
        let functions = self.artifact.borrow().payload.mir.functions.clone();
        if store_exec::can_execute_typed(&functions, task) {
            return self.invoke_task_typed(
                &functions,
                task,
                store_name,
                args.as_ref(),
                &options,
                host,
                sink,
            );
        }
        let mut artifact = self.artifact.borrow().clone();
        artifact.entrypoint = task.to_string();
        options.initial_state_current = Some(fields.clone());
        options.initial_state_lane = Some(fields);
        options.entrypoint_args = args;

        let generation = self.generation.get();
        *self.inflight.borrow_mut() = Some(task.to_string());
        let mut effects = Vec::new();
        let mut effect_seq = 0u64;
        let store_for_hook = store_name.to_string();
        let mut on_commit = |revision: &StoreRevision, fields: StoreFields| {
            self.publish_task_commit(&store_for_hook, &fields, revision);
        };
        let is_fenced = || self.generation.get() != generation;
        let executed = {
            let mut task_host = TaskHost {
                sink: &mut sink,
                cause: task.to_string(),
                action: action.map(str::to_string),
                inner: host,
                effects: &mut effects,
                effect_seq: &mut effect_seq,
                txns: Vec::new(),
                on_commit: &mut on_commit,
                fenced: &is_fenced,
            };
            RuntimeEngine::new(options).execute_artifact(&artifact, &mut task_host)
        };

        let fenced = self.generation.get() != generation;
        *self.inflight.borrow_mut() = None;

        // Each task commit was published as it happened, including when a
        // later step fails. Copy the final fields again so a commit that
        // changed nothing still leaves the sink's copy in place. A fenced
        // task must not copy back: reload already migrated the session.
        let commits = sink.log.len();
        let last_committed = sink.last_committed.clone();
        let revision = sink.revision;
        if !fenced {
            let mut stores = self.stores.borrow_mut();
            let Some(instance) = stores.get_mut(store_name) else {
                return Err(session_error(format!("no state named '{store_name}'")));
            };
            instance.fields = sink.fields;
            instance.revision = sink.revision;
        }

        if fenced {
            return Ok(StoreCommit {
                store: store_name.to_string(),
                revision: self.revision(store_name).unwrap_or(revision),
                committed: None,
                effects,
                status: Some("cancelled".to_string()),
            });
        }

        let failure = match executed {
            Err(RuntimeError::FuelExhausted(fuel)) => {
                return Err(RuntimeError::FuelExhausted(fuel));
            }
            Ok((_, result)) if matches!(result.outcome, ExecutionOutcome::Succeeded) => None,
            Ok((_, result)) => Some(format!(
                "'{task}' failed after {commits} commit(s): outcome={:?} message={} trace={:?}",
                result.outcome,
                result.message.unwrap_or_default(),
                result.trace_summary
            )),
            Err(err) => Some(format!("'{task}' failed after {commits} commit(s): {err}")),
        };
        if let Some(message) = failure {
            let effects_json =
                serde_json::to_value(&effects).unwrap_or_else(|_| JsonValue::Array(Vec::new()));
            return Err(RuntimeError::TaskFailed {
                message,
                effects: effects_json,
            });
        }
        Ok(StoreCommit {
            store: store_name.to_string(),
            revision,
            committed: last_committed,
            effects,
            status: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run_typed(
        &self,
        functions: &[grapheme_artifact::MirFunction],
        name: &str,
        lane: StoreFields,
        args: Option<&JsonValue>,
        options: &RuntimeOptions,
        host: &mut dyn CapabilityHost,
        on_commit: impl FnMut(&StoreFields, &[FieldWrite]) -> Result<(), String>,
        validate: impl FnMut(&[FieldWrite]) -> Result<(), String>,
        fenced: &dyn Fn() -> bool,
    ) -> Result<store_exec::ExecOutput, ExecFailure> {
        store_exec::execute(
            functions,
            name,
            lane,
            args,
            &options.capability_policy,
            host,
            on_commit,
            validate,
            fenced,
            options.fuel,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_task_typed(
        &self,
        functions: &[grapheme_artifact::MirFunction],
        task: &str,
        store_name: &str,
        args: Option<&JsonValue>,
        options: &RuntimeOptions,
        host: &mut dyn CapabilityHost,
        mut sink: TaskCommitSink,
    ) -> Result<StoreCommit, RuntimeError> {
        let generation = self.generation.get();
        *self.inflight.borrow_mut() = Some(task.to_string());
        let schema = sink.schema.clone();
        let executed = self.run_typed(
            functions,
            task,
            sink.fields.clone(),
            args,
            options,
            host,
            |lane, writes| {
                let before = sink.log.len();
                sink.commit(task, lane, writes)?;
                if sink.log.len() > before {
                    let revision = sink.last_committed.clone().expect("task commit");
                    self.publish_task_commit(store_name, &sink.fields, &revision);
                }
                Ok(())
            },
            |writes| validate_writes(&schema, task, writes),
            &|| self.generation.get() != generation,
        );
        let fenced = self.generation.get() != generation;
        *self.inflight.borrow_mut() = None;
        let commits = sink.log.len();
        let last_committed = sink.last_committed.clone();
        let revision = sink.revision;
        if !fenced && let Some(instance) = self.stores.borrow_mut().get_mut(store_name) {
            instance.fields = sink.fields;
            instance.revision = sink.revision;
        }
        if fenced {
            return Ok(StoreCommit {
                store: store_name.to_string(),
                revision: self.revision(store_name).unwrap_or(revision),
                committed: None,
                effects: Vec::new(),
                status: Some("cancelled".to_string()),
            });
        }
        if let Err(err) = executed {
            return Err(match err {
                ExecFailure::Fuel(fuel) => RuntimeError::FuelExhausted(fuel),
                ExecFailure::Other(message) => RuntimeError::TaskFailed {
                    message: format!("'{task}' failed after {commits} commit(s): {message}"),
                    effects: JsonValue::Array(Vec::new()),
                },
            });
        }
        Ok(StoreCommit {
            store: store_name.to_string(),
            revision,
            committed: last_committed,
            effects: Vec::new(),
            status: None,
        })
    }

    fn commit_fields(
        &mut self,
        store_name: &str,
        cause: &RevisionCause,
        next: &StoreFields,
        writes: &[FieldWrite],
    ) -> Result<StoreCommit, RuntimeError> {
        let mut stores = self.stores.borrow_mut();
        let instance = stores
            .get_mut(store_name)
            .ok_or_else(|| session_error(format!("no state named '{store_name}'")))?;
        let mut transitioned = Vec::new();
        for (name, from, to) in writes {
            let Some(field) = instance.schema.fields.iter().find(|f| &f.name == name) else {
                continue;
            };
            match field.kind {
                MirStoreFieldKind::Const | MirStoreFieldKind::Derive => {
                    return Err(session_error(format!(
                        "'{}' wrote read-only field '{name}'; nothing committed",
                        cause.label()
                    )));
                }
                _ if field.lifecycle.is_some() => {
                    check_lifecycle(field, from, to)?;
                    transitioned.push(name.as_str());
                }
                _ => {}
            }
        }

        let mut diff = Map::new();
        let mut history_diff = Map::new();
        for field in stored_fields(&instance.schema) {
            let old = instance
                .fields
                .get(&field.name)
                .cloned()
                .unwrap_or(StoreValue::None);
            let Some(new) = next.get(&field.name) else {
                continue;
            };
            if new.json_eq(&old) && !transitioned.contains(&field.name.as_str()) {
                continue;
            }
            if field.kind == MirStoreFieldKind::Const {
                return Err(session_error(format!(
                    "'{}' wrote read-only field '{}'; nothing committed",
                    cause.label(),
                    field.name
                )));
            }
            let change = JsonValue::Array(vec![old.to_json(), new.to_json()]);
            if field.kind != MirStoreFieldKind::Transient {
                history_diff.insert(field.name.clone(), change.clone());
            }
            diff.insert(field.name.clone(), change);
        }

        if diff.is_empty() {
            return Ok(StoreCommit {
                store: store_name.to_string(),
                revision: instance.revision,
                committed: None,
                effects: Vec::new(),
                status: None,
            });
        }
        for field in stored_fields(&instance.schema) {
            if diff.contains_key(&field.name)
                && let Some(value) = next.get(&field.name)
            {
                instance.fields.insert(field.name.clone(), value.clone());
            }
        }
        instance.revision += 1;
        let revision = StoreRevision {
            store: store_name.to_string(),
            revision: instance.revision,
            cause: cause.clone(),
            diff,
            history_diff,
        };
        self.record([revision.clone()]);
        Ok(StoreCommit {
            store: store_name.to_string(),
            revision: instance.revision,
            committed: Some(revision),
            effects: Vec::new(),
            status: None,
        })
    }
}

/// Records every field write a store mutation makes, in order, so lifecycle
/// edges are validated per transition (including same-value self-edges) rather
/// than from the net diff.
struct WriteRecorder<'a> {
    inner: &'a mut dyn CapabilityHost,
    writes: Vec<FieldWrite>,
}

impl CapabilityHost for WriteRecorder<'_> {
    fn call(&mut self, call: &CapabilityCall) -> Result<JsonValue, HostCallError> {
        if call.capability == "core.set_fields" {
            let input = call
                .args
                .get("input")
                .or_else(|| call.args.get("__input"))
                .and_then(JsonValue::as_object);
            if let Some(fields) = call.args.get("fields").and_then(JsonValue::as_object) {
                for (name, to) in fields {
                    let from = input
                        .and_then(|i| i.get(name))
                        .cloned()
                        .unwrap_or(JsonValue::Null);
                    self.writes.push((name.clone(), from, to.clone()));
                }
            }
        }
        self.inner.call(call)
    }
}

/// In-flight store state for a task run; merged back into the session after.
struct TaskCommitSink {
    store: String,
    schema: MirStore,
    fields: StoreFields,
    revision: u64,
    log: Vec<StoreRevision>,
    last_committed: Option<StoreRevision>,
}

impl TaskCommitSink {
    fn commit(
        &mut self,
        cause: &str,
        next: &StoreFields,
        writes: &[FieldWrite],
    ) -> Result<(), String> {
        let mut transitioned = Vec::new();
        for (name, from, to) in writes {
            let Some(field) = self.schema.fields.iter().find(|f| &f.name == name) else {
                continue;
            };
            match field.kind {
                MirStoreFieldKind::Const | MirStoreFieldKind::Derive => {
                    return Err(format!(
                        "'{cause}' wrote read-only field '{name}'; nothing committed"
                    ));
                }
                _ if field.lifecycle.is_some() => {
                    check_lifecycle(field, from, to).map_err(|e| e.to_string())?;
                    transitioned.push(name.as_str());
                }
                _ => {}
            }
        }

        let mut diff = Map::new();
        let mut history_diff = Map::new();
        for field in stored_fields(&self.schema) {
            let old = self
                .fields
                .get(&field.name)
                .cloned()
                .unwrap_or(StoreValue::None);
            let Some(new) = next.get(&field.name) else {
                continue;
            };
            if new.json_eq(&old) && !transitioned.contains(&field.name.as_str()) {
                continue;
            }
            if field.kind == MirStoreFieldKind::Const {
                return Err(format!(
                    "'{cause}' wrote read-only field '{}'; nothing committed",
                    field.name
                ));
            }
            let change = JsonValue::Array(vec![old.to_json(), new.to_json()]);
            if field.kind != MirStoreFieldKind::Transient {
                history_diff.insert(field.name.clone(), change.clone());
            }
            diff.insert(field.name.clone(), change);
        }
        if diff.is_empty() {
            return Ok(());
        }
        for field in stored_fields(&self.schema) {
            if diff.contains_key(&field.name)
                && let Some(value) = next.get(&field.name)
            {
                self.fields.insert(field.name.clone(), value.clone());
            }
        }
        self.revision += 1;
        let revision = StoreRevision {
            store: self.store.clone(),
            revision: self.revision,
            cause: RevisionCause::task(cause),
            diff,
            history_diff,
        };
        self.last_committed = Some(revision.clone());
        self.log.push(revision);
        Ok(())
    }
}

/// Writes buffered while a task is inside `call` of a mutation. Committed
/// once, when the outermost mutation call returns (RFC-0007 F.3).
struct TxnFrame {
    name: String,
    writes: Vec<FieldWrite>,
    next: Option<StoreFields>,
}

/// Host wrapper for store tasks. The task's own `set_fields` commits
/// immediately. Writes inside a called mutation stay in [`TxnFrame`] until
/// that call returns. Capability ops (not pure core helpers) become receipts.
struct TaskHost<'a> {
    sink: &'a mut TaskCommitSink,
    cause: String,
    action: Option<String>,
    inner: &'a mut dyn CapabilityHost,
    effects: &'a mut Vec<EffectReceipt>,
    effect_seq: &'a mut u64,
    txns: Vec<TxnFrame>,
    on_commit: &'a mut dyn FnMut(&StoreRevision, StoreFields),
    /// True once [`StoreSession::reload`] has bumped the task's generation.
    fenced: &'a dyn Fn() -> bool,
}

impl CapabilityHost for TaskHost<'_> {
    fn enter_call(&mut self, name: &str, kind: &MirFunctionKind) {
        if matches!(kind, MirFunctionKind::Mutation) {
            self.txns.push(TxnFrame {
                name: name.to_string(),
                writes: Vec::new(),
                next: None,
            });
        }
    }

    fn leave_call(&mut self, name: &str, failed: bool) -> Result<(), HostCallError> {
        if (self.fenced)() {
            return Err(HostCallError::Fatal("cancelled".into()));
        }
        let top_is_call = self.txns.last().is_some_and(|frame| frame.name == name);
        if !top_is_call {
            return Ok(());
        }
        let Some(frame) = self.txns.pop() else {
            return Ok(());
        };
        if failed {
            return Ok(());
        }
        if let Some(parent) = self.txns.last_mut() {
            parent.writes.extend(frame.writes);
            if frame.next.is_some() {
                parent.next = frame.next;
            }
            return Ok(());
        }
        if let Some(next) = frame.next {
            let before = self.sink.log.len();
            self.sink
                .commit(&self.cause, &next, &frame.writes)
                .map_err(HostCallError::Fatal)?;
            self.note_commit(before);
        }
        Ok(())
    }

    fn refuse_call(&mut self, module: Option<&str>, op: &str, args: &JsonValue, message: &str) {
        self.push_receipt(module, op, args, "failed", Some(message.to_string()));
    }

    fn call(&mut self, call: &CapabilityCall) -> Result<JsonValue, HostCallError> {
        if (self.fenced)() {
            return Err(HostCallError::Fatal("cancelled".into()));
        }
        let is_apply = call.capability == "core.set_fields";
        if is_apply {
            let writes = field_writes_of(call);
            let output = self.inner.call(call)?;
            let next_json = output.as_object().cloned().unwrap_or_default();
            let next = parse_fields(&next_json);
            if let Some(frame) = self.txns.last_mut() {
                // Validate now so a bad transition fails this step. The
                // revision is committed in `leave_call` if the mutation returns.
                validate_writes(&self.sink.schema, &self.cause, &writes)
                    .map_err(HostCallError::Fatal)?;
                frame.writes.extend(writes);
                frame.next = Some(next);
            } else {
                let before = self.sink.log.len();
                self.sink
                    .commit(&self.cause, &next, &writes)
                    .map_err(HostCallError::Fatal)?;
                self.note_commit(before);
            }
            return Ok(output);
        }

        let module = call.module.as_deref();
        match self.inner.call(call) {
            Ok(output) => {
                self.push_receipt(module, &call.op, &call.args, "acknowledged", None);
                Ok(output)
            }
            Err(err) => {
                let message = match &err {
                    HostCallError::Retryable(m) | HostCallError::Fatal(m) => m.clone(),
                };
                self.push_receipt(module, &call.op, &call.args, "failed", Some(message));
                Err(err)
            }
        }
    }
}

impl TaskHost<'_> {
    /// If `commit` appended a revision, hand it to the session observer
    /// before the task continues.
    fn note_commit(&mut self, log_len_before: usize) {
        if self.sink.log.len() == log_len_before {
            return;
        }
        let Some(revision) = self.sink.last_committed.clone() else {
            return;
        };
        let fields = self.sink.fields.clone();
        (self.on_commit)(&revision, fields);
    }

    fn push_receipt(
        &mut self,
        module: Option<&str>,
        op: &str,
        args: &JsonValue,
        status: &str,
        error: Option<String>,
    ) {
        let module_name = module.unwrap_or("core");
        if !is_capability_effect(module_name, op) {
            return;
        }
        *self.effect_seq += 1;
        let mut args = args.clone();
        if let Some(obj) = args.as_object_mut() {
            obj.remove("__input");
        }
        self.effects.push(EffectReceipt {
            effect: *self.effect_seq,
            op: format!("{module_name}.{op}"),
            args,
            cause: EffectCause {
                action: self.action.clone(),
                task: self.cause.clone(),
                generation: None,
            },
            store: self.sink.store.clone(),
            revision: self.sink.revision,
            status: status.to_string(),
            error,
        });
    }
}

fn field_writes_of(call: &CapabilityCall) -> Vec<FieldWrite> {
    let mut writes = Vec::new();
    let input = call
        .args
        .get("input")
        .or_else(|| call.args.get("__input"))
        .and_then(JsonValue::as_object);
    if let Some(fields) = call.args.get("fields").and_then(JsonValue::as_object) {
        for (name, to) in fields {
            let from = input
                .and_then(|i| i.get(name))
                .cloned()
                .unwrap_or(JsonValue::Null);
            writes.push((name.clone(), from, to.clone()));
        }
    }
    writes
}

/// Lifecycle and read-only checks shared with [`TaskCommitSink::commit`], so a
/// bad write fails the step before the mutation's transaction commits.
fn validate_writes(schema: &MirStore, cause: &str, writes: &[FieldWrite]) -> Result<(), String> {
    for (name, from, to) in writes {
        let Some(field) = schema.fields.iter().find(|f| &f.name == name) else {
            continue;
        };
        match field.kind {
            MirStoreFieldKind::Const | MirStoreFieldKind::Derive => {
                return Err(format!(
                    "'{cause}' wrote read-only field '{name}'; nothing committed"
                ));
            }
            _ if field.lifecycle.is_some() => {
                check_lifecycle(field, from, to).map_err(|e| e.to_string())?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Receipts are for capability ops (network, io, secrets, state modules).
/// Pure helpers such as `core.value` and `core.echo` are not effects.
fn is_capability_effect(module: &str, op: &str) -> bool {
    match find_op_spec(module, op) {
        Some(spec) => matches!(
            spec.effect,
            SignatureEffect::Network
                | SignatureEffect::Io
                | SignatureEffect::Secrets
                | SignatureEffect::State
        ),
        None => !matches!(module, "core" | "call" | "flow" | "runtime"),
    }
}

fn encode_fields(fields: &StoreFields) -> Map<String, JsonValue> {
    fields.to_json()
}

fn parse_fields(map: &Map<String, JsonValue>) -> StoreFields {
    StoreFields::from_json(map)
}

/// The strings every evaluation of a program needs: element, role, key, prop,
/// event and action names, literal prop strings and store field names.
fn program_strings(views: &[MirView], stores: &[MirStore]) -> StringInterner {
    fn walk(node: &MirViewNode, intern: &mut StringInterner) {
        intern.intern(&node.key);
        for name in [&node.prim, &node.view, &node.role].into_iter().flatten() {
            intern.intern(name);
        }
        for (name, value) in &node.props {
            intern.intern(name);
            if let JsonValue::String(text) = value {
                intern.intern(text);
            }
        }
        for (event, binding) in &node.events {
            intern.intern(event);
            intern.intern(&binding.target);
            for name in binding.args.keys().chain(&binding.payload_params) {
                intern.intern(name);
            }
        }
        for child in node.children.iter().chain(&node.else_children) {
            walk(child, intern);
        }
    }
    let mut intern = StringInterner::default();
    intern.intern("");
    for view in views {
        intern.intern(&view.name);
        walk(&view.root, &mut intern);
    }
    for store in stores {
        for field in &store.fields {
            intern.intern(&field.name);
        }
    }
    intern
}

fn stored_fields(schema: &MirStore) -> impl Iterator<Item = &MirStoreField> {
    schema
        .fields
        .iter()
        .filter(|f| f.kind != MirStoreFieldKind::Derive)
}

fn check_lifecycle(
    field: &MirStoreField,
    old: &JsonValue,
    new: &JsonValue,
) -> Result<(), RuntimeError> {
    let Some(lifecycle) = &field.lifecycle else {
        return Ok(());
    };
    let (from, to) = (
        old.as_str().unwrap_or_default(),
        new.as_str().unwrap_or_default(),
    );
    if lifecycle.terminals.iter().any(|t| t == from) {
        return Err(session_error(format!(
            "invalid_transition: '{}' is terminal in state machine '{}'; nothing committed",
            from, lifecycle.machine
        )));
    }
    if !lifecycle
        .transitions
        .iter()
        .any(|(f, t)| f == from && t == to)
    {
        return Err(session_error(format!(
            "invalid_transition: state machine '{}' has no edge {from} -> {to} for field '{}'; nothing committed",
            lifecycle.machine, field.name
        )));
    }
    Ok(())
}

fn action_id(key: &str, event: &str, epoch: u64) -> String {
    format!("{key}#{event}@{epoch}")
}

/// Merges view-bound args with an invoke-time payload. Every name in
/// `payload_params` must appear in `payload`; unknown payload keys are rejected.
/// JSON values are checked against the target parameter's declared type.
fn merge_action_args(
    artifact: &ArtifactEnvelope,
    target: &str,
    mut args: Map<String, JsonValue>,
    payload_params: &[String],
    payload: Option<&JsonValue>,
    action_id: &str,
) -> Result<Option<JsonValue>, RuntimeError> {
    let payload_map = match payload {
        None => None,
        Some(JsonValue::Object(map)) => Some(map),
        Some(_) => {
            return Err(session_error(format!(
                "action '{action_id}': payload must be a JSON object"
            )));
        }
    };
    if let Some(map) = payload_map {
        for key in map.keys() {
            if !payload_params.iter().any(|p| p == key) {
                return Err(session_error(format!(
                    "action '{action_id}': unknown payload param '{key}'"
                )));
            }
        }
        for (key, value) in map {
            if let Some(expected) = param_type_name(artifact, target, key)
                && !json_matches_type(value, expected)
            {
                return Err(session_error(format!(
                    "action '{action_id}': payload param '{key}' expects {expected}, found {}",
                    json_type_name(value)
                )));
            }
            args.insert(key.clone(), value.clone());
        }
    }
    for name in payload_params {
        if !args.contains_key(name) {
            return Err(session_error(format!(
                "action '{action_id}' requires payload param '{name}'"
            )));
        }
    }
    if args.is_empty() {
        Ok(None)
    } else {
        Ok(Some(JsonValue::Object(args)))
    }
}

fn param_type_name<'a>(
    artifact: &'a ArtifactEnvelope,
    target: &str,
    name: &str,
) -> Option<&'a str> {
    artifact
        .payload
        .mir
        .functions
        .iter()
        .find(|f| f.name == target)
        .and_then(|f| f.params.iter().find(|p| p.name == name))
        .and_then(|p| p.type_name.as_deref())
}

fn json_matches_type(value: &JsonValue, type_name: &str) -> bool {
    let type_name = type_name.strip_suffix('!').unwrap_or(type_name);
    match type_name {
        "String" => value.is_string(),
        "Int" => value.as_i64().is_some() || value.as_u64().is_some(),
        "Float" => value.is_number(),
        "Bool" => value.is_boolean(),
        _ => true,
    }
}

fn json_type_name(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "Bool",
        JsonValue::Number(n) if n.is_i64() || n.is_u64() => "Int",
        JsonValue::Number(_) => "Float",
        JsonValue::String(_) => "String",
        JsonValue::Array(_) => "List",
        JsonValue::Object(_) => "Object",
    }
}

/// The content of the first `Text` in `ids`, depth first: a node's accessible name
/// when it has no `label`.
fn first_text_in(builder: &TreeBuilder, intern: &StringInterner, ids: &[NodeId]) -> Option<String> {
    for id in ids {
        let node = builder.node(*id);
        if node.prim.is_some_and(|prim| intern.resolve(prim) == "Text")
            && let Some(content) = node.props.get(intern, "content")
        {
            return Some(content.display(intern));
        }
        if let Some(found) = first_text_in(builder, intern, &node.children) {
            return Some(found);
        }
    }
    None
}

/// Evaluates a view prop or binding argument against the view scope,
/// including `{$state.path}` interpolation in strings.
fn eval_view_value(value: &JsonValue, scope: &Scope<'_>) -> Result<StoreValue, String> {
    let resolved = eval_view(value, &mut |path| scope.lookup_path(path));
    let resolved = interpolate(&resolved, value, scope);
    match resolved.first_error() {
        Some(message) => Err(message.to_string()),
        None => Ok(resolved),
    }
}

/// Interpolates the strings of `resolved` that were literal strings in `original`.
fn interpolate(resolved: &StoreValue, original: &JsonValue, scope: &Scope<'_>) -> StoreValue {
    match (resolved, original) {
        (StoreValue::String(template), JsonValue::String(_)) if template.contains("{$") => {
            let mut out = String::with_capacity(template.len());
            let mut rest: &str = template;
            while let Some(pos) = rest.find("{$") {
                out.push_str(&rest[..pos]);
                rest = &rest[pos + 2..];
                let end = rest.find('}').unwrap_or(rest.len());
                let path = rest[..end].strip_prefix("state.").unwrap_or(&rest[..end]);
                out.push_str(&scope.lookup_path(path).display());
                rest = rest.get(end + 1..).unwrap_or("");
            }
            out.push_str(rest);
            StoreValue::String(Arc::from(out))
        }
        (StoreValue::List(items), JsonValue::Array(originals)) => StoreValue::list(
            items
                .iter()
                .zip(originals)
                .map(|(value, original)| interpolate(value, original, scope))
                .collect(),
        ),
        (StoreValue::Record(record), JsonValue::Object(originals)) => {
            let mut fields = Vec::with_capacity(record.fields.len());
            for (name, value) in &record.fields {
                let value = match originals.get(name.as_ref()) {
                    Some(original) => interpolate(value, original, scope),
                    None => value.clone(),
                };
                fields.push((Arc::clone(name), value));
            }
            StoreValue::record(fields)
        }
        (other, _) => other.clone(),
    }
}

/// Evaluates a lowered store value (default or derive) against `fields`.
fn eval_store_value(value: &JsonValue, fields: &StoreFields) -> Result<StoreValue, String> {
    let resolved = eval_view(value, &mut |path| {
        fields.select(path).unwrap_or(StoreValue::None)
    });
    match resolved.first_error() {
        Some(message) => Err(message.to_string()),
        None => Ok(resolved),
    }
}

/// Outputs of expanding one element's children.
struct ChildSink<'a> {
    events: &'a mut Vec<BoundEvent>,
    reads: &'a mut BTreeSet<String>,
    builder: &'a mut TreeBuilder,
    out: &'a mut Vec<NodeId>,
    intern: &'a mut StringInterner,
    fuel: &'a mut FuelMeter,
}

/// A view evaluated into a builder, before action ids are attached.
struct BuiltView {
    view: String,
    store: Option<String>,
    revision: Option<u64>,
    builder: TreeBuilder,
    /// This evaluation's strings, layered over the program's.
    intern: StringInterner,
    root: NodeId,
}

/// Where a node is being evaluated: its runtime key, the scope, and the view depth.
struct Place<'a> {
    key: &'a str,
    scope: &'a Scope<'a>,
    depth: usize,
}

/// A name resolved by walking a scope chain. Object safe so a row frame can
/// borrow its parent without tying their lifetimes together.
trait ReadScope {
    fn read<'a>(&'a self, name: &str) -> Option<&'a StoreValue>;
}

/// View scope. The root borrows the store snapshot. Each `for` row borrows its
/// item and owns only `$index` (when the loop writes one). An inner name
/// shadows an outer one. Nothing here copies the list being iterated.
struct Scope<'a> {
    borrowed: [Option<(&'a str, &'a StoreValue)>; 2],
    owned: Option<(&'a str, StoreValue)>,
    parent: Option<&'a dyn ReadScope>,
    root: Option<&'a StoreFields>,
}

impl<'a> Scope<'a> {
    fn root(value: &'a StoreFields) -> Self {
        Self {
            borrowed: [None, None],
            owned: None,
            parent: None,
            root: Some(value),
        }
    }

    fn frame(
        parent: &'a dyn ReadScope,
        borrowed: [Option<(&'a str, &'a StoreValue)>; 2],
        owned: Option<(&'a str, StoreValue)>,
    ) -> Self {
        Self {
            borrowed,
            owned,
            parent: Some(parent),
            root: None,
        }
    }

    /// First segment walks the scope chain (inner binders win). The rest is a
    /// normal path, including a final `count` on a list or string. Missing
    /// paths are null.
    fn lookup_path(&self, path: &str) -> StoreValue {
        let (first, rest) = match path.split_once('.') {
            Some((first, rest)) if !first.is_empty() => (first, Some(rest)),
            None if !path.is_empty() => (path, None),
            _ => return StoreValue::None,
        };
        let Some(found) = self.read(first) else {
            return StoreValue::None;
        };
        match rest {
            Some(rest) => found.select(rest).unwrap_or(StoreValue::None),
            None => found.clone(),
        }
    }
}

impl ReadScope for Scope<'_> {
    fn read<'a>(&'a self, name: &str) -> Option<&'a StoreValue> {
        // Owned wins over borrowed, matching the old clone-and-insert order
        // (item first, then index).
        if let Some((bound, value)) = &self.owned
            && *bound == name
        {
            return Some(value);
        }
        for slot in &self.borrowed {
            if let Some((bound, value)) = slot
                && *bound == name
            {
                return Some(*value);
            }
        }
        if let Some(parent) = self.parent
            && let Some(value) = parent.read(name)
        {
            return Some(value);
        }
        self.root.and_then(|fields| fields.get(name))
    }
}

/// `{"$var": "state.posts"}` with nothing else in the object.
fn pure_var_path(value: &JsonValue) -> Option<&str> {
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    let path = map.get("$var")?.as_str()?;
    Some(path.strip_prefix("state.").unwrap_or(path))
}

/// Borrows `path` out of `scope`. A final `count` is computed, so it is not borrowed.
fn borrow_path<'a>(scope: &'a Scope<'a>, path: &str) -> Option<&'a StoreValue> {
    let (first, rest) = match path.split_once('.') {
        Some((first, rest)) => (first, Some(rest)),
        None => (path, None),
    };
    if first.is_empty() {
        return None;
    }
    let mut current = scope.read(first)?;
    if let Some(rest) = rest {
        current = current.walk(rest)?;
    }
    Some(current)
}

fn escape_key_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2F"),
            '#' => out.push_str("%23"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scope_chain_inner_name_wins_and_outer_names_remain() {
        let store = StoreFields::from_json(
            json!({
                "name": "store",
                "title": "banner",
                "posts": [1, 2]
            })
            .as_object()
            .unwrap(),
        );
        let root = Scope::root(&store);
        let group = StoreValue::from_json(&json!({"name": "g", "posts": [{"id": "a"}]}));
        let post = StoreValue::from_json(&json!({"name": "p", "title": "T"}));
        let outer = Scope::frame(
            &root,
            [Some(("group", &group)), None],
            Some(("name", StoreValue::from_json(&json!("outer-shadow")))),
        );
        let inner = Scope::frame(
            &outer,
            [Some(("post", &post)), None],
            Some(("index", StoreValue::Int(3))),
        );

        let at = |scope: &Scope<'_>, path: &str| scope.lookup_path(path).to_json();
        assert_eq!(at(&inner, "post.title"), json!("T"));
        assert_eq!(at(&inner, "post.name"), json!("p"));
        assert_eq!(at(&inner, "group.name"), json!("g"));
        assert_eq!(at(&inner, "name"), json!("outer-shadow"));
        assert_eq!(at(&inner, "title"), json!("banner"));
        assert_eq!(at(&inner, "index"), json!(3));
        assert_eq!(at(&inner, "posts.count"), json!(2));
        assert_eq!(at(&inner, "group.posts.count"), json!(1));
        assert_eq!(at(&root, "posts.count"), json!(2));
        assert_eq!(at(&inner, "missing"), JsonValue::Null);
        assert_eq!(at(&inner, "post.missing"), JsonValue::Null);
        assert_eq!(at(&inner, ""), JsonValue::Null);
        assert_eq!(at(&inner, ".post"), JsonValue::Null);
    }
}
