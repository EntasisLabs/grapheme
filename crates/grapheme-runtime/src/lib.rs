//! Grapheme runtime engine and policy-governed capability execution.
//!
//! This crate executes verified artifact/AOT envelopes against a capability host,
//! enforces runtime policy, and tracks module lifecycle events.

#[cfg(not(target_arch = "wasm32"))]
pub mod api_router;
pub mod capability_mount;
pub mod cow;
pub mod data;
pub mod error;
pub mod eval_tree;
pub mod fuel;
pub mod host;
#[cfg(not(target_arch = "wasm32"))]
pub mod host_primitives;
pub mod module_discovery;
pub mod module_hotload;
pub mod module_manager;
pub mod module_manifest;
pub mod module_registry;
pub mod policy;
pub mod runtime;
#[cfg(feature = "stage-b")]
pub mod stage_b;
pub mod state;
mod stmt_exec;
mod store_exec;
pub mod store_session;
mod store_value;
#[cfg(feature = "wasix-runtime")]
pub mod wasix_backend;

pub use capability_mount::{
    CAPABILITY_MOUNT_SCHEMA, CapabilityArgDecl, CapabilityCliSpec, CapabilityCompilerSpec,
    CapabilityGrantsSpec, CapabilityModuleDecl, CapabilityMountError, CapabilityMountManifest,
    CapabilityOpDecl, CapabilityRuntimeKind, CapabilityRuntimeSpec, CapabilityTemplateDecl,
    LoadedCapabilityMount, check_grapheme_version_compat, check_required_grants,
    discover_installed_capabilities, load_capability_manifest, resolve_capability_manifest_path,
    resolve_capability_manifest_path_versioned,
};
pub use cow::{
    BytesSlice, CowBytes, CowList, CowMetrics, CowMutationKind, CowRecord, CowString, CowValue,
    SizedIntKind, StrSlice, record_drop, record_move, reset_cow_metrics, snapshot_cow_metrics,
};
pub use data::{
    DataDriver, DataSession, InMemoryDataDriver, SharedDataDriver, capability_mutation_payload,
    capability_query_payload, mutation_capabilities, mutation_capability, query_capabilities,
    query_capability,
};
pub use error::RuntimeError;
pub use eval_tree::{
    Color, EvalNode, EvalTree, EventBinding, FieldSet, FluidBorder, FluidEdges, FluidLength,
    FluidMargin, FluidMarginEdge, FluidPadding, Interned, LengthUnit, NodeId, PropMap, PropValue,
    Rgba, StringInterner, StyleEdges, StyleFluid, StyleNumber, StylePadding, StyleSize, StyleSlots,
    StyleWeight,
};
pub use fuel::{FuelBudget, FuelExhausted, FuelSpan, FuelStop};
pub use grapheme_artifact::MemoryDataStore;
pub use host::{
    CapabilityCall, CapabilityHost, HostCallError, MockRule, MockingCapabilityHost, RecordedCall,
};
#[cfg(not(target_arch = "wasm32"))]
pub use host_primitives::{
    HttpRequest, HttpResponse, HttpServeConfig, base64_decode, base64_encode, fs_list_dir,
    fs_read_base64, fs_read_file, fs_stat, fs_write_base64, fs_write_file,
    host_primitive_capability_catalog_json, host_primitive_module_manifests, net_http_serve,
};
pub use module_discovery::{
    DiscoveredWasmModule, MANIFEST_SCHEMA, WasmDiscoveryReport, WasmModuleManifest,
    discover_wasm_modules, discovered_module_to_load_request,
};
pub use module_hotload::{
    HOTLOAD_SCHEMA, HotloadError, HotloadStore, apply_hotload_store, default_hotload_store_path,
    export_hotload, hotload_status_payload, import_hotload, load_hotload_store, save_hotload_store,
    sync_registry_from_manager,
};
pub use module_manager::{
    ActivationResult, CompatibilityMode, LoadModuleRequest, ModuleGeneration, ModuleLifecycleEvent,
    ModuleLifecycleEventKind, ModuleLifecycleState, ModuleLoadError, ModuleManager,
};
pub use module_manifest::{
    EffectKind, ExportedOp, ModuleAbi, ModuleManifest, ResourceLimits, core_v1_manifests,
};
pub use module_registry::{ModuleBinding, ModuleRegistry, ResolvedModuleCall};
pub use policy::PolicyGuard;
pub use runtime::{RuntimeEngine, RuntimeOptions};
pub use state::{AgentState, TracePolicy, TraceProjection};
pub use store_session::{
    AppSnapshot, CommitObserver, EffectCause, EffectReceipt, REVISION_LOG_LIMIT, ReloadDiagnostic,
    ReloadOutcome, RevisionCause, StoreCheckpoint, StoreCommit, StoreRevision, StoreSession,
    ViewAction, ViewSnapshot, task_failure_effects,
};
#[cfg(not(target_arch = "wasm32"))]
pub use api_router::{
    ApiAccessLevel, ApiAuthResolver, ApiBindSource, ApiCorsConfig, ApiPathSegment, ApiPrincipal,
    ApiRoute, ApiRouter, BearerHeaderAuth, McpCatalogProjection, McpEntry,
};
#[cfg(feature = "wasix-runtime")]
pub use wasix_backend::{VerifierSandboxLimits, WasixBackend};
