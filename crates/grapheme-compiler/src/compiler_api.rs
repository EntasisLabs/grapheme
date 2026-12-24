use grapheme_artifact::artifact::ArtifactError;
#[cfg(feature = "stage-b")]
use grapheme_artifact::build_stage_b_container_from_aot;
use grapheme_artifact::{
    AotEnvelope, ArtifactEnvelope, build_aot_from_artifact, build_artifact_from_mir,
};

use crate::ast::{Definition, Program};
use crate::error::CompilerError;
use crate::parser;
use crate::pipeline::{self, CompilationArtifact, CompileOptions};

/// High-level compile options for source-based compiler APIs.
#[derive(Debug, Clone, Default)]
pub struct CompilerOptions {
    /// Lowering/verifier compile options.
    pub compile_options: CompileOptions,
    /// Optional explicit artifact entrypoint override.
    pub entrypoint: Option<String>,
}

/// Source compilation result containing the lowered artifact.
#[derive(Debug, Clone)]
pub struct CompiledScript {
    /// Full compilation pipeline outputs (AST/HIR/MIR + lints).
    pub compilation: CompilationArtifact,
    /// Emitted artifact envelope.
    pub artifact: ArtifactEnvelope,
}

/// Source compilation result including AOT output.
#[derive(Debug, Clone)]
pub struct CompiledAotScript {
    /// Full compilation pipeline outputs (AST/HIR/MIR + lints).
    pub compilation: CompilationArtifact,
    /// Emitted artifact envelope.
    pub artifact: ArtifactEnvelope,
    /// Emitted AOT envelope.
    pub aot: AotEnvelope,
}

/// Stateless compiler facade for source compilation APIs.
pub struct Compiler;

impl Compiler {
    /// Compile source into a `CompiledScript`.
    pub fn compile_source(
        source: &str,
        options: CompilerOptions,
    ) -> Result<CompiledScript, CompilerError> {
        let ast = parser::parse(source)?;
        let implicit_entrypoint = glyph_entrypoint(&ast, options.entrypoint.is_some())?;
        let compilation = pipeline::compile_program(ast, options.compile_options)?;
        let explicit_entrypoint = options.entrypoint.clone();
        let artifact_entrypoint = explicit_entrypoint
            .as_deref()
            .or(implicit_entrypoint.as_deref());
        let artifact = build_artifact_from_mir(&compilation.mir, artifact_entrypoint)
            .map_err(map_artifact_error)?;

        Ok(CompiledScript {
            compilation,
            artifact,
        })
    }

    /// Compile a `.gr` file from disk, resolving relative (`./`, `../`) and
    /// project-root (`@/`) imports automatically.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub fn compile_file(
        path: &std::path::Path,
        mut options: CompilerOptions,
    ) -> Result<CompiledScript, CompilerError> {
        let source = std::fs::read_to_string(path).map_err(|err| {
            CompilerError::parse_error(format!("failed to read '{}': {err}", path.display()))
        })?;
        if options.compile_options.source_path.is_none() {
            options.compile_options.source_path = Some(path.to_path_buf());
        }
        Self::compile_source(&source, options)
    }

    /// Compile a `.gr` file from disk into Stage A AOT.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub fn compile_file_to_aot(
        path: &std::path::Path,
        mut options: CompilerOptions,
    ) -> Result<CompiledAotScript, CompilerError> {
        let source = std::fs::read_to_string(path).map_err(|err| {
            CompilerError::parse_error(format!("failed to read '{}': {err}", path.display()))
        })?;
        if options.compile_options.source_path.is_none() {
            options.compile_options.source_path = Some(path.to_path_buf());
        }
        Self::compile_source_to_aot(&source, options)
    }

    /// Compile source into Stage A AOT.
    pub fn compile_source_to_aot(
        source: &str,
        options: CompilerOptions,
    ) -> Result<CompiledAotScript, CompilerError> {
        let compiled = Self::compile_source(source, options)?;
        let aot = build_aot_from_artifact(&compiled.artifact).map_err(map_artifact_error)?;

        Ok(CompiledAotScript {
            compilation: compiled.compilation,
            artifact: compiled.artifact,
            aot,
        })
    }

    /// Compile source into Stage B AOT with provided workflow bytes/import contract.
    #[cfg(feature = "stage-b")]
    pub fn compile_source_to_aot_stage_b(
        source: &str,
        options: CompilerOptions,
        workflow_wasm: &[u8],
        allowed_imports: &[String],
    ) -> Result<CompiledAotScript, CompilerError> {
        let stage_a = Self::compile_source_to_aot(source, options)?;
        let stage_b =
            build_stage_b_container_from_aot(&stage_a.aot, workflow_wasm, allowed_imports)
                .map_err(map_artifact_error)?;

        Ok(CompiledAotScript {
            compilation: stage_a.compilation,
            artifact: stage_a.artifact,
            aot: stage_b,
        })
    }

    /// Compile source into Stage B AOT using the default workflow-container artifact.
    #[cfg(feature = "stage-b")]
    pub fn compile_source_to_aot_stage_b_default(
        source: &str,
        options: CompilerOptions,
    ) -> Result<CompiledAotScript, CompilerError> {
        let wasm = grapheme_aot_container::default_workflow_wasm();
        let imports = grapheme_aot_container::default_allowed_imports();
        Self::compile_source_to_aot_stage_b(source, options, &wasm, &imports)
    }
}

fn glyph_entrypoint(
    ast: &Program,
    has_explicit_entrypoint: bool,
) -> Result<Option<String>, CompilerError> {
    let all_glyphs = ast
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Glyph(g) => Some(g),
            _ => None,
        })
        .collect::<Vec<_>>();

    // Only workflow glyphs (`glyph Name { … }`) are artifact entrypoints.
    // Several UI glyphs (`glyph Name on Store { … }`) may share a file; the
    // CLI picks one with `--glyph`.
    let workflow_glyphs = all_glyphs
        .iter()
        .filter(|g| g.store.is_none())
        .collect::<Vec<_>>();
    if workflow_glyphs.len() > 1 {
        return Err(CompilerError::type_error(format!(
            "only one workflow glyph is allowed per file, found: {}",
            workflow_glyphs
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let workflow = workflow_glyphs.first().map(|g| g.name.clone());

    if !has_explicit_entrypoint && workflow.is_none() {
        let executable_roots = ast
            .definitions
            .iter()
            .filter_map(|def| match def {
                Definition::Query(q)
                    if q.data_query.is_none()
                        && !crate::stores::is_store_bound(ast, q.signature.as_ref())
                        && !crate::databases::is_database_bound(ast, q.signature.as_ref()) =>
                {
                    Some((format!("query {}", q.name), q.name.clone()))
                }
                Definition::Mutation(m)
                    if m.data_mutation.is_none()
                        && !crate::stores::is_store_bound(ast, m.signature.as_ref())
                        && !crate::databases::is_database_bound(ast, m.signature.as_ref()) =>
                {
                    Some((format!("mutation {}", m.name), m.name.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        if executable_roots.len() > 1 {
            return Err(CompilerError::type_error(format!(
                "ambiguous entrypoint: file has multiple query/mutation roots ({}) and no glyph; add `glyph <Name> {{ ... }}` or pass an explicit entrypoint",
                executable_roots
                    .iter()
                    .map(|(label, _)| label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }

        if executable_roots.len() == 1 {
            return Ok(Some(executable_roots[0].1.clone()));
        }
    }

    Ok(workflow)
}

fn map_artifact_error(err: ArtifactError) -> CompilerError {
    CompilerError::ArtifactEmitError(err.to_string())
}
