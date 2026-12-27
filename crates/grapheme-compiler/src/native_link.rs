//! Multi-file source loading for the self-hosted C99/LLVM emit path.
//!
//! The self-hosted compiler (`compiler/*.gr`) takes already-loaded source
//! strings and uses one flat namespace. This driver loads the user module
//! graph, including embedded `std::` modules, then either rewrites imports so
//! the flat namespace can see them, mangling imported names so overlapping
//! stdlib helpers such as `IsEmpty` do not collide.
//!
//! RFC-0019 Stage 5 dogfoods selected pure `std::` modules from `compiler/*.gr`.
//! [`prepare_bootstrap_sources`] expands that bootstrap closure with the
//! embedded library bytes and applies the same flat-namespace mangling.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::ast::{Definition, ImportKind, Program};
use crate::error::GraphemeError;
use crate::modules::{is_file_import_path, ModuleResolver, StdlibFirstResolver};
use crate::parser;
use crate::stdlib::{is_stdlib_import_path, resolve_stdlib_module};

/// One loaded `.gr` module in a native emit graph.
#[derive(Debug, Clone)]
pub struct LoadedSource {
    pub canonical_id: String,
    pub source: String,
}

/// Loaded module graph for native emit, including resolved file/`std::` edges.
#[derive(Debug, Clone)]
pub struct ModuleGraph {
    /// Dependency order, with the root module last.
    pub modules: Vec<LoadedSource>,
    /// `(from_canonical_id, import_specifier) -> target_canonical_id`.
    pub edges: HashMap<(String, String), String>,
}

/// Load `root_source` and every file / `std::` import reachable from it.
///
/// Returned modules are in dependency order, with the root module last.
pub fn load_module_graph(
    root_source: &str,
    root_id: Option<&str>,
    resolver: Option<Arc<dyn ModuleResolver>>,
) -> Result<ModuleGraph, GraphemeError> {
    let root_program = parser::parse(root_source)?;
    let resolver: Arc<dyn ModuleResolver> = Arc::new(StdlibFirstResolver::new(resolver));
    let root_label = root_id.unwrap_or("<root>").to_string();

    let mut loader = GraphLoader {
        resolver,
        loaded: HashMap::new(),
        topo_order: Vec::new(),
        active_stack: vec![root_label.clone()],
        edges: HashMap::new(),
    };
    loader.load_imports_for(&root_program.imports, root_id, &root_label)?;
    loader.active_stack.pop();

    let mut modules: Vec<LoadedSource> = loader
        .topo_order
        .into_iter()
        .map(|id| loader.loaded.remove(&id).expect("loaded module"))
        .collect();
    modules.push(LoadedSource {
        canonical_id: root_label,
        source: root_source.to_string(),
    });
    Ok(ModuleGraph {
        modules,
        edges: loader.edges,
    })
}

/// Prepare a loaded module graph for `CompileModulesToC` / `CompileModulesToLlvm`.
///
/// The self-hosted checker uses one flat namespace, so this:
/// - keeps root-module names unchanged
/// - mangles imported top-level names so `std::strings` and `std::lists` can
///   both export `IsEmpty` / `Len` without colliding
/// - rewrites named-import aliases and namespace-qualified references to the
///   defining module's flattened names
/// - leaves capability imports unchanged
/// - fails only if a mangled name still collides
pub fn flatten_sources_for_self_hosted(graph: &ModuleGraph) -> Result<Vec<String>, GraphemeError> {
    let modules = &graph.modules;
    if modules.len() == 1
        && parser::parse(&modules[0].source)?
            .imports
            .iter()
            .all(|imp| !is_file_import_path(&imp.path))
    {
        return Ok(vec![modules[0].source.clone()]);
    }

    let mut parsed: Vec<(LoadedSource, Program)> = Vec::new();
    for module in modules {
        let program = parser::parse(&module.source).map_err(|err| {
            GraphemeError::parse_error(format!("in module '{}': {err}", module.canonical_id))
        })?;
        parsed.push((module.clone(), program));
    }

    let root_id = parsed
        .last()
        .map(|(module, _)| module.canonical_id.clone())
        .unwrap_or_default();

    let mut prefixes: HashMap<String, Option<String>> = HashMap::new();
    let mut import_index = 0usize;
    for (module, _) in &parsed {
        if module.canonical_id == root_id {
            prefixes.insert(module.canonical_id.clone(), None);
        } else {
            prefixes.insert(
                module.canonical_id.clone(),
                Some(make_native_module_prefix(
                    import_index,
                    &module.canonical_id,
                )),
            );
            import_index += 1;
        }
    }

    let mut exports_by_id: HashMap<String, HashSet<String>> = HashMap::new();
    let mut types_by_id: HashMap<String, HashSet<String>> = HashMap::new();
    for (module, program) in &parsed {
        exports_by_id.insert(module.canonical_id.clone(), top_level_names(program));
        types_by_id.insert(module.canonical_id.clone(), top_level_type_names(program));
    }

    let mut owners: HashMap<String, String> = HashMap::new();
    for (module, program) in &parsed {
        for name in top_level_names(program) {
            let flat = flatten_symbol_name(&prefixes, &module.canonical_id, &name);
            if let Some(existing) = owners.get(&flat) {
                return Err(GraphemeError::type_error(format!(
                    "native emit name collision: '{flat}' is defined in both '{existing}' and '{}'; rename one definition or compile with the interpreter path",
                    module.canonical_id
                )));
            }
            owners.insert(flat, module.canonical_id.clone());
        }
    }

    let mut flattened = Vec::new();
    for (module, program) in parsed {
        flattened.push(rewrite_module_source(
            &module,
            &program,
            &graph.edges,
            &exports_by_id,
            &types_by_id,
            &prefixes,
        )?);
    }
    Ok(flattened)
}

fn make_native_module_prefix(index: usize, canonical_id: &str) -> String {
    let stem = canonical_id
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(canonical_id)
        .trim_end_matches(".gr");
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

fn flatten_symbol_name(
    prefixes: &HashMap<String, Option<String>>,
    module_id: &str,
    name: &str,
) -> String {
    match prefixes.get(module_id).and_then(|prefix| prefix.as_deref()) {
        Some(prefix) => format!("{prefix}{name}"),
        None => name.to_string(),
    }
}

struct GraphLoader {
    resolver: Arc<dyn ModuleResolver>,
    loaded: HashMap<String, LoadedSource>,
    topo_order: Vec<String>,
    active_stack: Vec<String>,
    edges: HashMap<(String, String), String>,
}

impl GraphLoader {
    fn load_imports_for(
        &mut self,
        imports: &[crate::ast::ImportDecl],
        from_module: Option<&str>,
        from_id: &str,
    ) -> Result<(), GraphemeError> {
        for imp in imports {
            if !is_file_import_path(&imp.path) {
                if matches!(imp.kind, ImportKind::Named) {
                    return Err(GraphemeError::type_error(format!(
                        "named import from '{}' requires a local or project file path ('./', '../', '@/', '*.gr', or reserved stdlib prefix 'std::')",
                        imp.path
                    )));
                }
                continue;
            }
            let target = self.load_module(&imp.path, from_module)?;
            self.edges
                .insert((from_id.to_string(), imp.path.clone()), target);
        }
        Ok(())
    }

    fn load_module(
        &mut self,
        specifier: &str,
        from_module: Option<&str>,
    ) -> Result<String, GraphemeError> {
        let resolved = if is_stdlib_import_path(specifier) {
            crate::stdlib::resolve_stdlib_module(specifier)?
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

        self.active_stack.push(canonical_id.clone());
        self.load_imports_for(&program.imports, Some(&canonical_id), &canonical_id)?;
        self.active_stack.pop();

        self.loaded.insert(
            canonical_id.clone(),
            LoadedSource {
                canonical_id: canonical_id.clone(),
                source: resolved.source,
            },
        );
        self.topo_order.push(canonical_id.clone());
        Ok(canonical_id)
    }
}

fn top_level_names(program: &Program) -> HashSet<String> {
    let mut names = HashSet::new();
    for def in &program.definitions {
        if let Some(name) = definition_name(def) {
            names.insert(name.to_string());
        }
    }
    names
}

fn top_level_type_names(program: &Program) -> HashSet<String> {
    let mut names = HashSet::new();
    for def in &program.definitions {
        match def {
            Definition::Struct(d) => {
                names.insert(d.name.clone());
            }
            Definition::Enum(d) => {
                names.insert(d.name.clone());
            }
            Definition::Error(d) => {
                names.insert(d.name.clone());
            }
            Definition::Contract(d) => {
                names.insert(d.name.clone());
            }
            _ => {}
        }
    }
    names
}

fn definition_name(def: &Definition) -> Option<&str> {
    match def {
        Definition::Query(d) => Some(&d.name),
        Definition::Mutation(d) => Some(&d.name),
        Definition::Task(d) => Some(&d.name),
        Definition::Iterator(d) => Some(&d.name),
        Definition::Subscription(d) => Some(&d.name),
        Definition::Fragment(d) => Some(&d.name),
        Definition::Struct(d) => Some(&d.name),
        Definition::Enum(d) => Some(&d.name),
        Definition::Contract(d) => Some(&d.name),
        Definition::Error(d) => Some(&d.name),
        Definition::StateMachine(d) => Some(&d.name),
        Definition::Store(d) => Some(&d.name),
        Definition::Database(d) => Some(&d.name),
        Definition::Const(d) => Some(&d.name),
        Definition::Theme(d) => Some(&d.name),
        Definition::NamedStyle(d) => Some(&d.name),
        Definition::View(d) => Some(&d.name),
        Definition::Tag(d) => Some(&d.name),
        Definition::Glyph(d) => Some(&d.name),
        Definition::Extension(d) => Some(&d.name),
        Definition::Test(_)
        | Definition::Proof(_)
        | Definition::Sign(_)
        | Definition::Using(_)
        | Definition::Schema(_)
        | Definition::ModuleProposal(_) => None,
    }
}

fn rewrite_module_source(
    module: &LoadedSource,
    program: &Program,
    resolved_ids: &HashMap<(String, String), String>,
    exports_by_id: &HashMap<String, HashSet<String>>,
    types_by_id: &HashMap<String, HashSet<String>>,
    prefixes: &HashMap<String, Option<String>>,
) -> Result<String, GraphemeError> {
    let mut named_rewrites: HashMap<String, String> = HashMap::new();
    let mut namespaces: HashMap<String, HashMap<String, String>> = HashMap::new();

    if prefixes
        .get(&module.canonical_id)
        .and_then(|prefix| prefix.as_ref())
        .is_some()
    {
        for name in top_level_names(program) {
            named_rewrites.insert(
                name.clone(),
                flatten_symbol_name(prefixes, &module.canonical_id, &name),
            );
        }
    }

    for imp in &program.imports {
        if !is_file_import_path(&imp.path) {
            continue;
        }
        let target_id = resolved_ids
            .get(&(module.canonical_id.clone(), imp.path.clone()))
            .ok_or_else(|| {
                GraphemeError::type_error(format!(
                    "cannot flatten import '{}' from '{}'",
                    imp.path, module.canonical_id
                ))
            })?;
        let exports = exports_by_id.get(target_id).cloned().unwrap_or_default();
        match imp.kind {
            ImportKind::Named => {
                for item in &imp.items {
                    if !exports.contains(&item.name) {
                        return Err(GraphemeError::type_error(format!(
                            "module '{}' has no exported definition '{}'",
                            imp.path, item.name
                        )));
                    }
                    let local = item.alias.clone().unwrap_or_else(|| item.name.clone());
                    named_rewrites
                        .insert(local, flatten_symbol_name(prefixes, target_id, &item.name));
                }
            }
            ImportKind::Module | ImportKind::Types => {
                let mut members = HashMap::new();
                for name in exports {
                    members.insert(
                        name.clone(),
                        flatten_symbol_name(prefixes, target_id, &name),
                    );
                }
                namespaces.insert(imp.alias.clone(), members);
            }
        }

        // Imported modules mangle their own type names. A consumer that writes
        // `Program` after importing constructors from that module must resolve
        // to the same flattened type, even when the type itself was not named
        // in the import list. Local definitions win; two imported modules that
        // export the same type name fail closed.
        let local_names = top_level_names(program);
        if let Some(type_names) = types_by_id.get(target_id) {
            for type_name in type_names {
                if local_names.contains(type_name) {
                    continue;
                }
                let mangled = flatten_symbol_name(prefixes, target_id, type_name);
                if let Some(existing) = named_rewrites.get(type_name) {
                    if existing != &mangled {
                        return Err(GraphemeError::type_error(format!(
                            "native emit type collision: '{type_name}' is exported by more than one imported module; import the type explicitly or rename one definition"
                        )));
                    }
                    continue;
                }
                named_rewrites.insert(type_name.clone(), mangled);
            }
        }
    }

    Ok(rewrite_source_identifiers(
        &module.source,
        &named_rewrites,
        &namespaces,
    ))
}

fn rewrite_source_identifiers(
    source: &str,
    named_rewrites: &HashMap<String, String>,
    namespaces: &HashMap<String, HashMap<String, String>>,
) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];

        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() {
                out.push(chars[i]);
                if chars[i] == '\n' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if c == '"' {
            out.push(c);
            i += 1;
            while i < chars.len() {
                out.push(chars[i]);
                if chars[i] == '\\' && i + 1 < chars.len() {
                    out.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if c == '\'' {
            out.push(c);
            i += 1;
            while i < chars.len() {
                out.push(chars[i]);
                if chars[i] == '\\' && i + 1 < chars.len() {
                    out.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if chars[i] == '\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if is_ident_start(c) {
            let start = i;
            i += 1;
            while i < chars.len() && is_ident_continue(chars[i]) {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();

            if let Some(exports) = namespaces.get(&ident) {
                let mut j = i;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                let qualified = if j + 1 < chars.len() && chars[j] == ':' && chars[j + 1] == ':' {
                    Some(("::", j + 2))
                } else if j < chars.len() && chars[j] == '.' {
                    Some((".", j + 1))
                } else {
                    None
                };
                if let Some((_, name_start_raw)) = qualified {
                    let mut name_start = name_start_raw;
                    while name_start < chars.len() && chars[name_start].is_whitespace() {
                        name_start += 1;
                    }
                    if name_start < chars.len() && is_ident_start(chars[name_start]) {
                        let mut name_end = name_start + 1;
                        while name_end < chars.len() && is_ident_continue(chars[name_end]) {
                            name_end += 1;
                        }
                        let member: String = chars[name_start..name_end].iter().collect();
                        if let Some(flat) = exports.get(&member) {
                            out.push_str(flat);
                            i = name_end;
                            continue;
                        }
                    }
                }
            }

            if let Some(original) = named_rewrites.get(&ident) {
                out.push_str(original);
            } else {
                out.push_str(&ident);
            }
            continue;
        }

        out.push(c);
        i += 1;
    }
    out
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Expand a compiler bootstrap module list with every embedded `std::` module
/// those files import, then flatten for the self-hosted checker.
///
/// Compiler modules keep their original top-level names so existing
/// `compiler_cli` entrypoints (`CompileModulesToC`, `CompileModulesToLlvm`,
/// `CompileModulesToMirJson`) stay stable. Imported stdlib modules are loaded
/// only from the embedded library sources — never from a user project tree —
/// and mangled so overlapping helpers such as `IsEmpty` / `Len` cannot collide.
///
/// Returned modules are stdlib first (discovery order), then the original
/// compiler modules in the caller-supplied order. Stage 0, Stage 1, Stage 2,
/// and Stage 3 must compile these exact bytes.
pub fn prepare_bootstrap_sources(
    compiler_modules: &[LoadedSource],
) -> Result<Vec<LoadedSource>, GraphemeError> {
    if compiler_modules.is_empty() {
        return Err(GraphemeError::type_error(
            "bootstrap closure requires at least one compiler module".to_string(),
        ));
    }

    let mut parsed_compiler: Vec<(LoadedSource, Program)> = Vec::new();
    for module in compiler_modules {
        let program = parser::parse(&module.source).map_err(|err| {
            GraphemeError::parse_error(format!("in module '{}': {err}", module.canonical_id))
        })?;
        parsed_compiler.push((module.clone(), program));
    }

    let mut stdlib_modules: Vec<LoadedSource> = Vec::new();
    let mut stdlib_parsed: HashMap<String, Program> = HashMap::new();
    let mut edges: HashMap<(String, String), String> = HashMap::new();
    let mut pending: Vec<String> = Vec::new();

    for (module, program) in &parsed_compiler {
        collect_stdlib_imports(
            &module.canonical_id,
            program,
            &mut pending,
            &mut edges,
            &stdlib_parsed,
        )?;
        collect_compiler_relative_edges(module, program, compiler_modules, &mut edges)?;
    }

    let mut pending_index = 0usize;
    while pending_index < pending.len() {
        let specifier = pending[pending_index].clone();
        pending_index += 1;
        let resolved = resolve_stdlib_module(&specifier)?;
        if stdlib_parsed.contains_key(&resolved.canonical_id) {
            continue;
        }
        let program = parser::parse(&resolved.source).map_err(|err| {
            GraphemeError::parse_error(format!(
                "in imported module '{}': {err}",
                resolved.canonical_id
            ))
        })?;
        collect_stdlib_imports(
            &resolved.canonical_id,
            &program,
            &mut pending,
            &mut edges,
            &stdlib_parsed,
        )?;
        stdlib_parsed.insert(resolved.canonical_id.clone(), program);
        stdlib_modules.push(LoadedSource {
            canonical_id: resolved.canonical_id,
            source: resolved.source,
        });
    }

    let mut prefixes: HashMap<String, Option<String>> = HashMap::new();
    for (index, module) in stdlib_modules.iter().enumerate() {
        prefixes.insert(
            module.canonical_id.clone(),
            Some(make_native_module_prefix(index, &module.canonical_id)),
        );
    }
    for module in compiler_modules {
        prefixes.insert(module.canonical_id.clone(), None);
    }

    let mut exports_by_id: HashMap<String, HashSet<String>> = HashMap::new();
    for module in &stdlib_modules {
        let program = stdlib_parsed
            .get(&module.canonical_id)
            .expect("parsed stdlib module");
        exports_by_id.insert(module.canonical_id.clone(), top_level_names(program));
    }
    for (module, program) in &parsed_compiler {
        exports_by_id.insert(module.canonical_id.clone(), top_level_names(program));
    }

    let mut types_by_id: HashMap<String, HashSet<String>> = HashMap::new();
    for (id, program) in &stdlib_parsed {
        types_by_id.insert(id.clone(), top_level_type_names(program));
    }
    for (module, program) in &parsed_compiler {
        types_by_id.insert(module.canonical_id.clone(), top_level_type_names(program));
    }

    let mut owners: HashMap<String, String> = HashMap::new();
    let mut check_owner = |module_id: &str, name: &str| -> Result<(), GraphemeError> {
        let flat = flatten_symbol_name(&prefixes, module_id, name);
        if let Some(existing) = owners.get(&flat) {
            return Err(GraphemeError::type_error(format!(
                "native emit name collision: '{flat}' is defined in both '{existing}' and '{module_id}'; rename one definition or compile with the interpreter path"
            )));
        }
        owners.insert(flat, module_id.to_string());
        Ok(())
    };
    for module in &stdlib_modules {
        for name in exports_by_id
            .get(&module.canonical_id)
            .into_iter()
            .flatten()
        {
            check_owner(&module.canonical_id, name)?;
        }
    }
    for module in compiler_modules {
        for name in exports_by_id
            .get(&module.canonical_id)
            .into_iter()
            .flatten()
        {
            check_owner(&module.canonical_id, name)?;
        }
    }

    let mut prepared = Vec::new();
    for module in &stdlib_modules {
        let program = stdlib_parsed
            .get(&module.canonical_id)
            .expect("parsed stdlib module");
        prepared.push(LoadedSource {
            canonical_id: module.canonical_id.clone(),
            source: rewrite_module_source(
                module,
                program,
                &edges,
                &exports_by_id,
                &types_by_id,
                &prefixes,
            )?,
        });
    }
    for (module, program) in parsed_compiler {
        prepared.push(LoadedSource {
            canonical_id: module.canonical_id.clone(),
            source: rewrite_module_source(
                &module,
                &program,
                &edges,
                &exports_by_id,
                &types_by_id,
                &prefixes,
            )?,
        });
    }
    Ok(prepared)
}

fn collect_stdlib_imports(
    from_id: &str,
    program: &Program,
    pending: &mut Vec<String>,
    edges: &mut HashMap<(String, String), String>,
    already_loaded: &HashMap<String, Program>,
) -> Result<(), GraphemeError> {
    for imp in &program.imports {
        if !is_stdlib_import_path(&imp.path) {
            continue;
        }
        let resolved = resolve_stdlib_module(&imp.path)?;
        edges.insert(
            (from_id.to_string(), imp.path.clone()),
            resolved.canonical_id.clone(),
        );
        if !already_loaded.contains_key(&resolved.canonical_id) {
            pending.push(imp.path.clone());
        }
    }
    Ok(())
}

fn collect_compiler_relative_edges(
    module: &LoadedSource,
    program: &Program,
    compiler_modules: &[LoadedSource],
    edges: &mut HashMap<(String, String), String>,
) -> Result<(), GraphemeError> {
    for imp in &program.imports {
        if is_stdlib_import_path(&imp.path) || !is_file_import_path(&imp.path) {
            continue;
        }
        let target =
            resolve_compiler_relative_import(&imp.path, compiler_modules).ok_or_else(|| {
                GraphemeError::type_error(format!(
                    "bootstrap closure cannot resolve import '{}' from '{}'",
                    imp.path, module.canonical_id
                ))
            })?;
        edges.insert(
            (module.canonical_id.clone(), imp.path.clone()),
            target.to_string(),
        );
    }
    Ok(())
}

fn resolve_compiler_relative_import<'a>(
    specifier: &str,
    compiler_modules: &'a [LoadedSource],
) -> Option<&'a str> {
    let wanted = specifier
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(specifier)
        .trim_end_matches(".gr");
    compiler_modules.iter().find_map(|module| {
        let stem = module
            .canonical_id
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&module.canonical_id)
            .trim_end_matches(".gr");
        if stem == wanted {
            Some(module.canonical_id.as_str())
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::MemoryModuleResolver;

    #[test]
    fn flatten_rewrites_namespace_and_named_stdlib_imports() {
        let root = r#"
import strings from "std::strings"
import { Contains as Has } from "std::strings"

query Main() -> Bool {
    return strings.StartsWith(s: "grapheme", prefix: "graph") && Has(s: "abcd", needle: "bc")
}
"#;
        let graph = load_module_graph(root, Some("main.gr"), None).expect("load graph");
        assert!(graph
            .modules
            .iter()
            .any(|m| m.canonical_id == "stdlib/strings.gr"));
        let flat = flatten_sources_for_self_hosted(&graph).expect("flatten");
        let joined = flat.join("\n");
        assert!(joined.contains("StartsWith(s: \"grapheme\""));
        assert!(joined.contains("Contains(s: \"abcd\""));
        assert!(!joined.contains("strings.StartsWith"));
        assert!(!joined.contains("Has(s:"));
    }

    #[test]
    fn flatten_mangles_overlapping_stdlib_helper_names() {
        let root = r#"
import { IsEmpty as StringEmpty } from "std::strings"
import { IsEmpty as ListEmpty } from "std::lists"
import { IsEmpty as MapEmpty } from "std::maps"

query Main() -> Bool {
    let m: Map<String, Int> = Map {}
    return StringEmpty(s: "") && ListEmpty(items: [1]) == false && MapEmpty(m: m)
}
"#;
        let graph = load_module_graph(root, Some("main.gr"), None).expect("load graph");
        let flat = flatten_sources_for_self_hosted(&graph).expect("flatten overlapping names");
        let joined = flat.join("\n");
        assert!(joined.contains("query __m"));
        assert!(joined.contains("IsEmpty"));
        assert!(!joined.contains("StringEmpty("));
        assert!(!joined.contains("ListEmpty("));
        assert!(!joined.contains("MapEmpty("));
    }

    #[test]
    fn flatten_mangles_imported_names_that_would_otherwise_collide() {
        let mut resolver = MemoryModuleResolver::new();
        resolver.insert(
            "/proj/helper.gr",
            "query StartsWith(s: String, prefix: String) -> Bool { return false }\n",
        );
        let root = r#"
import { StartsWith as LibStartsWith } from "std::strings"
import { StartsWith } from "./helper.gr"

query Main() -> Bool {
    return LibStartsWith(s: "a", prefix: "a") && StartsWith(s: "a", prefix: "a")
}
"#;
        let graph = load_module_graph(root, Some("/proj/main.gr"), Some(Arc::new(resolver)))
            .expect("load graph");
        let flat =
            flatten_sources_for_self_hosted(&graph).expect("mangled names should not collide");
        let joined = flat.join("\n");
        assert!(!joined.contains("LibStartsWith("));
        assert!(joined.contains("StartsWith(s: \"a\""));
    }

    #[test]
    fn flatten_rewrites_imported_struct_types_without_explicit_type_import() {
        let mut resolver = MemoryModuleResolver::new();
        resolver.insert(
            "/proj/ir.gr",
            "struct Program { entry: String }\nquery NewProgram(entry: String) -> Program { return Program { entry: entry } }\n",
        );
        let root = r#"
import { NewProgram } from "./ir.gr"

query UseProgram(prog: Program) -> String {
    return prog.entry
}

query Main() -> String {
    return UseProgram(prog: NewProgram(entry: "start"))
}
"#;
        let graph = load_module_graph(root, Some("/proj/main.gr"), Some(Arc::new(resolver)))
            .expect("load graph");
        let flat = flatten_sources_for_self_hosted(&graph).expect("flatten imported struct");
        let joined = flat.join("\n");
        assert!(
            joined.contains("struct __m") && joined.contains("Program"),
            "imported struct should be mangled, got:\n{joined}"
        );
        assert!(
            joined.contains("prog: __m") && joined.contains("Program"),
            "consumer signature should use the mangled imported struct, got:\n{joined}"
        );
        assert!(
            !joined.contains("prog: Program"),
            "unmangled Program in the consumer would collide with the imported struct, got:\n{joined}"
        );
    }

    #[test]
    fn prepare_bootstrap_sources_loads_embedded_stdlib_and_mangles_collisions() {
        let types = LoadedSource {
            canonical_id: "compiler/types.gr".to_string(),
            source: r#"
import { EndsWith } from "std::strings"
query StrEndsWith(s: String, suffix: String) -> Bool {
    return EndsWith(s: s, suffix: suffix)
}
"#
            .to_string(),
        };
        let ownership = LoadedSource {
            canonical_id: "compiler/ownership.gr".to_string(),
            source: r#"
import { Contains } from "std::lists"
query ContainsStr(items: [String], target: String) -> Bool {
    return Contains(items: items, target: target)
}
"#
            .to_string(),
        };
        let llvm = LoadedSource {
            canonical_id: "compiler/llvm.gr".to_string(),
            source: r#"
import { GetOr } from "std::maps"
query Lookup(sizes: Map<String, Int>, n: String) -> Int {
    return GetOr(m: sizes, key: n, fallback: 8)
}
"#
            .to_string(),
        };

        let prepared =
            prepare_bootstrap_sources(&[types, ownership, llvm]).expect("prepare bootstrap");
        let ids: Vec<&str> = prepared.iter().map(|m| m.canonical_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "stdlib/strings.gr",
                "stdlib/lists.gr",
                "stdlib/maps.gr",
                "compiler/types.gr",
                "compiler/ownership.gr",
                "compiler/llvm.gr",
            ]
        );

        let joined = prepared
            .iter()
            .map(|m| m.source.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("query __m"));
        assert!(joined.contains("IsEmpty"));
        assert!(!joined.contains("return EndsWith("));
        assert!(!joined.contains("return Contains("));
        assert!(!joined.contains("return GetOr("));
        assert!(joined.contains("query StrEndsWith"));
        assert!(joined.contains("query ContainsStr"));
        assert!(joined.contains("query Lookup"));
    }
}
