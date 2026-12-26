//! Artifact and AOT contract types for Grapheme.
//!
//! This crate defines the serialized envelopes shared between compiler and runtime:
//! MIR artifacts, Stage A/Stage B AOT envelopes, and execution result summaries.

pub mod artifact;
pub mod capability;
pub mod data_driver;
pub mod data_exec;
pub mod expr;
pub mod mir;

pub use artifact::{
    AotCompatibilityMetadata, AotEnvelope, AotPayload, AotStage, AotWorkflowWasmContainer,
    ArtifactEnvelope, ArtifactError, ArtifactPayload, ExecutionOutcome, ExecutionResult,
    TraceSummary, build_aot_from_artifact, build_artifact_from_mir,
    build_stage_b_container_from_aot, validate_aot_host_interface_boundary,
};
pub use capability::{Capability, CapabilityPolicy};
pub use data_driver::DataPlanExecutor;
pub use data_exec::{MemoryDataStore, params_from_locals};
pub use mir::{
    DATA_IR_VERSION, EXT_IR_VERSION, MirBlock, MirCallValue, MirColumn, MirCompareOp, MirConst,
    MirDataExpr, MirDatabase, MirErrorDef, MirErrorField, MirExtension, MirExtensionItem,
    MirExtensionMapEntry, MirExtensionSlotValue, MirExtensionTarget, MirFunction, MirFunctionKind,
    MirInst, MirIntentConfig, MirJoin, MirJoinKind, MirLifecycle, MirLoopConfig, MirLoopMergeMode,
    MirLoopUntil, MirMatchCase, MirMatchTarget, MirMutationKind, MirMutationPlan, MirNamedStyle,
    MirOrderBy, MirOwnershipMode, MirParam, MirProgram, MirQueryPlan, MirRelation,
    MirResolvedOperation, MirResolvedParam, MirResolvedSymbol, MirRetryConfig, MirReturning,
    MirSelect, MirSortDir, MirSpan, MirStore, MirStoreField, MirStoreFieldKind, MirTable,
    MirTerminator, MirTheme, MirThemeToken, MirTimeoutConfig, MirUiGlyph, MirView, MirViewBinding,
    MirViewFor, MirViewNode, MirViewParam, VIEW_IR_COMPILER_VERSION, VIEW_IR_VERSION,
    data_ir_document, ext_ir_document, view_ir_document,
};
