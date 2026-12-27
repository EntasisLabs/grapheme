//! Multi-file module resolution and hygienic AST linking.
//!
//! Resolves local (`./...`, `../...`, `*.gr`), project-root (`@/...`), and
//! reserved stdlib (`std::...`) imports into a single verified `ast::Program`,
//! supporting:
//! - Namespace imports (`import loki from "./lib/loki.gr"`): call executables
//!   via `loki.QueryLogs(...)` or `call loki::QueryLogs(...)`, reference types,
//!   views, styles, themes, consts, and stores via `loki::Name` (or `loki.Theme.tok`).
//! - Named imports (`import { Nav, SiteTheme, Card, QueryLogs as Fetch } from "@/shared/site.gr"`):
//!   bind exported items directly into the importing file's scope.
//! - Type-only imports (`import types Domain from "./domain.gr"`): when a
//!   resolver or source path is configured, loads `./domain.gr` and type-checks
//!   `Domain::TypeName` against its actual structs, enums, errors, and state machines.
//! - Diamond deduplication, cycle detection, and hygienic mangling so modules
//!   never collide while shared stores/types/themes stay unified across files.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::path::{Component, PathBuf};
use std::sync::Arc;

use crate::ast::{
    CallStep, Cond, Definition, Directive, ExecutableSignature, FieldCall, ForBinding, ForIterable,
    ImportDecl, ImportKind, IteratorDef, MatchArm, MatchPattern, MutationDef, NamedStyleDef,
    Pipeline, PipelineStep, Program, ProofClause, ProofDef, ProofExpr, QueryDef, SExpr,
    SelectedField, SelectionSet, StateMachineDef, Stmt, StoreDef, StructDef, StructInitStep,
    SubscriptionDef, TagDef, TaskDef, TestDef, TestExpr, TestForallBinding, TestForallDomain,
    TestMockOutcome, TestRunCall, TestStmt, TypeRef, UsingBinding, UsingDecl, UsingStep, Value,
    ValueExpr, VariableDef, ViewDef, ViewElement, ViewEvent, ViewParam, ViewStyle, ViewStyleBelow,
    ViewStyleItem, ViewStyleState,
};
use crate::error::GraphemeError;
use crate::parser;
use crate::pipeline::CompileOptions;
use crate::stdlib::{is_stdlib_import_path, resolve_stdlib_module};

/// A resolved `.gr` module returned by [`ModuleResolver`].
#[derive(Debug, Clone)]
pub struct ResolvedModule {
    /// Stable canonical identifier (e.g. canonical path) used for cycle
    /// detection and diamond deduplication.
    pub canonical_id: String,
    /// Raw Grapheme source text of the resolved module.
    pub source: String,
}

/// Pluggable loader for resolving `.gr` file imports across disk, in-memory
/// virtual workspaces (WASM / tests), and editor overlays (LSP).
pub trait ModuleResolver: Send + Sync + fmt::Debug {
    fn resolve(
        &self,
        specifier: &str,
        from_module: Option<&str>,
    ) -> Result<ResolvedModule, GraphemeError>;
}

/// Returns true if an import path targets a `.gr` source file or an embedded
/// stdlib module (rather than a runtime capability namespace such as
/// `"grapheme/http"`).
pub fn is_file_import_path(path: &str) -> bool {
    is_stdlib_import_path(path)
        || path.starts_with("./")
        || path.starts_with("../")
        || path.starts_with("@/")
        || path.ends_with(".gr")
}

const FILE_IMPORT_PATH_HINT: &str = "'./', '../', '@/', '*.gr', or reserved stdlib prefix 'std::'";

/// Walk up from `start` to locate the nearest directory containing `grapheme.toml`.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut cur = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start.to_path_buf()
    };
    loop {
        if cur.join("grapheme.toml").is_file() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Filesystem-backed [`ModuleResolver`] for CLI, `grapheme serve`, SDK, and LSP.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[derive(Debug, Clone)]
pub struct FsModuleResolver {
    base_dir: PathBuf,
    project_root: Option<PathBuf>,
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl FsModuleResolver {
    pub fn for_file(entry_file: &Path) -> Self {
        let abs = if entry_file.is_absolute() {
            entry_file.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(entry_file)
        };
        let base_dir = abs
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let project_root = find_project_root(&base_dir);
        Self {
            base_dir,
            project_root,
        }
    }

    pub fn new(base_dir: PathBuf, project_root: Option<PathBuf>) -> Self {
        Self {
            base_dir,
            project_root,
        }
    }

    fn resolve_path(
        &self,
        specifier: &str,
        from_module: Option<&str>,
    ) -> Result<PathBuf, GraphemeError> {
        let base_path = if let Some(rest) = specifier.strip_prefix("@/") {
            let root = self.project_root.as_ref().ok_or_else(|| {
                GraphemeError::type_error(format!(
                    "cannot resolve project-root import '{specifier}': no grapheme.toml project root found"
                ))
            })?;
            root.join(rest)
        } else {
            let parent = from_module
                .and_then(|m| Path::new(m).parent().map(Path::to_path_buf))
                .unwrap_or_else(|| self.base_dir.clone());
            parent.join(specifier)
        };

        let candidates = candidate_fs_paths(&base_path);
        for candidate in &candidates {
            if candidate.is_file() {
                return Ok(canonicalize_or_normalize(candidate));
            }
        }

        Err(GraphemeError::type_error(format!(
            "cannot resolve import '{specifier}' (tried: {})",
            candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl ModuleResolver for FsModuleResolver {
    fn resolve(
        &self,
        specifier: &str,
        from_module: Option<&str>,
    ) -> Result<ResolvedModule, GraphemeError> {
        if is_stdlib_import_path(specifier) {
            return resolve_stdlib_module(specifier);
        }
        let resolved_path = self.resolve_path(specifier, from_module)?;
        let source = std::fs::read_to_string(&resolved_path).map_err(|err| {
            GraphemeError::type_error(format!(
                "failed to read imported module '{}' ('{}'): {err}",
                specifier,
                resolved_path.display()
            ))
        })?;
        Ok(ResolvedModule {
            canonical_id: resolved_path.to_string_lossy().replace('\\', "/"),
            source,
        })
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn candidate_fs_paths(base: &Path) -> Vec<PathBuf> {
    if base.extension().and_then(|e| e.to_str()) == Some("gr") {
        vec![base.to_path_buf()]
    } else {
        let mut with_ext = base.as_os_str().to_os_string();
        with_ext.push(".gr");
        vec![
            PathBuf::from(with_ext),
            base.join("mod.gr"),
            base.to_path_buf(),
        ]
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// In-memory virtual filesystem [`ModuleResolver`] (works on native and WASM).
#[derive(Debug, Clone, Default)]
pub struct MemoryModuleResolver {
    files: HashMap<String, String>,
    project_root: String,
}

impl MemoryModuleResolver {
    pub fn new() -> Self {
        Self {
            files: HashMap::new(),
            project_root: "/".to_string(),
        }
    }

    pub fn with_project_root(mut self, root: impl Into<String>) -> Self {
        self.project_root = normalize_virtual_path(&root.into());
        self
    }

    pub fn with_file(mut self, path: impl Into<String>, source: impl Into<String>) -> Self {
        self.insert(path, source);
        self
    }

    pub fn insert(&mut self, path: impl Into<String>, source: impl Into<String>) {
        self.files
            .insert(normalize_virtual_path(&path.into()), source.into());
    }
}

impl ModuleResolver for MemoryModuleResolver {
    fn resolve(
        &self,
        specifier: &str,
        from_module: Option<&str>,
    ) -> Result<ResolvedModule, GraphemeError> {
        if is_stdlib_import_path(specifier) {
            return resolve_stdlib_module(specifier);
        }
        let base = if let Some(rest) = specifier.strip_prefix("@/") {
            join_virtual_path(&self.project_root, rest)
        } else {
            let parent = from_module
                .map(virtual_parent)
                .unwrap_or_else(|| self.project_root.clone());
            join_virtual_path(&parent, specifier)
        };

        let candidates = candidate_virtual_paths(&base);
        for cand in &candidates {
            if let Some(source) = self.files.get(cand) {
                return Ok(ResolvedModule {
                    canonical_id: cand.clone(),
                    source: source.clone(),
                });
            }
        }

        Err(GraphemeError::type_error(format!(
            "cannot resolve import '{specifier}' (tried: {})",
            candidates.join(", ")
        )))
    }
}

/// Layered [`ModuleResolver`] that checks `primary` (e.g. unsaved LSP buffers)
/// before falling back to `fallback` (e.g. disk).
#[derive(Debug)]
pub struct OverlayModuleResolver {
    primary: Arc<dyn ModuleResolver>,
    fallback: Arc<dyn ModuleResolver>,
}

impl OverlayModuleResolver {
    pub fn new(primary: Arc<dyn ModuleResolver>, fallback: Arc<dyn ModuleResolver>) -> Self {
        Self { primary, fallback }
    }
}

impl ModuleResolver for OverlayModuleResolver {
    fn resolve(
        &self,
        specifier: &str,
        from_module: Option<&str>,
    ) -> Result<ResolvedModule, GraphemeError> {
        if is_stdlib_import_path(specifier) {
            return resolve_stdlib_module(specifier);
        }
        self.primary
            .resolve(specifier, from_module)
            .or_else(|_| self.fallback.resolve(specifier, from_module))
    }
}

/// Resolver that always serves embedded `std::` modules first, then delegates
/// other file imports to an optional inner resolver. User files cannot shadow
/// the reserved prefix.
#[derive(Debug, Clone)]
pub struct StdlibFirstResolver {
    inner: Option<Arc<dyn ModuleResolver>>,
}

impl StdlibFirstResolver {
    pub fn new(inner: Option<Arc<dyn ModuleResolver>>) -> Self {
        Self { inner }
    }
}

impl ModuleResolver for StdlibFirstResolver {
    fn resolve(
        &self,
        specifier: &str,
        from_module: Option<&str>,
    ) -> Result<ResolvedModule, GraphemeError> {
        if is_stdlib_import_path(specifier) {
            return resolve_stdlib_module(specifier);
        }
        match &self.inner {
            Some(inner) => inner.resolve(specifier, from_module),
            None => Err(GraphemeError::type_error(format!(
                "cannot resolve file import '{specifier}' without a source path or module resolver"
            ))),
        }
    }
}

fn normalize_virtual_path(raw: &str) -> String {
    let cleaned = raw.replace('\\', "/");
    let absolute = cleaned.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in cleaned.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if absolute {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn virtual_parent(path: &str) -> String {
    let norm = normalize_virtual_path(path);
    match norm.rsplit_once('/') {
        Some(("", _)) | None => "/".to_string(),
        Some((parent, _)) => parent.to_string(),
    }
}

fn join_virtual_path(parent: &str, rel: &str) -> String {
    if rel.starts_with('/') {
        normalize_virtual_path(rel)
    } else if parent == "/" {
        normalize_virtual_path(&format!("/{rel}"))
    } else {
        normalize_virtual_path(&format!("{parent}/{rel}"))
    }
}

fn candidate_virtual_paths(base: &str) -> Vec<String> {
    if base.ends_with(".gr") {
        vec![base.to_string()]
    } else {
        vec![
            format!("{base}.gr"),
            format!("{base}/mod.gr"),
            base.to_string(),
        ]
    }
}

// ── Export Classification & Mangling ──────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymbolKind {
    Executable,
    Fragment,
    Type,
    Store,
    Const,
    Theme,
    Style,
    View,
    Tag,
    UiGlyph,
}

#[derive(Debug, Clone)]
struct ExportEntry {
    canonical_name: String,
    kind: SymbolKind,
}

#[derive(Debug, Clone)]
struct LoadedModule {
    canonical_id: String,
    prefix: String,
    program: Program,
    /// Map of original exported name -> ExportEntry (canonical mangled name + kind).
    exports: HashMap<String, ExportEntry>,
    /// File imports resolved for this module.
    resolved_imports: Vec<ResolvedImportEdge>,
}

#[derive(Debug, Clone)]
enum ResolvedImportEdge {
    Namespace {
        alias: String,
        target_id: String,
        types_only: bool,
    },
    Named {
        target_id: String,
        items: Vec<(String, String)>, // (original_name, local_binding)
    },
}

fn effective_resolver(options: &CompileOptions) -> Option<Arc<dyn ModuleResolver>> {
    let inner = if let Some(resolver) = &options.module_resolver {
        Some(Arc::clone(resolver))
    } else {
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            options
                .source_path
                .as_ref()
                .map(|path| Arc::new(FsModuleResolver::for_file(path)) as Arc<dyn ModuleResolver>)
        }
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        {
            None
        }
    };
    // Always wrap so `std::` resolves from the embedded library even when the
    // caller supplied a custom resolver or no filesystem path (Wasm / `compile`).
    Some(Arc::new(StdlibFirstResolver::new(inner)))
}

/// Resolve all local/project `.gr` imports in `root` and link them into one
/// self-contained `Program` with hygienic symbol names.
///
/// If `root` has no local file imports, returns `root` unchanged.
pub fn link_program(root: Program, options: &CompileOptions) -> Result<Program, GraphemeError> {
    let has_file_imports = root.imports.iter().any(|i| is_file_import_path(&i.path));
    if !has_file_imports {
        // Still reject invalid `import { ... } from "grapheme/..."` (named imports
        // only target `.gr` files).
        if let Some(bad) = root
            .imports
            .iter()
            .find(|i| matches!(i.kind, ImportKind::Named))
        {
            return Err(GraphemeError::type_error(format!(
                "named import from '{}' requires a local or project file path ({FILE_IMPORT_PATH_HINT})",
                bad.path
            )));
        }
        return Ok(root);
    }

    let resolver = effective_resolver(options).expect("stdlib-first resolver is always available");
    let has_non_stdlib_file_imports = root
        .imports
        .iter()
        .any(|i| is_file_import_path(&i.path) && !is_stdlib_import_path(&i.path));
    let has_inner_resolver = options.module_resolver.is_some() || {
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            options.source_path.is_some()
        }
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        {
            false
        }
    };
    if has_non_stdlib_file_imports && !has_inner_resolver {
        // Preserve legacy string-only `import types Alias from "./domain.gr"` tests
        // when no filesystem or virtual resolver was supplied.
        let all_legacy_types = root
            .imports
            .iter()
            .filter(|i| is_file_import_path(&i.path) && !is_stdlib_import_path(&i.path))
            .all(|i| matches!(i.kind, ImportKind::Types));
        if all_legacy_types && !root.imports.iter().any(|i| is_stdlib_import_path(&i.path)) {
            return Ok(root);
        }
        let first = root
            .imports
            .iter()
            .find(|i| {
                is_file_import_path(&i.path)
                    && !is_stdlib_import_path(&i.path)
                    && !matches!(i.kind, ImportKind::Types)
            })
            .or_else(|| {
                root.imports
                    .iter()
                    .find(|i| is_file_import_path(&i.path) && !is_stdlib_import_path(&i.path))
            })
            .unwrap();
        return Err(GraphemeError::type_error(format!(
            "cannot resolve file import '{}' without a source path or module resolver",
            first.path
        )));
    }

    let root_id = options
        .source_path
        .as_ref()
        .map(|p| p.to_string_lossy().replace('\\', "/"));

    let mut loader = ModuleLoader {
        resolver,
        loaded: HashMap::new(),
        topo_order: Vec::new(),
        active_stack: Vec::new(),
        next_index: 0,
    };

    let root_label = root_id.clone().unwrap_or_else(|| "<root>".to_string());
    loader.active_stack.push(root_label);
    let root_edges = loader.load_imports_for(&root.imports, root_id.as_deref())?;
    loader.active_stack.pop();

    // Collect explicitly imported UI glyph canonical names so library UI glyphs
    // aren't implicitly injected into the root page unless named.
    let mut explicitly_named_glyphs: HashSet<String> = HashSet::new();
    for edge in &root_edges {
        if let ResolvedImportEdge::Named { target_id, items } = edge
            && let Some(target) = loader.loaded.get(target_id)
        {
            for (orig, _) in items {
                if let Some(entry) = target.exports.get(orig)
                    && entry.kind == SymbolKind::UiGlyph
                {
                    explicitly_named_glyphs.insert(entry.canonical_name.clone());
                }
            }
        }
    }

    // Track which themes are explicitly referenced (or used by views/styles)
    // while keeping all exported definitions from imported modules linked.
    let mut linked_imports: Vec<ImportDecl> = Vec::new();
    let mut seen_cap_imports: HashSet<(String, String)> = HashSet::new();
    let mut push_cap_import = |imp: &ImportDecl| {
        if is_file_import_path(&imp.path) {
            return;
        }
        let key = (imp.alias.clone(), imp.path.clone());
        if seen_cap_imports.insert(key) {
            linked_imports.push(imp.clone());
        }
    };

    let mut linked_definitions: Vec<Definition> = Vec::new();

    // Emit imported modules in topological order (dependencies first).
    let topo = loader.topo_order.clone();
    for mod_id in &topo {
        let module = loader.loaded.get(mod_id).unwrap();
        for imp in &module.program.imports {
            push_cap_import(imp);
        }

        let scope = build_module_scope(module, &loader.loaded, false)?;
        let rewritten = rewrite_module_definitions(
            &module.program.definitions,
            &scope,
            Some(&module.prefix),
            &explicitly_named_glyphs,
            &module.canonical_id,
        )?;
        linked_definitions.extend(rewritten);
    }

    // Emit root module definitions last (unmangled own names).
    for imp in &root.imports {
        push_cap_import(imp);
    }

    let root_exports = collect_exports(&root.definitions, "");
    let root_module = LoadedModule {
        canonical_id: root_id.unwrap_or_else(|| "<root>".to_string()),
        prefix: String::new(),
        program: root,
        exports: root_exports,
        resolved_imports: root_edges,
    };
    let root_scope = build_module_scope(&root_module, &loader.loaded, true)?;
    let rewritten_root = rewrite_module_definitions(
        &root_module.program.definitions,
        &root_scope,
        None,
        &explicitly_named_glyphs,
        &root_module.canonical_id,
    )?;
    linked_definitions.extend(rewritten_root);

    Ok(Program {
        imports: linked_imports,
        definitions: linked_definitions,
    })
}

struct ModuleLoader {
    resolver: Arc<dyn ModuleResolver>,
    loaded: HashMap<String, LoadedModule>,
    topo_order: Vec<String>,
    active_stack: Vec<String>,
    next_index: usize,
}

impl ModuleLoader {
    fn load_imports_for(
        &mut self,
        imports: &[ImportDecl],
        from_module: Option<&str>,
    ) -> Result<Vec<ResolvedImportEdge>, GraphemeError> {
        let mut edges = Vec::new();
        for imp in imports {
            if !is_file_import_path(&imp.path) {
                if matches!(imp.kind, ImportKind::Named) {
                    return Err(GraphemeError::type_error(format!(
                        "named import from '{}' requires a local or project file path ({FILE_IMPORT_PATH_HINT})",
                        imp.path
                    )));
                }
                continue;
            }

            let target_id = self.load_module(&imp.path, from_module)?;
            match imp.kind {
                ImportKind::Module => {
                    edges.push(ResolvedImportEdge::Namespace {
                        alias: imp.alias.clone(),
                        target_id,
                        types_only: false,
                    });
                }
                ImportKind::Types => {
                    edges.push(ResolvedImportEdge::Namespace {
                        alias: imp.alias.clone(),
                        target_id,
                        types_only: true,
                    });
                }
                ImportKind::Named => {
                    let target = self.loaded.get(&target_id).unwrap();
                    let mut bindings = Vec::new();
                    for item in &imp.items {
                        if !target.exports.contains_key(&item.name) {
                            return Err(GraphemeError::type_error(format!(
                                "module '{}' has no exported definition '{}'",
                                imp.path, item.name
                            )));
                        }
                        let local = item.alias.clone().unwrap_or_else(|| item.name.clone());
                        bindings.push((item.name.clone(), local));
                    }
                    edges.push(ResolvedImportEdge::Named {
                        target_id,
                        items: bindings,
                    });
                }
            }
        }
        Ok(edges)
    }

    fn load_module(
        &mut self,
        specifier: &str,
        from_module: Option<&str>,
    ) -> Result<String, GraphemeError> {
        let resolved = if is_stdlib_import_path(specifier) {
            resolve_stdlib_module(specifier)?
        } else {
            self.resolver.resolve(specifier, from_module)?
        };
        let canonical_id = resolved.canonical_id;

        if let Some(pos) = self.active_stack.iter().position(|id| id == &canonical_id) {
            let mut chain: Vec<&str> = self.active_stack[pos..]
                .iter()
                .map(String::as_str)
                .collect();
            chain.push(&canonical_id);
            return Err(GraphemeError::type_error(format!(
                "import cycle detected: {}",
                chain.join(" -> ")
            )));
        }

        if self.loaded.contains_key(&canonical_id) {
            return Ok(canonical_id);
        }

        let program = parser::parse(&resolved.source).map_err(|err| {
            GraphemeError::parse_error(format!("in imported module '{specifier}': {err}"))
        })?;

        let idx = self.next_index;
        self.next_index += 1;
        let prefix = make_module_prefix(idx, &canonical_id);

        self.active_stack.push(canonical_id.clone());
        let resolved_imports = self.load_imports_for(&program.imports, Some(&canonical_id))?;
        self.active_stack.pop();

        let exports = collect_exports(&program.definitions, &prefix);
        self.loaded.insert(
            canonical_id.clone(),
            LoadedModule {
                canonical_id: canonical_id.clone(),
                prefix,
                program,
                exports,
                resolved_imports,
            },
        );
        self.topo_order.push(canonical_id.clone());
        Ok(canonical_id)
    }
}

fn make_module_prefix(index: usize, canonical_id: &str) -> String {
    let stem = Path::new(canonical_id)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("mod");
    let sanitized: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(24)
        .collect();
    let sanitized = sanitized.trim_matches('_');
    if sanitized.is_empty() {
        format!("__m{index}__")
    } else {
        format!("__m{index}_{sanitized}__")
    }
}

fn collect_exports(definitions: &[Definition], prefix: &str) -> HashMap<String, ExportEntry> {
    let mut exports = HashMap::new();
    let mut add = |name: &str, kind: SymbolKind| {
        exports.insert(
            name.to_string(),
            ExportEntry {
                canonical_name: format!("{prefix}{name}"),
                kind,
            },
        );
    };

    for def in definitions {
        match def {
            Definition::Query(d) => add(&d.name, SymbolKind::Executable),
            Definition::Mutation(d) => add(&d.name, SymbolKind::Executable),
            Definition::Task(d) => add(&d.name, SymbolKind::Executable),
            Definition::Iterator(d) => add(&d.name, SymbolKind::Executable),
            Definition::Subscription(d) => add(&d.name, SymbolKind::Executable),
            Definition::Fragment(d) => add(&d.name, SymbolKind::Fragment),
            Definition::Struct(d) => add(&d.name, SymbolKind::Type),
            Definition::Enum(d) => add(&d.name, SymbolKind::Type),
            Definition::Contract(d) => add(&d.name, SymbolKind::Type),
            Definition::Error(d) => add(&d.name, SymbolKind::Type),
            Definition::StateMachine(d) => add(&d.name, SymbolKind::Type),
            Definition::Store(d) => add(&d.name, SymbolKind::Store),
            Definition::Database(d) => add(&d.name, SymbolKind::Store),
            Definition::Const(d) => add(&d.name, SymbolKind::Const),
            Definition::Theme(d) => add(&d.name, SymbolKind::Theme),
            Definition::NamedStyle(d) => add(&d.name, SymbolKind::Style),
            Definition::View(d) => add(&d.name, SymbolKind::View),
            Definition::Tag(d) => add(&d.name, SymbolKind::Tag),
            Definition::Glyph(d) if d.store.is_some() => add(&d.name, SymbolKind::UiGlyph),
            Definition::Glyph(_)
            | Definition::Test(_)
            | Definition::Proof(_)
            | Definition::Sign(_)
            | Definition::Using(_)
            | Definition::Schema(_)
            | Definition::ModuleProposal(_)
            | Definition::Extension(_) => {}
        }
    }
    exports
}

// ── Scope & AST Rewriting ─────────────────────────────────────

struct ModuleScope {
    /// Local bare names (own definitions + named imports) -> ExportEntry.
    locals: HashMap<String, ExportEntry>,
    /// Namespace alias -> (target module id, types_only, target exports).
    namespaces: HashMap<String, NamespaceTarget>,
}

struct NamespaceTarget {
    target_id: String,
    types_only: bool,
    exports: HashMap<String, ExportEntry>,
}

fn build_module_scope(
    module: &LoadedModule,
    all_loaded: &HashMap<String, LoadedModule>,
    is_root: bool,
) -> Result<ModuleScope, GraphemeError> {
    let mut locals: HashMap<String, ExportEntry> = HashMap::new();
    let mut namespaces: HashMap<String, NamespaceTarget> = HashMap::new();

    // Named imports first; detect conflicts among named imports.
    for edge in &module.resolved_imports {
        match edge {
            ResolvedImportEdge::Namespace {
                alias,
                target_id,
                types_only,
            } => {
                if namespaces.contains_key(alias) {
                    return Err(GraphemeError::type_error(format!(
                        "duplicate import namespace '{alias}' in '{}'",
                        module.canonical_id
                    )));
                }
                let target = all_loaded.get(target_id).unwrap();
                namespaces.insert(
                    alias.clone(),
                    NamespaceTarget {
                        target_id: target.canonical_id.clone(),
                        types_only: *types_only,
                        exports: target.exports.clone(),
                    },
                );
            }
            ResolvedImportEdge::Named { target_id, items } => {
                let target = all_loaded.get(target_id).unwrap();
                for (orig, local) in items {
                    let entry = target.exports.get(orig).unwrap().clone();
                    if let Some(existing) = locals.get(local)
                        && existing.canonical_name != entry.canonical_name
                    {
                        return Err(GraphemeError::type_error(format!(
                            "duplicate imported binding '{local}' in '{}'; use `as` to alias one",
                            module.canonical_id
                        )));
                    }
                    locals.insert(local.clone(), entry);
                }
            }
        }
    }

    // Own definitions: error if an imported binding collides with a local definition.
    for (name, entry) in &module.exports {
        if let Some(imported) = locals.get(name)
            && (is_root || imported.canonical_name != entry.canonical_name)
        {
            return Err(GraphemeError::type_error(format!(
                "imported symbol '{name}' conflicts with local definition '{name}' in '{}'; use `as` to rename the import",
                module.canonical_id
            )));
        }
        locals.insert(name.clone(), entry.clone());
    }

    Ok(ModuleScope { locals, namespaces })
}

impl ModuleScope {
    fn resolve_symbol(
        &self,
        raw: &str,
        module_id: &str,
    ) -> Result<Option<ExportEntry>, GraphemeError> {
        if let Some((ns, member)) = raw.split_once("::") {
            let Some(target) = self.namespaces.get(ns) else {
                // Unknown namespace: leave untouched for downstream verifier
                // error (`unknown type namespace '...'`) if it's a type, or
                // return a clear error.
                return Ok(None);
            };
            let Some(entry) = target.exports.get(member) else {
                return Err(GraphemeError::type_error(format!(
                    "module '{ns}' ('{}') has no exported symbol '{member}' (referenced from '{module_id}')",
                    target.target_id
                )));
            };
            if target.types_only && entry.kind != SymbolKind::Type {
                return Err(GraphemeError::type_error(format!(
                    "'{ns}::{member}' is not a type; use `import {ns} from ...` instead of `import types`"
                )));
            }
            return Ok(Some(entry.clone()));
        }

        Ok(self.locals.get(raw).cloned())
    }

    fn resolve_name_if_present(&self, raw: &str, module_id: &str) -> Result<String, GraphemeError> {
        Ok(match self.resolve_symbol(raw, module_id)? {
            Some(entry) => entry.canonical_name,
            None => raw.to_string(),
        })
    }

    fn resolve_namespace_member(
        &self,
        ns: &str,
        member: &str,
        module_id: &str,
    ) -> Result<Option<ExportEntry>, GraphemeError> {
        let Some(target) = self.namespaces.get(ns) else {
            return Ok(None);
        };
        let Some(entry) = target.exports.get(member) else {
            return Err(GraphemeError::type_error(format!(
                "module '{ns}' ('{}') has no exported symbol '{member}' (referenced from '{module_id}')",
                target.target_id
            )));
        };
        if target.types_only && entry.kind != SymbolKind::Type {
            return Err(GraphemeError::type_error(format!(
                "'{ns}.{member}' is not a type; use `import {ns} from ...` instead of `import types`"
            )));
        }
        Ok(Some(entry.clone()))
    }
}

fn rewrite_module_definitions(
    definitions: &[Definition],
    scope: &ModuleScope,
    mangle_prefix: Option<&str>,
    explicitly_named_glyphs: &HashSet<String>,
    module_id: &str,
) -> Result<Vec<Definition>, GraphemeError> {
    let mut out = Vec::new();
    let is_imported = mangle_prefix.is_some();
    let mangle = |name: &str| match mangle_prefix {
        Some(prefix) => format!("{prefix}{name}"),
        None => name.to_string(),
    };

    for def in definitions {
        match def {
            Definition::Glyph(g) => {
                // Imported workflow glyphs are entrypoints of their own file, not library exports.
                if is_imported {
                    if g.store.is_none() {
                        continue;
                    }
                    let mangled = mangle(&g.name);
                    if !explicitly_named_glyphs.contains(&mangled) {
                        continue;
                    }
                }
                let mut g = g.clone();
                g.name = mangle(&g.name);
                if let Some(store) = g.store {
                    g.store = Some(scope.resolve_name_if_present(&store, module_id)?);
                }
                if let Some(theme) = g.theme {
                    g.theme = Some(scope.resolve_name_if_present(&theme, module_id)?);
                }
                g.expose = g
                    .expose
                    .into_iter()
                    .map(|item| scope.resolve_name_if_present(&item, module_id))
                    .collect::<Result<Vec<_>, _>>()?;
                if let Some(root) = g.root {
                    g.root = Some(rewrite_view_element(
                        root,
                        scope,
                        &HashSet::new(),
                        module_id,
                    )?);
                }
                g.pipelines = rewrite_pipelines(g.pipelines, scope, module_id)?;
                out.push(Definition::Glyph(g));
            }
            Definition::Query(q) => {
                out.push(Definition::Query(rewrite_query(
                    q.clone(),
                    scope,
                    &mangle,
                    module_id,
                )?));
            }
            Definition::Mutation(m) => {
                out.push(Definition::Mutation(rewrite_mutation(
                    m.clone(),
                    scope,
                    &mangle,
                    module_id,
                )?));
            }
            Definition::Task(t) => {
                out.push(Definition::Task(rewrite_task(
                    t.clone(),
                    scope,
                    &mangle,
                    module_id,
                )?));
            }
            Definition::Iterator(it) => {
                out.push(Definition::Iterator(rewrite_iterator(
                    it.clone(),
                    scope,
                    &mangle,
                    module_id,
                )?));
            }
            Definition::Subscription(sub) => {
                out.push(Definition::Subscription(rewrite_subscription(
                    sub.clone(),
                    scope,
                    &mangle,
                    module_id,
                )?));
            }
            Definition::Test(t) => {
                if !is_imported {
                    out.push(Definition::Test(rewrite_test_def(
                        t.clone(),
                        scope,
                        module_id,
                    )?));
                }
            }
            Definition::Proof(p) => {
                if !is_imported {
                    out.push(Definition::Proof(rewrite_proof_def(
                        p.clone(),
                        scope,
                        module_id,
                    )?));
                }
            }
            Definition::Fragment(f) => {
                let mut f = f.clone();
                f.name = mangle(&f.name);
                f.signature = rewrite_signature(f.signature, scope, module_id)?;
                f.pipelines = rewrite_pipelines(f.pipelines, scope, module_id)?;
                out.push(Definition::Fragment(f));
            }
            Definition::Struct(s) => {
                let mut s: StructDef = s.clone();
                s.name = mangle(&s.name);
                for field in &mut s.fields {
                    field.type_ref = rewrite_type_ref(field.type_ref.clone(), scope, module_id)?;
                }
                out.push(Definition::Struct(s));
            }
            Definition::Error(e) => {
                let mut e = e.clone();
                e.name = mangle(&e.name);
                for field in &mut e.fields {
                    field.type_ref = rewrite_type_ref(field.type_ref.clone(), scope, module_id)?;
                }
                out.push(Definition::Error(e));
            }
            Definition::Enum(e) => {
                let mut e = e.clone();
                e.name = mangle(&e.name);
                for variant in &mut e.variants {
                    match &mut variant.kind {
                        crate::ast::EnumVariantKind::Unit => {}
                        crate::ast::EnumVariantKind::Tuple(elems) => {
                            for elem in elems {
                                *elem = rewrite_type_ref(elem.clone(), scope, module_id)?;
                            }
                        }
                        crate::ast::EnumVariantKind::Record(fields) => {
                            for field in fields {
                                field.type_ref =
                                    rewrite_type_ref(field.type_ref.clone(), scope, module_id)?;
                            }
                        }
                    }
                }
                out.push(Definition::Enum(e));
            }
            Definition::Contract(c) => {
                let mut c = c.clone();
                c.name = mangle(&c.name);
                for sc in &mut c.super_contracts {
                    sc.name = scope.resolve_name_if_present(&sc.name, module_id)?;
                    for a in &mut sc.args {
                        *a = rewrite_type_ref(a.clone(), scope, module_id)?;
                    }
                }
                for m in &mut c.methods {
                    for v in &mut m.variables {
                        v.type_ref = rewrite_type_ref(v.type_ref.clone(), scope, module_id)?;
                    }
                    if let Some(sig) = &mut m.signature {
                        sig.input = rewrite_type_ref(sig.input.clone(), scope, module_id)?;
                        if let Some(out_ty) = &mut sig.output {
                            *out_ty = rewrite_type_ref(out_ty.clone(), scope, module_id)?;
                        }
                    }
                    for t in &mut m.throws {
                        *t = rewrite_type_ref(t.clone(), scope, module_id)?;
                    }
                    if let Some(body) = &mut m.body {
                        *body = rewrite_stmts(body.clone(), scope, &HashSet::new(), module_id)?;
                    }
                }
                out.push(Definition::Contract(c));
            }
            Definition::Sign(s) => {
                let mut s = s.clone();
                s.target = rewrite_type_ref(s.target.clone(), scope, module_id)?;
                for cr in &mut s.contracts {
                    cr.name = scope.resolve_name_if_present(&cr.name, module_id)?;
                    for a in &mut cr.args {
                        *a = rewrite_type_ref(a.clone(), scope, module_id)?;
                    }
                }
                for m in &mut s.methods {
                    for v in &mut m.variables {
                        v.type_ref = rewrite_type_ref(v.type_ref.clone(), scope, module_id)?;
                    }
                    if let Some(sig) = &mut m.signature {
                        sig.input = rewrite_type_ref(sig.input.clone(), scope, module_id)?;
                        if let Some(out_ty) = &mut sig.output {
                            *out_ty = rewrite_type_ref(out_ty.clone(), scope, module_id)?;
                        }
                    }
                    for t in &mut m.throws {
                        *t = rewrite_type_ref(t.clone(), scope, module_id)?;
                    }
                    if let Some(body) = &mut m.body {
                        *body = rewrite_stmts(body.clone(), scope, &HashSet::new(), module_id)?;
                    }
                }
                out.push(Definition::Sign(s));
            }
            Definition::StateMachine(sm) => {
                let mut sm: StateMachineDef = sm.clone();
                sm.name = mangle(&sm.name);
                sm.enum_name = scope.resolve_name_if_present(&sm.enum_name, module_id)?;
                out.push(Definition::StateMachine(sm));
            }
            Definition::Store(st) => {
                let mut st: StoreDef = st.clone();
                st.name = mangle(&st.name);
                if let Some(owner) = st.owner {
                    st.owner = Some(scope.resolve_name_if_present(&owner, module_id)?);
                }
                for field in &mut st.fields {
                    field.type_ref = rewrite_type_ref(field.type_ref.clone(), scope, module_id)?;
                    field.value =
                        rewrite_value(field.value.clone(), scope, &HashSet::new(), module_id)?;
                }
                out.push(Definition::Store(st));
            }
            Definition::Database(db) => {
                let mut db: crate::ast::DatabaseDef = db.clone();
                db.name = mangle(&db.name);
                for table in &mut db.tables {
                    table.row_type = scope.resolve_name_if_present(&table.row_type, module_id)?;
                }
                out.push(Definition::Database(db));
            }
            Definition::Const(c) => {
                let mut c = c.clone();
                c.name = mangle(&c.name);
                c.value = rewrite_value(c.value, scope, &HashSet::new(), module_id)?;
                out.push(Definition::Const(c));
            }
            Definition::Theme(t) => {
                let mut t = t.clone();
                t.name = mangle(&t.name);
                out.push(Definition::Theme(t));
            }
            Definition::NamedStyle(ns) => {
                let mut ns: NamedStyleDef = ns.clone();
                ns.name = mangle(&ns.name);
                ns.style = rewrite_view_style(ns.style, scope, &HashSet::new(), module_id)?;
                out.push(Definition::NamedStyle(ns));
            }
            Definition::View(v) => {
                out.push(Definition::View(rewrite_view_def(
                    v.clone(),
                    scope,
                    &mangle,
                    module_id,
                )?));
            }
            Definition::Tag(t) => {
                let mut t: TagDef = t.clone();
                t.name = mangle(&t.name);
                t.variables = rewrite_variables(t.variables, scope, module_id)?;
                out.push(Definition::Tag(t));
            }
            Definition::Using(u) => {
                if !is_imported {
                    let mut u: UsingDecl = u.clone();
                    u.tag = scope.resolve_name_if_present(&u.tag, module_id)?;
                    u.fields = rewrite_named_values(u.fields, scope, &HashSet::new(), module_id)?;
                    out.push(Definition::Using(u));
                }
            }
            Definition::Schema(_) | Definition::ModuleProposal(_) => {
                if !is_imported {
                    out.push(def.clone());
                }
            }
            Definition::Extension(ext) => {
                // Keep imported extension blocks and rewrite them with the
                // imported module's scope so fail-closed lowering still sees
                // unregistered keywords and cross-file symbols.
                let mut ext = ext.clone();
                ext.name = mangle(&ext.name);
                if let Some(target) = ext.target {
                    ext.target = Some(scope.resolve_name_if_present(&target, module_id)?);
                }
                let mut symbol_map = std::collections::BTreeMap::new();
                for (local_name, entry) in &scope.locals {
                    symbol_map.insert(local_name.clone(), entry.canonical_name.clone());
                }
                for (ns_alias, ns_target) in &scope.namespaces {
                    for (sym_name, entry) in &ns_target.exports {
                        symbol_map.insert(
                            format!("{ns_alias}::{sym_name}"),
                            entry.canonical_name.clone(),
                        );
                    }
                }
                ext.symbol_map = symbol_map;
                out.push(Definition::Extension(ext));
            }
        }
    }

    Ok(out)
}

fn rewrite_query(
    mut q: QueryDef,
    scope: &ModuleScope,
    mangle: &dyn Fn(&str) -> String,
    module_id: &str,
) -> Result<QueryDef, GraphemeError> {
    let param_names: HashSet<String> = q.variables.iter().map(|v| v.name.clone()).collect();
    q.name = mangle(&q.name);
    q.variables = rewrite_variables(q.variables, scope, module_id)?;
    q.signature = q
        .signature
        .map(|s| rewrite_signature(s, scope, module_id))
        .transpose()?;
    q.throws = rewrite_type_refs(q.throws, scope, module_id)?;
    q.directives = rewrite_directives(q.directives, scope, module_id)?;
    q.pipelines = rewrite_pipelines(q.pipelines, scope, module_id)?;
    q.statements = rewrite_stmts(q.statements, scope, &param_names, module_id)?;
    q.data_query = q
        .data_query
        .map(|dq| rewrite_data_query(dq, scope, &param_names, module_id))
        .transpose()?;
    Ok(q)
}

fn rewrite_mutation(
    mut m: MutationDef,
    scope: &ModuleScope,
    mangle: &dyn Fn(&str) -> String,
    module_id: &str,
) -> Result<MutationDef, GraphemeError> {
    let param_names: HashSet<String> = m.variables.iter().map(|v| v.name.clone()).collect();
    m.name = mangle(&m.name);
    m.variables = rewrite_variables(m.variables, scope, module_id)?;
    m.signature = m
        .signature
        .map(|s| rewrite_signature(s, scope, module_id))
        .transpose()?;
    m.throws = rewrite_type_refs(m.throws, scope, module_id)?;
    m.directives = rewrite_directives(m.directives, scope, module_id)?;
    m.pipelines = rewrite_pipelines(m.pipelines, scope, module_id)?;
    m.statements = rewrite_stmts(m.statements, scope, &param_names, module_id)?;
    m.data_mutation = m
        .data_mutation
        .map(|dm| rewrite_data_mutation(dm, scope, &param_names, module_id))
        .transpose()?;
    Ok(m)
}

fn rewrite_data_query(
    mut body: crate::ast::DataQueryBody,
    scope: &ModuleScope,
    param_names: &HashSet<String>,
    module_id: &str,
) -> Result<crate::ast::DataQueryBody, GraphemeError> {
    let mut shadowed = param_names.clone();
    shadowed.insert(body.alias.clone());
    for j in &mut body.joins {
        shadowed.insert(j.alias.clone());
        j.on = rewrite_data_value(j.on.clone(), scope, &shadowed, module_id)?;
    }
    body.filter = body
        .filter
        .map(|v| rewrite_data_value(v, scope, &shadowed, module_id))
        .transpose()?;
    for item in &mut body.order_by {
        item.expr = rewrite_data_value(item.expr.clone(), scope, &shadowed, module_id)?;
    }
    body.skip = body
        .skip
        .map(|v| rewrite_data_value(v, scope, &shadowed, module_id))
        .transpose()?;
    body.take = body
        .take
        .map(|v| rewrite_data_value(v, scope, &shadowed, module_id))
        .transpose()?;
    body.select = match body.select {
        crate::ast::DataSelect::Value(v) => {
            crate::ast::DataSelect::Value(rewrite_data_value(v, scope, &shadowed, module_id)?)
        }
        crate::ast::DataSelect::Struct { type_name, fields } => crate::ast::DataSelect::Struct {
            type_name: scope.resolve_name_if_present(&type_name, module_id)?,
            fields: fields
                .into_iter()
                .map(|(k, v)| Ok((k, rewrite_data_value(v, scope, &shadowed, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        },
    };
    Ok(body)
}

fn rewrite_data_mutation(
    mut body: crate::ast::DataMutationBody,
    scope: &ModuleScope,
    param_names: &HashSet<String>,
    module_id: &str,
) -> Result<crate::ast::DataMutationBody, GraphemeError> {
    body.filter = body
        .filter
        .map(|v| rewrite_data_value(v, scope, param_names, module_id))
        .transpose()?;
    body.assignments = body
        .assignments
        .into_iter()
        .map(|(k, v)| Ok((k, rewrite_data_value(v, scope, param_names, module_id)?)))
        .collect::<Result<Vec<_>, GraphemeError>>()?;
    Ok(body)
}

/// Rewrite type/enum references inside relational expressions without rewriting bare `Value::Symbol`
/// identifiers (which resolve to table columns or contextual unit enum variants, never module consts).
fn rewrite_data_value(
    value: Value,
    scope: &ModuleScope,
    shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<Value, GraphemeError> {
    Ok(match value {
        Value::Path(path) => {
            let parts: Vec<&str> = path.split('.').collect();
            if parts.len() >= 2 && !shadowed.contains(parts[0]) {
                if let Some(entry) = scope.resolve_symbol(parts[0], module_id)?
                    && entry.kind == SymbolKind::Type
                {
                    let mut rewritten = vec![entry.canonical_name];
                    rewritten.extend(parts[1..].iter().map(|s| (*s).to_string()));
                    return Ok(Value::Path(rewritten.join(".")));
                }
                if let Some(entry) =
                    scope.resolve_namespace_member(parts[0], parts[1], module_id)?
                    && entry.kind == SymbolKind::Type
                    && parts.len() >= 3
                {
                    let mut rewritten = vec![entry.canonical_name];
                    rewritten.extend(parts[2..].iter().map(|s| (*s).to_string()));
                    return Ok(Value::Path(rewritten.join(".")));
                }
            }
            Value::Path(path)
        }
        Value::Variant {
            enum_name,
            variant,
            payload,
        } => Value::Variant {
            enum_name: scope.resolve_name_if_present(&enum_name, module_id)?,
            variant,
            payload: match payload {
                crate::ast::ValueVariantPayload::Unit => crate::ast::ValueVariantPayload::Unit,
                crate::ast::ValueVariantPayload::Tuple(elems) => {
                    crate::ast::ValueVariantPayload::Tuple(
                        elems
                            .into_iter()
                            .map(|v| rewrite_data_value(v, scope, shadowed, module_id))
                            .collect::<Result<Vec<_>, _>>()?,
                    )
                }
                crate::ast::ValueVariantPayload::Record(fields) => {
                    crate::ast::ValueVariantPayload::Record(
                        fields
                            .into_iter()
                            .map(|(k, v)| {
                                Ok((k, rewrite_data_value(v, scope, shadowed, module_id)?))
                            })
                            .collect::<Result<Vec<_>, GraphemeError>>()?,
                    )
                }
            },
        },
        Value::List(items) => Value::List(
            items
                .into_iter()
                .map(|v| rewrite_data_value(v, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Tuple(items) => Value::Tuple(
            items
                .into_iter()
                .map(|v| rewrite_data_value(v, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Expr(expr) => {
            let rewritten = match *expr {
                ValueExpr::Unary(op, inner) => {
                    ValueExpr::Unary(op, rewrite_data_value(inner, scope, shadowed, module_id)?)
                }
                ValueExpr::Binary(op, l, r) => ValueExpr::Binary(
                    op,
                    rewrite_data_value(l, scope, shadowed, module_id)?,
                    rewrite_data_value(r, scope, shadowed, module_id)?,
                ),
                ValueExpr::Cast { expr, target_ty } => ValueExpr::Cast {
                    expr: Box::new(rewrite_data_value(*expr, scope, shadowed, module_id)?),
                    target_ty: rewrite_type_ref(target_ty, scope, module_id)?,
                },
                ValueExpr::If(c, t, e) => ValueExpr::If(
                    rewrite_data_value(c, scope, shadowed, module_id)?,
                    rewrite_data_value(t, scope, shadowed, module_id)?,
                    rewrite_data_value(e, scope, shadowed, module_id)?,
                ),
                ValueExpr::TupleIndex { tuple, index } => ValueExpr::TupleIndex {
                    tuple: Box::new(rewrite_data_value(*tuple, scope, shadowed, module_id)?),
                    index,
                },
                ValueExpr::MethodCall {
                    receiver,
                    method,
                    args,
                } => ValueExpr::MethodCall {
                    receiver: Box::new(rewrite_data_value(*receiver, scope, shadowed, module_id)?),
                    method,
                    args: args
                        .into_iter()
                        .map(|a| rewrite_data_value(a, scope, shadowed, module_id))
                        .collect::<Result<Vec<_>, _>>()?,
                },
            };
            Value::Expr(Box::new(rewritten))
        }
        other => other,
    })
}

fn rewrite_task(
    mut t: TaskDef,
    scope: &ModuleScope,
    mangle: &dyn Fn(&str) -> String,
    module_id: &str,
) -> Result<TaskDef, GraphemeError> {
    let param_names: HashSet<String> = t.variables.iter().map(|v| v.name.clone()).collect();
    t.name = mangle(&t.name);
    t.variables = rewrite_variables(t.variables, scope, module_id)?;
    t.signature = t
        .signature
        .map(|s| rewrite_signature(s, scope, module_id))
        .transpose()?;
    t.throws = rewrite_type_refs(t.throws, scope, module_id)?;
    t.directives = rewrite_directives(t.directives, scope, module_id)?;
    t.pipelines = rewrite_pipelines(t.pipelines, scope, module_id)?;
    t.statements = rewrite_stmts(t.statements, scope, &param_names, module_id)?;
    Ok(t)
}

fn rewrite_iterator(
    mut it: IteratorDef,
    scope: &ModuleScope,
    mangle: &dyn Fn(&str) -> String,
    module_id: &str,
) -> Result<IteratorDef, GraphemeError> {
    let param_names: HashSet<String> = it.variables.iter().map(|v| v.name.clone()).collect();
    it.name = mangle(&it.name);
    it.variables = rewrite_variables(it.variables, scope, module_id)?;
    it.signature = it
        .signature
        .map(|s| rewrite_signature(s, scope, module_id))
        .transpose()?;
    it.throws = rewrite_type_refs(it.throws, scope, module_id)?;
    it.directives = rewrite_directives(it.directives, scope, module_id)?;
    it.pipelines = rewrite_pipelines(it.pipelines, scope, module_id)?;
    it.statements = rewrite_stmts(it.statements, scope, &param_names, module_id)?;
    Ok(it)
}

fn rewrite_subscription(
    mut sub: SubscriptionDef,
    scope: &ModuleScope,
    mangle: &dyn Fn(&str) -> String,
    module_id: &str,
) -> Result<SubscriptionDef, GraphemeError> {
    let param_names: HashSet<String> = sub.variables.iter().map(|v| v.name.clone()).collect();
    sub.name = mangle(&sub.name);
    sub.variables = rewrite_variables(sub.variables, scope, module_id)?;
    sub.signature = sub
        .signature
        .map(|s| rewrite_signature(s, scope, module_id))
        .transpose()?;
    sub.throws = rewrite_type_refs(sub.throws, scope, module_id)?;
    sub.directives = rewrite_directives(sub.directives, scope, module_id)?;
    sub.pipelines = rewrite_pipelines(sub.pipelines, scope, module_id)?;
    sub.statements = rewrite_stmts(sub.statements, scope, &param_names, module_id)?;
    Ok(sub)
}

fn rewrite_view_def(
    mut v: ViewDef,
    scope: &ModuleScope,
    mangle: &dyn Fn(&str) -> String,
    module_id: &str,
) -> Result<ViewDef, GraphemeError> {
    let mut shadowed: HashSet<String> = v.params.iter().map(|p| p.name.clone()).collect();
    for slot in &v.slots {
        shadowed.insert(slot.clone());
    }
    v.name = mangle(&v.name);
    if let Some(store) = v.store {
        v.store = Some(scope.resolve_name_if_present(&store, module_id)?);
    }
    v.params = v
        .params
        .into_iter()
        .map(|mut p: ViewParam| {
            p.type_ref = rewrite_type_ref(p.type_ref, scope, module_id)?;
            if let Some(default) = p.default {
                p.default = Some(rewrite_value(default, scope, &HashSet::new(), module_id)?);
            }
            Ok(p)
        })
        .collect::<Result<Vec<_>, GraphemeError>>()?;
    v.root = rewrite_view_element(v.root, scope, &shadowed, module_id)?;
    Ok(v)
}

fn rewrite_view_element(
    mut el: ViewElement,
    scope: &ModuleScope,
    shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<ViewElement, GraphemeError> {
    if el.kind != "if" && el.kind != "for" {
        if let Some(entry) = scope.resolve_symbol(&el.kind, module_id)? {
            if entry.kind == SymbolKind::View {
                el.kind = entry.canonical_name;
            } else if el.kind.contains("::") {
                return Err(GraphemeError::type_error(format!(
                    "'{}' is not a view and cannot be used as a view element",
                    el.kind
                )));
            }
        } else if el.kind.contains("::") {
            return Err(GraphemeError::type_error(format!(
                "unknown view namespace in '{}'",
                el.kind
            )));
        }
    }

    if let Some(style_ref) = el.style_ref {
        if let Some(entry) = scope.resolve_symbol(&style_ref, module_id)? {
            if entry.kind != SymbolKind::Style {
                return Err(GraphemeError::type_error(format!(
                    "'{}' is not a named style",
                    style_ref
                )));
            }
            el.style_ref = Some(entry.canonical_name);
        } else {
            el.style_ref = Some(style_ref);
        }
    }

    if let Some(content) = el.content {
        el.content = Some(rewrite_value(content, scope, shadowed, module_id)?);
    }
    el.props = rewrite_named_values(el.props, scope, shadowed, module_id)?;
    el.events = el
        .events
        .into_iter()
        .map(|mut ev: ViewEvent| {
            ev.target = scope.resolve_name_if_present(&ev.target, module_id)?;
            ev.args = rewrite_named_values(ev.args, scope, shadowed, module_id)?;
            Ok(ev)
        })
        .collect::<Result<Vec<_>, GraphemeError>>()?;
    if let Some(style) = el.style {
        el.style = Some(rewrite_view_style(style, scope, shadowed, module_id)?);
    }
    if let Some(cond) = el.condition {
        el.condition = Some(rewrite_value(cond, scope, shadowed, module_id)?);
    }

    let mut child_shadowed = shadowed.clone();
    if let Some(mut rep) = el.repeat {
        rep.source = rewrite_value(rep.source, scope, shadowed, module_id)?;
        child_shadowed.insert(rep.item.clone());
        if let Some(idx) = &rep.index {
            child_shadowed.insert(idx.clone());
        }
        rep.key = rewrite_value(rep.key, scope, &child_shadowed, module_id)?;
        el.repeat = Some(rep);
    }

    el.children = el
        .children
        .into_iter()
        .map(|child| rewrite_view_element(child, scope, &child_shadowed, module_id))
        .collect::<Result<Vec<_>, _>>()?;
    el.else_children = el
        .else_children
        .into_iter()
        .map(|child| rewrite_view_element(child, scope, shadowed, module_id))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(el)
}

fn rewrite_view_style(
    mut style: ViewStyle,
    scope: &ModuleScope,
    shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<ViewStyle, GraphemeError> {
    style.items = style
        .items
        .into_iter()
        .map(|item| rewrite_style_item(item, scope, shadowed, module_id))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(style)
}

fn rewrite_style_item(
    item: ViewStyleItem,
    scope: &ModuleScope,
    shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<ViewStyleItem, GraphemeError> {
    Ok(match item {
        ViewStyleItem::Prop(k, v) => {
            ViewStyleItem::Prop(k, rewrite_value(v, scope, shadowed, module_id)?)
        }
        ViewStyleItem::State(mut s) => {
            s.props = rewrite_named_values(s.props, scope, shadowed, module_id)?;
            ViewStyleItem::State(ViewStyleState {
                name: s.name,
                props: s.props,
            })
        }
        ViewStyleItem::Below(mut b) => {
            b.items = b
                .items
                .into_iter()
                .map(|sub| rewrite_style_item(sub, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?;
            ViewStyleItem::Below(ViewStyleBelow {
                px: b.px,
                items: b.items,
            })
        }
    })
}

fn rewrite_variables(
    vars: Vec<VariableDef>,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<Vec<VariableDef>, GraphemeError> {
    vars.into_iter()
        .map(|mut v| {
            v.type_ref = rewrite_type_ref(v.type_ref, scope, module_id)?;
            if let Some(default) = v.default {
                v.default = Some(rewrite_value(default, scope, &HashSet::new(), module_id)?);
            }
            Ok(v)
        })
        .collect()
}

fn rewrite_signature(
    mut sig: ExecutableSignature,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<ExecutableSignature, GraphemeError> {
    sig.input = rewrite_type_ref(sig.input, scope, module_id)?;
    sig.output = sig
        .output
        .map(|ty| rewrite_type_ref(ty, scope, module_id))
        .transpose()?;
    Ok(sig)
}

fn rewrite_type_refs(
    refs: Vec<TypeRef>,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<Vec<TypeRef>, GraphemeError> {
    refs.into_iter()
        .map(|t| rewrite_type_ref(t, scope, module_id))
        .collect()
}

fn rewrite_type_ref(
    ty: TypeRef,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<TypeRef, GraphemeError> {
    Ok(match ty {
        TypeRef::Named(name) => {
            let resolved = scope.resolve_name_if_present(&name, module_id)?;
            TypeRef::Named(resolved)
        }
        TypeRef::Generic { name, args } => {
            let resolved = scope.resolve_name_if_present(&name, module_id)?;
            let args = args
                .into_iter()
                .map(|a| rewrite_type_ref(a, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?;
            TypeRef::Generic {
                name: resolved,
                args,
            }
        }
        TypeRef::List(inner) => {
            TypeRef::List(Box::new(rewrite_type_ref(*inner, scope, module_id)?))
        }
        TypeRef::Map(k, v) => TypeRef::Map(
            Box::new(rewrite_type_ref(*k, scope, module_id)?),
            Box::new(rewrite_type_ref(*v, scope, module_id)?),
        ),
        TypeRef::Set(elem) => TypeRef::Set(Box::new(rewrite_type_ref(*elem, scope, module_id)?)),
        TypeRef::Id(entity) => TypeRef::Id(Box::new(rewrite_type_ref(*entity, scope, module_id)?)),
        TypeRef::Tuple(elems) => TypeRef::Tuple(
            elems
                .into_iter()
                .map(|e| rewrite_type_ref(e, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        TypeRef::Optional(inner) => {
            TypeRef::Optional(Box::new(rewrite_type_ref(*inner, scope, module_id)?))
        }
        TypeRef::Ref(inner) => TypeRef::Ref(Box::new(rewrite_type_ref(*inner, scope, module_id)?)),
        TypeRef::Scalar(s) => TypeRef::Scalar(s),
    })
}

fn rewrite_directives(
    directives: Vec<Directive>,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<Vec<Directive>, GraphemeError> {
    directives
        .into_iter()
        .map(|mut d| {
            d.args = rewrite_named_values(d.args, scope, &HashSet::new(), module_id)?;
            Ok(d)
        })
        .collect()
}

fn rewrite_pipelines(
    pipelines: Vec<Pipeline>,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<Vec<Pipeline>, GraphemeError> {
    pipelines
        .into_iter()
        .map(|mut p| {
            p.steps = p
                .steps
                .into_iter()
                .map(|step| rewrite_pipeline_step(step, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(p)
        })
        .collect()
}

fn rewrite_pipeline_step(
    step: PipelineStep,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<PipelineStep, GraphemeError> {
    Ok(match step {
        PipelineStep::Field(fc) => PipelineStep::Field(rewrite_field_call(fc, scope, module_id)?),
        PipelineStep::Call(mut call) => {
            call.target = scope.resolve_name_if_present(&call.target, module_id)?;
            call.args = rewrite_named_values(call.args, scope, &HashSet::new(), module_id)?;
            call.directives = rewrite_directives(call.directives, scope, module_id)?;
            if let Some(sel) = call.selection {
                call.selection = Some(rewrite_selection_set(sel, scope, module_id)?);
            }
            PipelineStep::Call(CallStep {
                target: call.target,
                args: call.args,
                directives: call.directives,
                selection: call.selection,
            })
        }
        PipelineStep::StructInit(mut init) => {
            init.type_name = scope.resolve_name_if_present(&init.type_name, module_id)?;
            init.fields = rewrite_named_values(init.fields, scope, &HashSet::new(), module_id)?;
            PipelineStep::StructInit(StructInitStep {
                type_name: init.type_name,
                fields: init.fields,
            })
        }
        PipelineStep::Using(mut u) => {
            u.bindings = u
                .bindings
                .into_iter()
                .map(|mut b: UsingBinding| {
                    b.tag = scope.resolve_name_if_present(&b.tag, module_id)?;
                    b.fields = rewrite_named_values(b.fields, scope, &HashSet::new(), module_id)?;
                    Ok(b)
                })
                .collect::<Result<Vec<_>, GraphemeError>>()?;
            u.pipelines = rewrite_pipelines(u.pipelines, scope, module_id)?;
            PipelineStep::Using(UsingStep {
                bindings: u.bindings,
                pipelines: u.pipelines,
            })
        }
    })
}

fn rewrite_field_call(
    mut fc: FieldCall,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<FieldCall, GraphemeError> {
    // Handle `flow.branch` and `flow.match` synthetic AST targets (`then`, `else`, `cases[*].then`, `default`).
    if fc.module.as_deref() == Some("flow") {
        fc.args = fc
            .args
            .into_iter()
            .map(|(k, v)| {
                let v = match (fc.name.as_str(), k.as_str()) {
                    ("branch", "then" | "else") | ("match", "default") => {
                        rewrite_flow_target(v, scope, module_id)?
                    }
                    ("match", "cases") => rewrite_flow_match_cases(v, scope, module_id)?,
                    _ => rewrite_value(v, scope, &HashSet::new(), module_id)?,
                };
                Ok((k, v))
            })
            .collect::<Result<Vec<_>, GraphemeError>>()?;
        return Ok(fc);
    }

    if let Some(ns) = fc.module.clone() {
        if let Some(entry) = scope.resolve_namespace_member(&ns, &fc.name, module_id)? {
            if !matches!(entry.kind, SymbolKind::Executable | SymbolKind::Fragment) {
                return Err(GraphemeError::type_error(format!(
                    "'{ns}.{}' is not a callable query, mutation, task, iterator, or fragment",
                    fc.name
                )));
            }
            fc.module = None;
            fc.name = entry.canonical_name;
        }
    } else if let Some(entry) = scope.resolve_symbol(&fc.name, module_id)?
        && matches!(entry.kind, SymbolKind::Executable | SymbolKind::Fragment)
    {
        fc.name = entry.canonical_name;
    }

    fc.args = rewrite_named_values(fc.args, scope, &HashSet::new(), module_id)?;
    fc.directives = rewrite_directives(fc.directives, scope, module_id)?;
    if let Some(sel) = fc.selection {
        fc.selection = Some(rewrite_selection_set(sel, scope, module_id)?);
    }
    Ok(fc)
}

fn rewrite_flow_target(
    val: Value,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<Value, GraphemeError> {
    match val {
        Value::String(s) if s != "return" => {
            if let Some(entry) = scope.resolve_symbol(&s, module_id)?
                && matches!(entry.kind, SymbolKind::Executable | SymbolKind::Fragment)
            {
                return Ok(Value::String(entry.canonical_name));
            }
            Ok(Value::String(s))
        }
        Value::Symbol(s) if s != "return" => {
            if let Some(entry) = scope.resolve_symbol(&s, module_id)?
                && matches!(entry.kind, SymbolKind::Executable | SymbolKind::Fragment)
            {
                return Ok(Value::Symbol(entry.canonical_name));
            }
            Ok(Value::Symbol(s))
        }
        other => rewrite_value(other, scope, &HashSet::new(), module_id),
    }
}

fn rewrite_flow_match_cases(
    val: Value,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<Value, GraphemeError> {
    let Value::List(items) = val else {
        return rewrite_value(val, scope, &HashSet::new(), module_id);
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Value::Object(fields) = item {
            let mut new_fields = Vec::with_capacity(fields.len());
            for (k, v) in fields {
                let v = if k == "then" {
                    rewrite_flow_target(v, scope, module_id)?
                } else {
                    rewrite_value(v, scope, &HashSet::new(), module_id)?
                };
                new_fields.push((k, v));
            }
            out.push(Value::Object(new_fields));
        } else {
            out.push(rewrite_value(item, scope, &HashSet::new(), module_id)?);
        }
    }
    Ok(Value::List(out))
}

fn rewrite_selection_set(
    mut sel: SelectionSet,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<SelectionSet, GraphemeError> {
    sel.fields = sel
        .fields
        .into_iter()
        .map(|field| match field {
            SelectedField::Spread(name) => Ok(SelectedField::Spread(
                scope.resolve_name_if_present(&name, module_id)?,
            )),
            SelectedField::Aliased(alias, fc) => Ok(SelectedField::Aliased(
                alias,
                Box::new(rewrite_field_call(*fc, scope, module_id)?),
            )),
            SelectedField::Plain(fc) => Ok(SelectedField::Plain(rewrite_field_call(
                fc, scope, module_id,
            )?)),
            other => Ok(other),
        })
        .collect::<Result<Vec<_>, GraphemeError>>()?;
    Ok(sel)
}

fn rewrite_stmts(
    stmts: Vec<Stmt>,
    scope: &ModuleScope,
    outer_shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<Vec<Stmt>, GraphemeError> {
    let mut shadowed = outer_shadowed.clone();
    let mut out = Vec::with_capacity(stmts.len());
    for stmt in stmts {
        match stmt {
            Stmt::Let {
                name,
                ty,
                expr,
                mutable,
                span,
            } => {
                let ty = ty
                    .map(|t| rewrite_type_ref(t, scope, module_id))
                    .transpose()?;
                let expr = rewrite_sexpr(expr, scope, &shadowed, module_id)?;
                shadowed.insert(name.clone());
                out.push(Stmt::Let {
                    name,
                    ty,
                    expr,
                    mutable,
                    span,
                });
            }
            Stmt::Assign {
                target,
                fields,
                expr,
                span,
            } => {
                let expr = rewrite_sexpr(expr, scope, &shadowed, module_id)?;
                out.push(Stmt::Assign {
                    target,
                    fields,
                    expr,
                    span,
                });
            }
            Stmt::While {
                cond,
                max,
                body,
                span,
            } => {
                let cond = rewrite_sexpr(cond, scope, &shadowed, module_id)?;
                let max = max
                    .map(|m| rewrite_sexpr(m, scope, &shadowed, module_id))
                    .transpose()?;
                let body = rewrite_stmts(body, scope, &shadowed, module_id)?;
                out.push(Stmt::While {
                    cond,
                    max,
                    body,
                    span,
                });
            }
            Stmt::Loop { max, body, span } => {
                let max = max
                    .map(|m| rewrite_sexpr(m, scope, &shadowed, module_id))
                    .transpose()?;
                let body = rewrite_stmts(body, scope, &shadowed, module_id)?;
                out.push(Stmt::Loop { max, body, span });
            }
            Stmt::For {
                binding,
                iterable,
                body,
                span,
            } => {
                let iterable = match iterable {
                    ForIterable::Collection(e) => {
                        ForIterable::Collection(rewrite_sexpr(e, scope, &shadowed, module_id)?)
                    }
                    ForIterable::Range {
                        start,
                        end,
                        inclusive,
                    } => ForIterable::Range {
                        start: rewrite_sexpr(start, scope, &shadowed, module_id)?,
                        end: rewrite_sexpr(end, scope, &shadowed, module_id)?,
                        inclusive,
                    },
                };
                let mut inner_shadowed = shadowed.clone();
                match &binding {
                    ForBinding::Single(n) | ForBinding::Ref(n) => {
                        if n != "_" {
                            inner_shadowed.insert(n.clone());
                        }
                    }
                    ForBinding::Indexed { item, index } => {
                        if item != "_" {
                            inner_shadowed.insert(item.clone());
                        }
                        if index != "_" {
                            inner_shadowed.insert(index.clone());
                        }
                    }
                    ForBinding::Tuple(names) => {
                        for n in names {
                            if n != "_" {
                                inner_shadowed.insert(n.clone());
                            }
                        }
                    }
                }
                let body = rewrite_stmts(body, scope, &inner_shadowed, module_id)?;
                out.push(Stmt::For {
                    binding,
                    iterable,
                    body,
                    span,
                });
            }
            Stmt::Break { span } => out.push(Stmt::Break { span }),
            Stmt::Continue { span } => out.push(Stmt::Continue { span }),
            Stmt::LetTuple {
                names,
                ty,
                expr,
                span,
            } => {
                let ty = ty
                    .map(|t| rewrite_type_ref(t, scope, module_id))
                    .transpose()?;
                let expr = rewrite_sexpr(expr, scope, &shadowed, module_id)?;
                for n in &names {
                    if n != "_" {
                        shadowed.insert(n.clone());
                    }
                }
                out.push(Stmt::LetTuple {
                    names,
                    ty,
                    expr,
                    span,
                });
            }
            Stmt::Fail { name, fields, span } => {
                let name = scope.resolve_name_if_present(&name, module_id)?;
                let fields = fields
                    .into_iter()
                    .map(|(k, e)| Ok((k, rewrite_sexpr(e, scope, &shadowed, module_id)?)))
                    .collect::<Result<Vec<_>, GraphemeError>>()?;
                out.push(Stmt::Fail { name, fields, span });
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                span,
            } => {
                let (cond, then_shadowed) = match cond {
                    Cond::Expr(e) => (
                        Cond::Expr(rewrite_sexpr(e, scope, &shadowed, module_id)?),
                        shadowed.clone(),
                    ),
                    Cond::Is {
                        expr,
                        ty_name,
                        binding,
                    } => {
                        let expr = rewrite_sexpr(expr, scope, &shadowed, module_id)?;
                        let ty_name = scope.resolve_name_if_present(&ty_name, module_id)?;
                        let mut inner = shadowed.clone();
                        inner.insert(binding.clone());
                        (
                            Cond::Is {
                                expr,
                                ty_name,
                                binding,
                            },
                            inner,
                        )
                    }
                    Cond::IsNone { expr } => (
                        Cond::IsNone {
                            expr: rewrite_sexpr(expr, scope, &shadowed, module_id)?,
                        },
                        shadowed.clone(),
                    ),
                };
                let then_body = rewrite_stmts(then_body, scope, &then_shadowed, module_id)?;
                let else_body = else_body
                    .map(|body| rewrite_stmts(body, scope, &shadowed, module_id))
                    .transpose()?;
                out.push(Stmt::If {
                    cond,
                    then_body,
                    else_body,
                    span,
                });
            }
            Stmt::Match {
                scrutinee,
                arms,
                span,
            } => {
                let scrutinee = rewrite_sexpr(scrutinee, scope, &shadowed, module_id)?;
                let arms = arms
                    .into_iter()
                    .map(|arm| rewrite_match_arm(arm, scope, &shadowed, module_id))
                    .collect::<Result<Vec<_>, _>>()?;
                out.push(Stmt::Match {
                    scrutinee,
                    arms,
                    span,
                });
            }
            Stmt::Return { expr, span } => {
                let expr = expr
                    .map(|e| rewrite_sexpr(e, scope, &shadowed, module_id))
                    .transpose()?;
                out.push(Stmt::Return { expr, span });
            }
            Stmt::Assert {
                cond,
                message,
                span,
            } => {
                let cond = rewrite_sexpr(cond, scope, &shadowed, module_id)?;
                out.push(Stmt::Assert {
                    cond,
                    message,
                    span,
                });
            }
            Stmt::Expr { expr, span } => {
                let expr = rewrite_sexpr(expr, scope, &shadowed, module_id)?;
                out.push(Stmt::Expr { expr, span });
            }
        }
    }
    Ok(out)
}

fn rewrite_test_def(
    mut test: TestDef,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<TestDef, GraphemeError> {
    test.target = test
        .target
        .map(|t| scope.resolve_name_if_present(&t, module_id))
        .transpose()?;
    test.body = test
        .body
        .into_iter()
        .map(|stmt| rewrite_test_stmt(stmt, scope, module_id))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(test)
}

fn rewrite_test_stmt(
    stmt: TestStmt,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<TestStmt, GraphemeError> {
    match stmt {
        TestStmt::Mock { cap, outcome, span } => {
            let outcome = match outcome {
                TestMockOutcome::Return(expr) => {
                    TestMockOutcome::Return(rewrite_test_expr(expr, scope, module_id)?)
                }
                TestMockOutcome::Fail(msg) => TestMockOutcome::Fail(msg),
            };
            Ok(TestStmt::Mock { cap, outcome, span })
        }
        TestStmt::Deny { cap, span } => Ok(TestStmt::Deny { cap, span }),
        TestStmt::Given { fields, span } => {
            let fields = fields
                .into_iter()
                .map(|(k, v)| Ok((k, rewrite_test_expr(v, scope, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?;
            Ok(TestStmt::Given { fields, span })
        }
        TestStmt::Let {
            name,
            run_call,
            expr,
            span,
        } => Ok(TestStmt::Let {
            name,
            run_call: run_call
                .map(|c| rewrite_test_run_call(c, scope, module_id))
                .transpose()?,
            expr: expr
                .map(|e| rewrite_test_expr(e, scope, module_id))
                .transpose()?,
            span,
        }),
        TestStmt::Run { call, span } => Ok(TestStmt::Run {
            call: rewrite_test_run_call(call, scope, module_id)?,
            span,
        }),
        TestStmt::Assert {
            expr,
            message,
            source,
            span,
        } => Ok(TestStmt::Assert {
            expr: rewrite_test_expr(expr, scope, module_id)?,
            message,
            source,
            span,
        }),
        TestStmt::Forall {
            bindings,
            cases,
            seed,
            body,
            span,
        } => {
            let bindings = bindings
                .into_iter()
                .map(|b| {
                    let domain = match b.domain {
                        TestForallDomain::IntRange {
                            start,
                            end,
                            inclusive,
                        } => TestForallDomain::IntRange {
                            start: Box::new(rewrite_test_expr(*start, scope, module_id)?),
                            end: Box::new(rewrite_test_expr(*end, scope, module_id)?),
                            inclusive,
                        },
                        TestForallDomain::Bool => TestForallDomain::Bool,
                        TestForallDomain::Enum(name) => {
                            TestForallDomain::Enum(scope.resolve_name_if_present(&name, module_id)?)
                        }
                        TestForallDomain::Values(items) => TestForallDomain::Values(
                            items
                                .into_iter()
                                .map(|e| rewrite_test_expr(e, scope, module_id))
                                .collect::<Result<Vec<_>, _>>()?,
                        ),
                    };
                    Ok(TestForallBinding {
                        name: b.name,
                        domain,
                    })
                })
                .collect::<Result<Vec<_>, GraphemeError>>()?;
            let body = body
                .into_iter()
                .map(|s| rewrite_test_stmt(s, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(TestStmt::Forall {
                bindings,
                cases,
                seed,
                body,
                span,
            })
        }
        TestStmt::Fuzz {
            steps,
            seed,
            body,
            span,
        } => Ok(TestStmt::Fuzz {
            steps,
            seed,
            body: body
                .into_iter()
                .map(|s| rewrite_test_stmt(s, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
            span,
        }),
    }
}

fn rewrite_test_run_call(
    mut call: TestRunCall,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<TestRunCall, GraphemeError> {
    call.target = call
        .target
        .map(|t| scope.resolve_name_if_present(&t, module_id))
        .transpose()?;
    call.type_args = call
        .type_args
        .into_iter()
        .map(|t| rewrite_type_ref(t, scope, module_id))
        .collect::<Result<Vec<_>, GraphemeError>>()?;
    call.args = call
        .args
        .into_iter()
        .map(|(k, v)| Ok((k, rewrite_test_expr(v, scope, module_id)?)))
        .collect::<Result<Vec<_>, GraphemeError>>()?;
    Ok(call)
}

fn rewrite_test_expr(
    expr: TestExpr,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<TestExpr, GraphemeError> {
    match expr {
        TestExpr::Value(v) => Ok(TestExpr::Value(rewrite_value(
            v,
            scope,
            &HashSet::new(),
            module_id,
        )?)),
        TestExpr::Called(cap) => Ok(TestExpr::Called(cap)),
        TestExpr::Refused { action, args } => Ok(TestExpr::Refused {
            action: scope.resolve_name_if_present(&action, module_id)?,
            args: args
                .into_iter()
                .map(|(k, v)| Ok((k, rewrite_test_expr(v, scope, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        }),
        TestExpr::Fails(call) => Ok(TestExpr::Fails(Box::new(rewrite_test_run_call(
            *call, scope, module_id,
        )?))),
        TestExpr::Throws { error_type, call } => Ok(TestExpr::Throws {
            error_type: error_type
                .map(|e| scope.resolve_name_if_present(&e, module_id))
                .transpose()?,
            call: Box::new(rewrite_test_run_call(*call, scope, module_id)?),
        }),
        TestExpr::StructLit { name, fields } => Ok(TestExpr::StructLit {
            name: scope.resolve_name_if_present(&name, module_id)?,
            fields: fields
                .into_iter()
                .map(|(k, v)| Ok((k, rewrite_test_expr(v, scope, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        }),
        TestExpr::List(items) => Ok(TestExpr::List(
            items
                .into_iter()
                .map(|e| rewrite_test_expr(e, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        TestExpr::Tuple(items) => Ok(TestExpr::Tuple(
            items
                .into_iter()
                .map(|e| rewrite_test_expr(e, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        TestExpr::TupleIndex { tuple, index } => Ok(TestExpr::TupleIndex {
            tuple: Box::new(rewrite_test_expr(*tuple, scope, module_id)?),
            index,
        }),
        TestExpr::VariantTuple {
            enum_name,
            variant,
            args,
        } => Ok(TestExpr::VariantTuple {
            enum_name: scope.resolve_name_if_present(&enum_name, module_id)?,
            variant,
            args: args
                .into_iter()
                .map(|e| rewrite_test_expr(e, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        }),
        TestExpr::VariantRecord {
            enum_name,
            variant,
            fields,
        } => Ok(TestExpr::VariantRecord {
            enum_name: scope.resolve_name_if_present(&enum_name, module_id)?,
            variant,
            fields: fields
                .into_iter()
                .map(|(k, v)| Ok((k, rewrite_test_expr(v, scope, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        }),
        TestExpr::Map(entries) => Ok(TestExpr::Map(
            entries
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        rewrite_test_expr(k, scope, module_id)?,
                        rewrite_test_expr(v, scope, module_id)?,
                    ))
                })
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        )),
        TestExpr::Set(items) => Ok(TestExpr::Set(
            items
                .into_iter()
                .map(|e| rewrite_test_expr(e, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        TestExpr::MethodCall {
            receiver,
            method,
            args,
        } => Ok(TestExpr::MethodCall {
            receiver: Box::new(rewrite_test_expr(*receiver, scope, module_id)?),
            method,
            args: args
                .into_iter()
                .map(|e| rewrite_test_expr(e, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        }),
        TestExpr::Object(fields) => Ok(TestExpr::Object(
            fields
                .into_iter()
                .map(|(k, v)| Ok((k, rewrite_test_expr(v, scope, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        )),
        TestExpr::Unary { op, expr } => Ok(TestExpr::Unary {
            op,
            expr: Box::new(rewrite_test_expr(*expr, scope, module_id)?),
        }),
        TestExpr::Cast { expr, target_ty } => Ok(TestExpr::Cast {
            expr: Box::new(rewrite_test_expr(*expr, scope, module_id)?),
            target_ty: rewrite_type_ref(target_ty, scope, module_id)?,
        }),
        TestExpr::Binary { op, left, right } => Ok(TestExpr::Binary {
            op,
            left: Box::new(rewrite_test_expr(*left, scope, module_id)?),
            right: Box::new(rewrite_test_expr(*right, scope, module_id)?),
        }),
        TestExpr::If {
            cond,
            then_expr,
            else_expr,
        } => Ok(TestExpr::If {
            cond: Box::new(rewrite_test_expr(*cond, scope, module_id)?),
            then_expr: Box::new(rewrite_test_expr(*then_expr, scope, module_id)?),
            else_expr: Box::new(rewrite_test_expr(*else_expr, scope, module_id)?),
        }),
    }
}

fn rewrite_proof_def(
    mut proof: ProofDef,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<ProofDef, GraphemeError> {
    proof.target = scope.resolve_name_if_present(&proof.target, module_id)?;
    proof.clauses = proof
        .clauses
        .into_iter()
        .map(|clause| rewrite_proof_clause(clause, scope, module_id))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(proof)
}

fn rewrite_proof_clause(
    clause: ProofClause,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<ProofClause, GraphemeError> {
    match clause {
        ProofClause::Invariant { expr, source, span } => Ok(ProofClause::Invariant {
            expr: rewrite_proof_expr(expr, scope, module_id)?,
            source,
            span,
        }),
        ProofClause::Requires { expr, source, span } => Ok(ProofClause::Requires {
            expr: rewrite_proof_expr(expr, scope, module_id)?,
            source,
            span,
        }),
        ProofClause::Ensures { expr, source, span } => Ok(ProofClause::Ensures {
            expr: rewrite_proof_expr(expr, scope, module_id)?,
            source,
            span,
        }),
        ProofClause::ThrowsOnly { errors, span } => Ok(ProofClause::ThrowsOnly {
            errors: errors
                .into_iter()
                .map(|e| scope.resolve_name_if_present(&e, module_id))
                .collect::<Result<Vec<_>, _>>()?,
            span,
        }),
        other => Ok(other),
    }
}

fn rewrite_proof_expr(
    expr: ProofExpr,
    scope: &ModuleScope,
    module_id: &str,
) -> Result<ProofExpr, GraphemeError> {
    match expr {
        ProofExpr::Value(v) => Ok(ProofExpr::Value(rewrite_value(
            v,
            scope,
            &HashSet::new(),
            module_id,
        )?)),
        ProofExpr::Old(inner) => Ok(ProofExpr::Old(Box::new(rewrite_proof_expr(
            *inner, scope, module_id,
        )?))),
        ProofExpr::Implies(lhs, rhs) => Ok(ProofExpr::Implies(
            Box::new(rewrite_proof_expr(*lhs, scope, module_id)?),
            Box::new(rewrite_proof_expr(*rhs, scope, module_id)?),
        )),
        ProofExpr::Unary { op, expr } => Ok(ProofExpr::Unary {
            op,
            expr: Box::new(rewrite_proof_expr(*expr, scope, module_id)?),
        }),
        ProofExpr::Binary { op, left, right } => Ok(ProofExpr::Binary {
            op,
            left: Box::new(rewrite_proof_expr(*left, scope, module_id)?),
            right: Box::new(rewrite_proof_expr(*right, scope, module_id)?),
        }),
    }
}

fn rewrite_match_pattern(
    pattern: MatchPattern,
    scope: &ModuleScope,
    inner_shadowed: &mut HashSet<String>,
    module_id: &str,
) -> Result<MatchPattern, GraphemeError> {
    Ok(match pattern {
        MatchPattern::Wildcard => MatchPattern::Wildcard,
        MatchPattern::None => MatchPattern::None,
        MatchPattern::Literal(v) => MatchPattern::Literal(v),
        MatchPattern::Or(alts) => MatchPattern::Or(
            alts.into_iter()
                .map(|alt| rewrite_match_pattern(alt, scope, inner_shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        MatchPattern::Type { name, binding } => {
            let name = scope.resolve_name_if_present(&name, module_id)?;
            if binding != "_" {
                inner_shadowed.insert(binding.clone());
            }
            MatchPattern::Type { name, binding }
        }
        MatchPattern::VariantUnit { enum_name, variant } => {
            let enum_name = scope.resolve_name_if_present(&enum_name, module_id)?;
            MatchPattern::VariantUnit { enum_name, variant }
        }
        MatchPattern::VariantTuple {
            enum_name,
            variant,
            bindings,
        } => {
            let enum_name = scope.resolve_name_if_present(&enum_name, module_id)?;
            for b in &bindings {
                if b != "_" {
                    inner_shadowed.insert(b.clone());
                }
            }
            MatchPattern::VariantTuple {
                enum_name,
                variant,
                bindings,
            }
        }
        MatchPattern::VariantRecord {
            enum_name,
            variant,
            fields,
        } => {
            let enum_name = scope.resolve_name_if_present(&enum_name, module_id)?;
            for (_, b) in &fields {
                if b != "_" {
                    inner_shadowed.insert(b.clone());
                }
            }
            MatchPattern::VariantRecord {
                enum_name,
                variant,
                fields,
            }
        }
    })
}

fn rewrite_match_arm(
    arm: MatchArm,
    scope: &ModuleScope,
    shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<MatchArm, GraphemeError> {
    let mut inner_shadowed = shadowed.clone();
    let pattern = rewrite_match_pattern(arm.pattern, scope, &mut inner_shadowed, module_id)?;
    let expr = arm
        .expr
        .map(|e| rewrite_sexpr(e, scope, &inner_shadowed, module_id))
        .transpose()?;
    let block = arm
        .block
        .map(|b| rewrite_stmts(b, scope, &inner_shadowed, module_id))
        .transpose()?;
    Ok(MatchArm {
        pattern,
        expr,
        block,
    })
}

fn rewrite_sexpr(
    expr: SExpr,
    scope: &ModuleScope,
    shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<SExpr, GraphemeError> {
    Ok(match expr {
        SExpr::Value(v) => SExpr::Value(rewrite_value(v, scope, shadowed, module_id)?),
        SExpr::Name(name) => {
            if shadowed.contains(&name) {
                SExpr::Name(name)
            } else if let Some((enum_name, variant)) = name.split_once("::") {
                let resolved = scope.resolve_name_if_present(enum_name, module_id)?;
                SExpr::Name(format!("{resolved}::{variant}"))
            } else if let Some(entry) = scope.resolve_symbol(&name, module_id)?
                && matches!(entry.kind, SymbolKind::Const | SymbolKind::Theme)
            {
                SExpr::Name(entry.canonical_name)
            } else {
                SExpr::Name(name)
            }
        }
        SExpr::Field { base, field } => {
            // Support `ns.CONST_NAME` inside statement expressions.
            if let SExpr::Name(ns) = base.as_ref()
                && !shadowed.contains(ns)
                && let Some(entry) = scope.resolve_namespace_member(ns, &field, module_id)?
                && matches!(entry.kind, SymbolKind::Const | SymbolKind::Theme)
            {
                return Ok(SExpr::Name(entry.canonical_name));
            }
            SExpr::Field {
                base: Box::new(rewrite_sexpr(*base, scope, shadowed, module_id)?),
                field,
            }
        }
        SExpr::Call {
            mut module,
            mut name,
            type_args,
            args,
        } => {
            if let Some(ns) = module.clone() {
                if let Some(entry) = scope.resolve_namespace_member(&ns, &name, module_id)? {
                    if entry.kind != SymbolKind::Executable {
                        return Err(GraphemeError::type_error(format!(
                            "'{ns}.{name}' is not a callable op"
                        )));
                    }
                    module = None;
                    name = entry.canonical_name;
                }
            } else if let Some((lhs, rhs)) = name.split_once("::") {
                if let Some(entry) = scope.resolve_namespace_member(lhs, rhs, module_id)?
                    && entry.kind == SymbolKind::Executable
                {
                    name = entry.canonical_name;
                } else {
                    let resolved = scope.resolve_name_if_present(lhs, module_id)?;
                    name = format!("{resolved}::{rhs}");
                }
            } else if let Some(entry) = scope.resolve_symbol(&name, module_id)?
                && entry.kind == SymbolKind::Executable
            {
                name = entry.canonical_name;
            }
            let type_args = type_args
                .into_iter()
                .map(|t| rewrite_type_ref(t, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?;
            let args = args
                .into_iter()
                .map(|(k, e)| Ok((k, rewrite_sexpr(e, scope, shadowed, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?;
            SExpr::Call {
                module,
                name,
                type_args,
                args,
            }
        }
        SExpr::Struct {
            name,
            type_args,
            fields,
        } => {
            let name = if let Some((enum_name, variant)) = name.split_once("::") {
                let resolved = scope.resolve_name_if_present(enum_name, module_id)?;
                format!("{resolved}::{variant}")
            } else {
                scope.resolve_name_if_present(&name, module_id)?
            };
            let type_args = type_args
                .into_iter()
                .map(|t| rewrite_type_ref(t, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?;
            let fields = fields
                .into_iter()
                .map(|(k, e)| Ok((k, rewrite_sexpr(e, scope, shadowed, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?;
            SExpr::Struct {
                name,
                type_args,
                fields,
            }
        }
        SExpr::Match { scrutinee, arms } => SExpr::Match {
            scrutinee: Box::new(rewrite_sexpr(*scrutinee, scope, shadowed, module_id)?),
            arms: arms
                .into_iter()
                .map(|arm| rewrite_match_arm(arm, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        },
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => SExpr::If {
            cond: Box::new(rewrite_sexpr(*cond, scope, shadowed, module_id)?),
            then_expr: Box::new(rewrite_sexpr(*then_expr, scope, shadowed, module_id)?),
            else_expr: Box::new(rewrite_sexpr(*else_expr, scope, shadowed, module_id)?),
        },
        SExpr::Question(inner) => {
            SExpr::Question(Box::new(rewrite_sexpr(*inner, scope, shadowed, module_id)?))
        }
        SExpr::Unary(op, inner) => SExpr::Unary(
            op,
            Box::new(rewrite_sexpr(*inner, scope, shadowed, module_id)?),
        ),
        SExpr::Cast { expr, target_ty } => SExpr::Cast {
            expr: Box::new(rewrite_sexpr(*expr, scope, shadowed, module_id)?),
            target_ty: rewrite_type_ref(target_ty, scope, module_id)?,
        },
        SExpr::Binary(op, l, r) => SExpr::Binary(
            op,
            Box::new(rewrite_sexpr(*l, scope, shadowed, module_id)?),
            Box::new(rewrite_sexpr(*r, scope, shadowed, module_id)?),
        ),
        SExpr::List(items) => SExpr::List(
            items
                .into_iter()
                .map(|e| rewrite_sexpr(e, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        SExpr::Tuple(items) => SExpr::Tuple(
            items
                .into_iter()
                .map(|e| rewrite_sexpr(e, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        SExpr::TupleIndex { tuple, index } => SExpr::TupleIndex {
            tuple: Box::new(rewrite_sexpr(*tuple, scope, shadowed, module_id)?),
            index,
        },
        SExpr::VariantUnit {
            enum_name,
            type_args,
            variant,
        } => SExpr::VariantUnit {
            enum_name: scope.resolve_name_if_present(&enum_name, module_id)?,
            type_args: type_args
                .into_iter()
                .map(|t| rewrite_type_ref(t, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
            variant,
        },
        SExpr::VariantTuple {
            enum_name,
            type_args,
            variant,
            args,
        } => SExpr::VariantTuple {
            enum_name: scope.resolve_name_if_present(&enum_name, module_id)?,
            type_args: type_args
                .into_iter()
                .map(|t| rewrite_type_ref(t, scope, module_id))
                .collect::<Result<Vec<_>, _>>()?,
            variant,
            args: args
                .into_iter()
                .map(|e| rewrite_sexpr(e, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        },
        SExpr::Map {
            key_ty,
            val_ty,
            entries,
        } => SExpr::Map {
            key_ty: key_ty
                .map(|t| rewrite_type_ref(t, scope, module_id))
                .transpose()?,
            val_ty: val_ty
                .map(|t| rewrite_type_ref(t, scope, module_id))
                .transpose()?,
            entries: entries
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        rewrite_sexpr(k, scope, shadowed, module_id)?,
                        rewrite_sexpr(v, scope, shadowed, module_id)?,
                    ))
                })
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        },
        SExpr::Set { elem_ty, items } => SExpr::Set {
            elem_ty: elem_ty
                .map(|t| rewrite_type_ref(t, scope, module_id))
                .transpose()?,
            items: items
                .into_iter()
                .map(|e| rewrite_sexpr(e, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        },
        SExpr::MethodCall {
            receiver,
            method,
            args,
        } => SExpr::MethodCall {
            receiver: Box::new(rewrite_sexpr(*receiver, scope, shadowed, module_id)?),
            method,
            args: args
                .into_iter()
                .map(|(n, e)| Ok((n, rewrite_sexpr(e, scope, shadowed, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        },
        SExpr::Move(inner) => {
            SExpr::Move(Box::new(rewrite_sexpr(*inner, scope, shadowed, module_id)?))
        }
        SExpr::Ref(inner) => {
            SExpr::Ref(Box::new(rewrite_sexpr(*inner, scope, shadowed, module_id)?))
        }
        SExpr::MutArg(inner) => {
            SExpr::MutArg(Box::new(rewrite_sexpr(*inner, scope, shadowed, module_id)?))
        }
        SExpr::Pipe { left, right } => SExpr::Pipe {
            left: Box::new(rewrite_sexpr(*left, scope, shadowed, module_id)?),
            right: Box::new(rewrite_sexpr(*right, scope, shadowed, module_id)?),
        },
        SExpr::Object(fields) => SExpr::Object(
            fields
                .into_iter()
                .map(|(k, e)| Ok((k, rewrite_sexpr(e, scope, shadowed, module_id)?)))
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        ),
    })
}

fn rewrite_named_values(
    values: Vec<(String, Value)>,
    scope: &ModuleScope,
    shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<Vec<(String, Value)>, GraphemeError> {
    values
        .into_iter()
        .map(|(k, v)| Ok((k, rewrite_value(v, scope, shadowed, module_id)?)))
        .collect()
}

fn rewrite_value(
    value: Value,
    scope: &ModuleScope,
    shadowed: &HashSet<String>,
    module_id: &str,
) -> Result<Value, GraphemeError> {
    Ok(match value {
        Value::Symbol(sym) => {
            if shadowed.contains(&sym) {
                Value::Symbol(sym)
            } else if let Some(entry) = scope.resolve_symbol(&sym, module_id)?
                && matches!(entry.kind, SymbolKind::Const | SymbolKind::Theme)
            {
                Value::Symbol(entry.canonical_name)
            } else {
                Value::Symbol(sym)
            }
        }
        Value::Path(path) => {
            let parts: Vec<&str> = path.split('.').collect();
            if parts.len() >= 2 && !shadowed.contains(parts[0]) {
                // Case 1: `Theme.token` or `ui::Theme.token`
                if let Some(entry) = scope.resolve_symbol(parts[0], module_id)?
                    && entry.kind == SymbolKind::Theme
                {
                    let mut rewritten = vec![entry.canonical_name];
                    rewritten.extend(parts[1..].iter().map(|s| (*s).to_string()));
                    return Ok(Value::Path(rewritten.join(".")));
                }
                // Case 2: `ui.Theme.token` or `ui.CONST_NAME`
                if let Some(entry) =
                    scope.resolve_namespace_member(parts[0], parts[1], module_id)?
                {
                    if entry.kind == SymbolKind::Theme && parts.len() >= 3 {
                        let mut rewritten = vec![entry.canonical_name];
                        rewritten.extend(parts[2..].iter().map(|s| (*s).to_string()));
                        return Ok(Value::Path(rewritten.join(".")));
                    }
                    if entry.kind == SymbolKind::Const && parts.len() == 2 {
                        return Ok(Value::Symbol(entry.canonical_name));
                    }
                }
            }
            Value::Path(path)
        }
        Value::List(items) => Value::List(
            items
                .into_iter()
                .map(|v| rewrite_value(v, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Tuple(items) => Value::Tuple(
            items
                .into_iter()
                .map(|v| rewrite_value(v, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Variant {
            enum_name,
            variant,
            payload,
        } => Value::Variant {
            enum_name: scope.resolve_name_if_present(&enum_name, module_id)?,
            variant,
            payload: match payload {
                crate::ast::ValueVariantPayload::Unit => crate::ast::ValueVariantPayload::Unit,
                crate::ast::ValueVariantPayload::Tuple(elems) => {
                    crate::ast::ValueVariantPayload::Tuple(
                        elems
                            .into_iter()
                            .map(|v| rewrite_value(v, scope, shadowed, module_id))
                            .collect::<Result<Vec<_>, _>>()?,
                    )
                }
                crate::ast::ValueVariantPayload::Record(fields) => {
                    crate::ast::ValueVariantPayload::Record(rewrite_named_values(
                        fields, scope, shadowed, module_id,
                    )?)
                }
            },
        },
        Value::Map {
            key_ty,
            val_ty,
            entries,
        } => Value::Map {
            key_ty: key_ty
                .map(|t| rewrite_type_ref(*t, scope, module_id).map(Box::new))
                .transpose()?,
            val_ty: val_ty
                .map(|t| rewrite_type_ref(*t, scope, module_id).map(Box::new))
                .transpose()?,
            entries: entries
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        rewrite_value(k, scope, shadowed, module_id)?,
                        rewrite_value(v, scope, shadowed, module_id)?,
                    ))
                })
                .collect::<Result<Vec<_>, GraphemeError>>()?,
        },
        Value::Set { elem_ty, items } => Value::Set {
            elem_ty: elem_ty
                .map(|t| rewrite_type_ref(*t, scope, module_id).map(Box::new))
                .transpose()?,
            items: items
                .into_iter()
                .map(|v| rewrite_value(v, scope, shadowed, module_id))
                .collect::<Result<Vec<_>, _>>()?,
        },
        Value::Object(fields) => {
            Value::Object(rewrite_named_values(fields, scope, shadowed, module_id)?)
        }
        Value::Expr(expr) => {
            let rewritten = match *expr {
                ValueExpr::Unary(op, inner) => {
                    ValueExpr::Unary(op, rewrite_value(inner, scope, shadowed, module_id)?)
                }
                ValueExpr::Binary(op, l, r) => ValueExpr::Binary(
                    op,
                    rewrite_value(l, scope, shadowed, module_id)?,
                    rewrite_value(r, scope, shadowed, module_id)?,
                ),
                ValueExpr::Cast { expr, target_ty } => ValueExpr::Cast {
                    expr: Box::new(rewrite_value(*expr, scope, shadowed, module_id)?),
                    target_ty: rewrite_type_ref(target_ty, scope, module_id)?,
                },
                ValueExpr::If(c, t, e) => ValueExpr::If(
                    rewrite_value(c, scope, shadowed, module_id)?,
                    rewrite_value(t, scope, shadowed, module_id)?,
                    rewrite_value(e, scope, shadowed, module_id)?,
                ),
                ValueExpr::TupleIndex { tuple, index } => ValueExpr::TupleIndex {
                    tuple: Box::new(rewrite_value(*tuple, scope, shadowed, module_id)?),
                    index,
                },
                ValueExpr::MethodCall {
                    receiver,
                    method,
                    args,
                } => ValueExpr::MethodCall {
                    receiver: Box::new(rewrite_value(*receiver, scope, shadowed, module_id)?),
                    method,
                    args: args
                        .into_iter()
                        .map(|a| rewrite_value(a, scope, shadowed, module_id))
                        .collect::<Result<Vec<_>, _>>()?,
                },
            };
            Value::Expr(Box::new(rewritten))
        }
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompileOptions, Compiler, CompilerOptions};

    fn compile_virtual(
        files: &[(&str, &str)],
        entry_path: &str,
    ) -> Result<crate::CompiledScript, GraphemeError> {
        let mut resolver = MemoryModuleResolver::new().with_project_root("/proj");
        let mut entry_src = None;
        for (path, src) in files {
            resolver.insert(*path, *src);
            if *path == entry_path {
                entry_src = Some(*src);
            }
        }
        let source = entry_src.expect("entry file present");
        let opts = CompilerOptions {
            compile_options: CompileOptions {
                source_path: Some(PathBuf::from(entry_path)),
                module_resolver: Some(Arc::new(resolver)),
                ..CompileOptions::default()
            },
            entrypoint: None,
        };
        Compiler::compile_source(source, opts)
    }

    #[test]
    fn links_namespace_and_named_workflow_imports() {
        let compiled = compile_virtual(
            &[
                (
                    "/proj/lib/loki.gr",
                    r#"
import core from "grapheme/core"

const DEFAULT_LIMIT = 50

struct LogQuery {
    expr: String
}

query QueryLogs($expr: String = "err") {
    core.echo(message: $expr)
}
"#,
                ),
                (
                    "/proj/app.gr",
                    r#"
import loki from "./lib/loki.gr"
import { QueryLogs as FetchLogs, DEFAULT_LIMIT } from "@/lib/loki"

query Main {
    loki.QueryLogs(expr: "warn")
    |> FetchLogs(expr: "error")
}
"#,
                ),
            ],
            "/proj/app.gr",
        )
        .expect("multi-file workflow should compile");

        assert_eq!(compiled.artifact.entrypoint, "Main");
        // Helper query from lib/loki.gr is linked into MIR alongside Main.
        assert!(
            compiled
                .compilation
                .mir
                .functions
                .iter()
                .any(|f| f.name == "Main")
        );
        assert!(
            compiled
                .compilation
                .mir
                .functions
                .iter()
                .any(|f| f.name.ends_with("__QueryLogs"))
        );
    }

    #[test]
    fn links_shared_ui_theme_style_store_view_and_mutation_across_files() {
        let theme_src = r##"
theme SiteTheme {
    ink: "#111111"
    paper: "#fafafa"
    dark {
        ink: "#eeeeee"
        paper: "#141414"
    }
}

style Card {
    padding: 16
    fill: SiteTheme.paper
}
"##;
        let nav_src = r#"
import { SiteTheme, Card } from "@/shared/theme.gr"

state AppState {
    open: Bool = false
}

mutation ToggleMenu on AppState {
    apply { open: !$open }
}

view Nav(title: String) on AppState {
    Row {
        style Card
        Text(title) { style { color: SiteTheme.ink } }
        Button(label: "Menu") { on click: ToggleMenu }
    }
}
"#;
        let bad_index = r#"
import ui from "@/shared/nav.gr"
import { SiteTheme, Card, AppState } from "@/shared/theme.gr"
import { Nav, ToggleMenu } from "@/shared/nav.gr"

glyph Home on AppState theme SiteTheme {
    Column {
        Nav(title: "Grapheme")
        ui::Nav(title: "Again")
        Text("Body") { style Card }
    }
}
"#;
        let err = compile_virtual(
            &[
                ("/proj/shared/theme.gr", theme_src),
                ("/proj/shared/nav.gr", nav_src),
                ("/proj/routes/index.gr", bad_index),
            ],
            "/proj/routes/index.gr",
        )
        .expect_err("importing missing symbol from theme.gr should error");
        assert!(
            err.to_string()
                .contains("has no exported definition 'AppState'"),
            "unexpected error: {err}"
        );

        let good_index = r#"
import ui from "@/shared/nav.gr"
import { SiteTheme, Card } from "@/shared/theme.gr"
import { AppState, Nav } from "@/shared/nav.gr"

glyph Home on AppState theme SiteTheme {
    Column {
        Nav(title: "Grapheme")
        ui::Nav(title: "Again")
        Text("Body") { style Card }
    }
}
"#;
        let ok = compile_virtual(
            &[
                ("/proj/shared/theme.gr", theme_src),
                ("/proj/shared/nav.gr", nav_src),
                ("/proj/routes/index.gr", good_index),
            ],
            "/proj/routes/index.gr",
        )
        .expect("multi-file UI site should compile cleanly");

        assert_eq!(ok.compilation.mir.ui_glyphs.len(), 1);
        assert_eq!(ok.compilation.mir.ui_glyphs[0].name, "Home");
        assert_eq!(ok.compilation.mir.themes.len(), 1);
        assert_eq!(ok.compilation.mir.stores.len(), 1);
    }

    #[test]
    fn detects_import_cycles_and_validates_import_types() {
        let cyc = compile_virtual(
            &[
                (
                    "/proj/a.gr",
                    "import b from \"./b.gr\"\nquery A { b.B() }\n",
                ),
                (
                    "/proj/b.gr",
                    "import a from \"./a.gr\"\nquery B { a.A() }\n",
                ),
            ],
            "/proj/a.gr",
        )
        .expect_err("import cycle should error");
        assert!(cyc.to_string().contains("import cycle detected"), "{cyc}");

        // Real `import types` validates missing types against the actual file!
        let missing_type = compile_virtual(
            &[
                ("/proj/domain.gr", "struct RealState { n: Int }\n"),
                (
                    "/proj/app.gr",
                    r#"
import types Domain from "./domain.gr"

query Run on Domain::MissingState -> Domain::MissingState {
    core.echo(message: "hi")
}
"#,
                ),
            ],
            "/proj/app.gr",
        )
        .expect_err("missing type in imported domain.gr should fail");
        assert!(
            missing_type
                .to_string()
                .contains("has no exported symbol 'MissingState'"),
            "{missing_type}"
        );

        let valid_type = compile_virtual(
            &[
                ("/proj/domain.gr", "struct RealState { n: Int }\n"),
                (
                    "/proj/app.gr",
                    r#"
import types Domain from "./domain.gr"

query Run on Domain::RealState -> Domain::RealState {
    core.echo(message: "hi")
}
"#,
                ),
            ],
            "/proj/app.gr",
        )
        .expect("real imported type should verify");
        assert_eq!(valid_type.artifact.entrypoint, "Run");
    }

    #[test]
    fn statement_bodies_typecheck_imported_ops_and_errors() {
        let compiled = compile_virtual(
            &[
                (
                    "/proj/lib/math.gr",
                    r#"
error DivideByZero {
    reason: String
}

query SafeDiv(a: Int, b: Int) on Any throws DivideByZero -> Int {
    if b == 0 {
        fail DivideByZero { message: "zero", reason: "zero" }
    }
    return a / b
}
"#,
                ),
                (
                    "/proj/main.gr",
                    r#"
import math from "./lib/math.gr"
import { DivideByZero } from "./lib/math.gr"

query Run on Any throws DivideByZero -> Int {
    let q = math.SafeDiv(a: 10, b: 2)?
    return q
}
"#,
                ),
            ],
            "/proj/main.gr",
        )
        .expect("statement body calling imported op with throws should compile");
        assert_eq!(compiled.artifact.entrypoint, "Run");
    }
}
