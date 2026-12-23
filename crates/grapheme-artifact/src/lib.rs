//! Artifact and AOT contract types for Grapheme.
//!
//! This crate defines the serialized envelopes shared between compiler and runtime:
//! MIR artifacts, Stage A/Stage B AOT envelopes, and execution result summaries.

pub mod artifact;
pub mod capability;
pub mod expr;
pub mod mir;

pub use artifact::{
    AotCompatibilityMetadata, AotEnvelope, AotPayload, AotStage, AotWorkflowWasmContainer,
    ArtifactEnvelope, ArtifactError, ArtifactPayload, ExecutionOutcome, ExecutionResult,
    TraceSummary, build_aot_from_artifact, build_artifact_from_mir,
    build_stage_b_container_from_aot, validate_aot_host_interface_boundary,
};
pub use capability::{Capability, CapabilityPolicy};
pub use mir::{
    MirBlock, MirCompareOp, MirConst, MirErrorDef, MirErrorField, MirFunction, MirFunctionKind,
    MirInst, MirIntentConfig, MirLifecycle, MirLoopConfig, MirLoopMergeMode, MirLoopUntil,
    MirMatchCase, MirMatchTarget, MirNamedStyle, MirOwnershipMode, MirParam, MirProgram,
    MirRetryConfig, MirSpan, MirStore, MirStoreField, MirStoreFieldKind, MirTerminator, MirTheme,
    MirThemeToken, MirTimeoutConfig, MirUiGlyph, MirView, MirViewBinding, MirViewFor, MirViewNode,
    MirViewParam, VIEW_IR_COMPILER_VERSION, VIEW_IR_VERSION, view_ir_document,
};
