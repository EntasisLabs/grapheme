use std::path::PathBuf;
use std::sync::Arc;

use crate::ast::Program;
use crate::error::GraphemeError;
use crate::modules::{self, ModuleResolver};
use crate::verifier::ExecutableKindPolicyMode;
use crate::verifier::LintWarning;
use grapheme_artifact::{CapabilityPolicy, MirProgram};

use super::hir::{self, HirProgram};
use super::mir_lower;
use super::verifier;

#[derive(Debug, Clone)]
pub struct CompileOptions {
    pub capability_policy: CapabilityPolicy,
    pub executable_kind_policy_mode: ExecutableKindPolicyMode,
    /// Elements, props, prop types, events and payload params checked while
    /// lowering views. The default is the five built-in elements. A document
    /// loaded with [`crate::ElementCatalog::parse`] replaces it. The compiler
    /// does not render the elements.
    pub element_catalog: crate::ElementCatalog,
    /// Externally mounted capability module signatures checked while verifying
    /// workflow steps. Loaded from `grapheme.capability/v1` manifests or
    /// `{ "modules": [ ... ] }` documents via [`crate::CapabilityCatalog::parse`].
    pub capability_catalog: crate::CapabilityCatalog,
    /// Declarative syntax extensions (`grapheme-syntax/1`) compiled from `syntax.gr`
    /// or mounted capability manifests (RFC-0021).
    pub syntax_catalog: crate::SyntaxCatalog,
    /// Optional path of the entry `.gr` source file, used to resolve relative
    /// (`./`, `../`) and project-root (`@/`) imports when compiling from disk.
    pub source_path: Option<PathBuf>,
    /// Optional pluggable resolver for `.gr` file imports (overrides disk lookup
    /// for WASM/virtual workspaces, LSP unsaved overlays, and tests).
    pub module_resolver: Option<Arc<dyn ModuleResolver>>,
    /// Optional pure compile-time verifier for `syntax ... { verify with <fn> }`
    /// declarations (`grapheme-ext-verify/1`, RFC-0021 Phase 4).
    pub extension_verifier: Option<Arc<dyn crate::ExtensionVerifier>>,
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self {
            capability_policy: CapabilityPolicy::default(),
            executable_kind_policy_mode: ExecutableKindPolicyMode::Compatibility,
            element_catalog: crate::ElementCatalog::builtin(),
            capability_catalog: crate::CapabilityCatalog::empty(),
            syntax_catalog: crate::SyntaxCatalog::empty(),
            source_path: None,
            module_resolver: None,
            extension_verifier: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompilationArtifact {
    pub ast: Program,
    pub hir: HirProgram,
    pub mir: MirProgram,
    pub lint_warnings: Vec<LintWarning>,
}

pub fn compile_program(
    ast: Program,
    options: CompileOptions,
) -> Result<CompilationArtifact, GraphemeError> {
    let mut ast = modules::link_program(ast, &options)?;
    crate::pipe_desugar::desugar_program(&mut ast)?;
    let mut hir = hir::lower_from_ast_with_catalog(&ast, &options.element_catalog)?;
    let mut contracts = crate::contracts::lower_and_validate(&mut ast, &mut hir)?;
    let had_generics = crate::generics::check_and_monomorphize(&mut ast, &mut hir, &mut contracts)?;
    hir.extensions = crate::extensions::lower_and_verify(&ast, &hir, &options.syntax_catalog)?;
    let ext_warnings = crate::extensions::run_extension_verifiers(
        &hir.extensions,
        &hir,
        &options.syntax_catalog,
        options.extension_verifier.as_deref(),
    )?;
    if (had_generics || contracts.active) && hir.executable_defs.is_empty() {
        let extensions = hir.extensions.clone();
        return Ok(CompilationArtifact {
            ast,
            hir,
            mir: MirProgram {
                functions: Vec::new(),
                capabilities: Vec::new(),
                stores: Vec::new(),
                views: Vec::new(),
                ui_glyphs: Vec::new(),
                errors: Vec::new(),
                consts: Vec::new(),
                themes: Vec::new(),
                named_styles: Vec::new(),
                databases: Vec::new(),
                extensions,
            },
            lint_warnings: ext_warnings,
        });
    }
    let mut lint_warnings = verifier::verify_hir_with_lints_mode_catalogs(
        &hir,
        options.executable_kind_policy_mode,
        &options.element_catalog,
        &options.capability_catalog,
    )?;
    lint_warnings.extend(ext_warnings);

    let mir = mir_lower::lower_from_hir(&hir);
    verifier::verify_mir(&mir, &options.capability_policy)?;

    let artifact = CompilationArtifact {
        ast,
        hir,
        mir,
        lint_warnings,
    };
    crate::contracts::verify_contract_proofs(&artifact, &contracts)?;

    Ok(artifact)
}
