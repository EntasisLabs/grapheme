//! Declarative syntax extension catalog, `syntax.gr` parser, and precheck gate
//! (RFC-0021 Phase 1).
//!
//! External capabilities and local projects declare domain syntax in `syntax.gr`
//! (`syntax` and `block` declarations), compiled and prechecked into a portable,
//! data-only [`SyntaxCatalog`] (`grapheme-syntax/1`). Core parsing, precheck
//! validation, and LSP tooling operate purely on this data with zero user code
//! execution.

use std::collections::{BTreeMap, BTreeSet};

use pest::Parser;
use pest::iterators::Pair;
use pest_derive::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};

use crate::error::{CompilerError, SourceSpan};

/// Schema identifier for a compiled declarative syntax catalog (`syntax.catalog.json`).
pub const SYNTAX_CATALOG_SCHEMA: &str = "grapheme-syntax/1";

/// Authoritative core Grapheme keywords that cannot be claimed by `syntax <kw>` (`SYN001`).
///
/// Shared as a single source of truth for compiler prechecks and LSP keyword tables.
pub const CORE_KEYWORDS: &[&str] = &[
    "import",
    "from",
    "glyph",
    "query",
    "mutation",
    "task",
    "iterator",
    "node",
    "fragment",
    "subscription",
    "test",
    "proof",
    "contract",
    "sign",
    "struct",
    "error",
    "enum",
    "state_machine",
    "state",
    "singleton",
    "transient",
    "database",
    "const",
    "theme",
    "style",
    "view",
    "tag",
    "schema",
    "module",
    "propose",
    "if",
    "then",
    "else",
    "for",
    "in",
    "while",
    "loop",
    "break",
    "continue",
    "match",
    "let",
    "return",
    "fail",
    "as",
    "is",
    "mut",
    "move",
    "ref",
    "throws",
    "assert",
    "true",
    "false",
    "None",
    "null",
    "private",
    "derive",
    "transition",
    "terminal",
    "apply",
    "relation",
    "join",
    "left",
    "where",
    "order",
    "by",
    "take",
    "skip",
    "select",
    "insert",
    "update",
    "delete",
    "returning",
    "set",
    "when",
    "mock",
    "deny",
    "given",
    "run",
    "forall",
    "fuzz",
    "invariant",
    "requires",
    "ensures",
    "pure",
    "forbids",
    "allows_only",
    "never_throws",
    "throws_only",
    "terminates",
    "reachable",
    "never",
    "no_dead_states",
    "all_transitions_valid",
];

/// Reserved keywords protected for future core language evolution (`SYN002`).
pub const FUTURE_RESERVED_KEYWORDS: &[&str] = &[
    "syntax",
    "block",
    "clause",
    "prop",
    "macro",
    "comptime",
    "fn",
    "impl",
    "trait",
    "async",
    "await",
    "mod",
    "pub",
    "export",
    "class",
    "interface",
    "type",
    "types",
    "using",
    "on",
    "header",
    "map",
    "unique",
    "exhaustive",
    "required",
    "at_most_one",
    "verify",
    "with",
];

/// Soft contextual words that trigger a non-blocking `SYNW01` warning when used as
/// a head or clause keyword.
pub const SOFT_CONTEXTUAL_KEYWORDS: &[&str] = &[
    "style", "theme", "expose", "slot", "table", "key", "below", "dark",
];

/// Structural delimiters forbidden as glue tokens in clause patterns (`SYN006`).
pub const FORBIDDEN_GLUE_TOKENS: &[&str] = &[
    "{", "}", "(", ")", "[", "]", ";", ",", "\"", "'", "//", "@", "$",
];

/// True when `word` is a core Grapheme keyword (`SYN001`).
pub fn is_core_keyword(word: &str) -> bool {
    CORE_KEYWORDS.contains(&word)
}

/// True when `word` is reserved for future Grapheme evolution (`SYN002`).
pub fn is_future_reserved_keyword(word: &str) -> bool {
    FUTURE_RESERVED_KEYWORDS.contains(&word)
}

/// True when `word` overlaps a soft contextual keyword (`SYNW01`).
pub fn is_soft_contextual_keyword(word: &str) -> bool {
    SOFT_CONTEXTUAL_KEYWORDS.contains(&word)
}

/// True when `token` is a forbidden structural delimiter glue token (`SYN006`).
pub fn is_forbidden_glue_token(token: &str) -> bool {
    FORBIDDEN_GLUE_TOKENS.contains(&token)
}

#[derive(Parser)]
#[grammar = "syntax_grammar.pest"]
struct SyntaxSchemaParser;

/// Diagnostic severity for `syntax.gr` precheck reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyntaxSeverity {
    Error,
    Warning,
}

/// Structured precheck diagnostic emitted for `syntax.gr` and `SyntaxCatalog` validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxDiagnostic {
    pub severity: SyntaxSeverity,
    /// Stable diagnostic code (`SYN001`–`SYN008`, `SYNW01`–`SYNW04`).
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl SyntaxDiagnostic {
    fn error(code: &str, message: impl Into<String>, span: Option<SourceSpan>) -> Self {
        Self {
            severity: SyntaxSeverity::Error,
            code: code.to_string(),
            message: message.into(),
            span,
            hint: None,
        }
    }

    fn warning(code: &str, message: impl Into<String>, span: Option<SourceSpan>) -> Self {
        Self {
            severity: SyntaxSeverity::Warning,
            code: code.to_string(),
            message: message.into(),
            span,
            hint: None,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Result of running the RFC-0021 precheck gate on a [`SyntaxCatalog`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyntaxPrecheckReport {
    pub errors: Vec<SyntaxDiagnostic>,
    pub warnings: Vec<SyntaxDiagnostic>,
}

impl SyntaxPrecheckReport {
    /// True when no hard precheck errors (`SYN001`–`SYN008`) were found.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Convert the first hard error into a [`CompilerError`], preserving its span.
    pub fn into_compiler_error(&self) -> Option<CompilerError> {
        let first = self.errors.first()?;
        let text = format!("[{}] {}", first.code, first.message);
        Some(match first.span {
            Some(span) => CompilerError::type_error_at(text, span),
            None => CompilerError::type_error(text),
        })
    }
}

/// Output of compiling and prechecking a `syntax.gr` source document.
#[derive(Debug, Clone, PartialEq)]
pub struct SyntaxCompileOutput {
    pub catalog: SyntaxCatalog,
    pub warnings: Vec<SyntaxDiagnostic>,
}

/// Detailed failure from [`SyntaxCatalog::compile_source_detailed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxCompileFailure {
    pub errors: Vec<SyntaxDiagnostic>,
    pub warnings: Vec<SyntaxDiagnostic>,
}

impl SyntaxCompileFailure {
    /// Convert the first error into a [`CompilerError`].
    pub fn into_compiler_error(&self) -> CompilerError {
        if let Some(first) = self.errors.first() {
            let text = format!("[{}] {}", first.code, first.message);
            if first.code == "SYN000" {
                match first.span {
                    Some(span) => CompilerError::parse_error_at(text, span),
                    None => CompilerError::parse_error(text),
                }
            } else {
                match first.span {
                    Some(span) => CompilerError::type_error_at(text, span),
                    None => CompilerError::type_error(text),
                }
            }
        } else {
            CompilerError::type_error("syntax.gr precheck failed")
        }
    }
}

/// Scalar constant declared in `syntax.gr` (e.g., `const HTTP_MAX = 599`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SyntaxConstValue {
    String(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

/// Core Grapheme declaration kinds allowed as `on <Target>` in `syntax.gr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SyntaxTargetKind {
    Store,
    Database,
    Struct,
    Enum,
    Error,
    StateMachine,
    View,
    Module,
}

impl SyntaxTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Store => "Store",
            Self::Database => "Database",
            Self::Struct => "Struct",
            Self::Enum => "Enum",
            Self::Error => "Error",
            Self::StateMachine => "StateMachine",
            Self::View => "View",
            Self::Module => "Module",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "Store" => Some(Self::Store),
            "Database" => Some(Self::Database),
            "Struct" => Some(Self::Struct),
            "Enum" => Some(Self::Enum),
            "Error" => Some(Self::Error),
            "StateMachine" => Some(Self::StateMachine),
            "View" => Some(Self::View),
            "Module" => Some(Self::Module),
            _ => None,
        }
    }
}

/// `on <Target>` declaration attached to a `syntax` definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxTargetSpec {
    pub required: bool,
    pub kinds: Vec<SyntaxTargetKind>,
    pub span: Option<SourceSpan>,
}

/// Core symbol kinds referenceable by typed symbol slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SyntaxSymbolKind {
    Query,
    Mutation,
    Task,
    Struct,
    Enum,
    Error,
    Store,
    Database,
    View,
    StateMachine,
}

impl SyntaxSymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "Query",
            Self::Mutation => "Mutation",
            Self::Task => "Task",
            Self::Struct => "Struct",
            Self::Enum => "Enum",
            Self::Error => "Error",
            Self::Store => "Store",
            Self::Database => "Database",
            Self::View => "View",
            Self::StateMachine => "StateMachine",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "Query" => Some(Self::Query),
            "Mutation" => Some(Self::Mutation),
            "Task" => Some(Self::Task),
            "Struct" => Some(Self::Struct),
            "Enum" => Some(Self::Enum),
            "Error" => Some(Self::Error),
            "Store" => Some(Self::Store),
            "Database" => Some(Self::Database),
            "View" => Some(Self::View),
            "StateMachine" => Some(Self::StateMachine),
            _ => None,
        }
    }

    /// True for callable operation kinds that expose declared parameters (`Param(op)`).
    pub fn is_operation(self) -> bool {
        matches!(self, Self::Query | Self::Mutation | Self::Task)
    }

    /// True for algebraic types that expose named variants (`Variant(err)`).
    pub fn is_variant_container(self) -> bool {
        matches!(self, Self::Enum | Self::Error)
    }
}

/// Scoping rule for symbol slots inside a `syntax` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolScope {
    /// Scoped to the enclosing `on <Target>` container.
    Target,
    /// Unscoped / resolved against all declarations in scope.
    Any,
}

/// One branch of a prefix-typed enum union (e.g. `path.<Ident>` or `body`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefixedEnumBranch {
    /// Bare keyword branch (`body`).
    Variant(String),
    /// Prefix + dotted tail branch (`path.<Ident>`).
    Prefixed { prefix: String, tail: String },
}

impl PrefixedEnumBranch {
    /// Leading token identifier for collision and shadowing checks.
    pub fn head_name(&self) -> &str {
        match self {
            Self::Variant(v) => v,
            Self::Prefixed { prefix, .. } => prefix,
        }
    }
}

/// Locked v1 slot types supported in `syntax.gr` and `grapheme-syntax/1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotType {
    String,
    Int,
    IntRange {
        min: i64,
        max: i64,
    },
    Float,
    Bool,
    Ident,
    Path,
    Call,
    Enum(Vec<String>),
    PrefixedEnum(Vec<PrefixedEnumBranch>),
    Symbol {
        kinds: Vec<SyntaxSymbolKind>,
        scope: SymbolScope,
    },
    ParamOf(String),
    VariantOf(String),
    Union(Vec<SlotType>),
}

/// One token or typed capture inside a `clause` pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternItem {
    Slot {
        name: String,
        ty: SlotType,
        optional: bool,
        span: Option<SourceSpan>,
    },
    Glue {
        token: String,
        span: Option<SourceSpan>,
    },
}

/// Optional or required header modifier on a `syntax` definition (`header at <base_path: String>?`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderSpec {
    pub keyword: String,
    pub name: String,
    pub ty: SlotType,
    pub optional: bool,
    pub span: Option<SourceSpan>,
}

/// One keyword-dispatched clause inside a `syntax` or `block` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClauseSpec {
    pub keyword: String,
    pub pattern: Vec<PatternItem>,
    pub block: Option<String>,
    pub block_optional: bool,
    pub span: Option<SourceSpan>,
}

/// One key-value property inside a `syntax` or `block` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropSpec {
    pub name: String,
    pub ty: SlotType,
    pub optional: bool,
    pub span: Option<SourceSpan>,
}

/// Mapping rule (`map <key> => <value>`) for a dedicated mapping block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntrySpec {
    pub key_name: String,
    pub key_ty: SlotType,
    pub key_optional: bool,
    pub key_span: Option<SourceSpan>,
    pub value_name: String,
    pub value_ty: SlotType,
    pub value_optional: bool,
    pub value_span: Option<SourceSpan>,
    pub span: Option<SourceSpan>,
}

/// Declarative constraint on a `syntax` or `block` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstraintSpec {
    Unique {
        fields: Vec<String>,
        span: Option<SourceSpan>,
    },
    Exhaustive {
        span: Option<SourceSpan>,
    },
    Required {
        member: String,
        span: Option<SourceSpan>,
    },
    AtMostOne {
        member: String,
        span: Option<SourceSpan>,
    },
}

/// Body schema shared by top-level `syntax` definitions and named `block` definitions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockSpec {
    pub clauses: Vec<ClauseSpec>,
    pub props: Vec<PropSpec>,
    pub map: Option<MapEntrySpec>,
    /// Extra `map` rules captured during parsing so precheck can emit `SYN004`.
    extra_maps: Vec<SourceSpan>,
    pub constraints: Vec<ConstraintSpec>,
    pub span: Option<SourceSpan>,
}

/// Top-level `syntax <keyword> ... { ... }` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxSpec {
    pub keyword: String,
    pub target: Option<SyntaxTargetSpec>,
    pub headers: Vec<HeaderSpec>,
    pub body: BlockSpec,
    pub verify: Option<String>,
    pub span: Option<SourceSpan>,
}

/// Merged, prechecked collection of declarative syntax definitions (`grapheme-syntax/1`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyntaxCatalog {
    syntaxes: BTreeMap<String, SyntaxSpec>,
    blocks: BTreeMap<String, BlockSpec>,
    consts: BTreeMap<String, SyntaxConstValue>,
}

impl SyntaxCatalog {
    /// An empty syntax catalog (no mounted extensions).
    pub fn empty() -> Self {
        Self::default()
    }

    /// True when no syntax definitions are registered.
    pub fn is_empty(&self) -> bool {
        self.syntaxes.is_empty()
    }

    /// Look up a top-level syntax declaration by its head keyword.
    pub fn syntax(&self, keyword: &str) -> Option<&SyntaxSpec> {
        self.syntaxes.get(keyword)
    }

    /// Look up a named reusable block schema.
    pub fn block(&self, name: &str) -> Option<&BlockSpec> {
        self.blocks.get(name)
    }

    /// All registered top-level syntax specifications in deterministic order.
    pub fn syntaxes(&self) -> &BTreeMap<String, SyntaxSpec> {
        &self.syntaxes
    }

    /// All registered named block schemas in deterministic order.
    pub fn blocks(&self) -> &BTreeMap<String, BlockSpec> {
        &self.blocks
    }

    /// Scalar constants declared in `syntax.gr`.
    pub fn consts(&self) -> &BTreeMap<String, SyntaxConstValue> {
        &self.consts
    }

    /// Iterator over registered top-level head keywords.
    pub fn syntax_keywords(&self) -> impl Iterator<Item = &str> {
        self.syntaxes.keys().map(String::as_str)
    }

    /// Parse and precheck a `syntax.gr` source string, returning the catalog and
    /// any non-blocking lint warnings (`SYNW01`–`SYNW04`), or a [`CompilerError`]
    /// on parse or precheck failure.
    pub fn compile_source(source: &str) -> Result<SyntaxCompileOutput, CompilerError> {
        Self::compile_source_detailed(source).map_err(|f| f.into_compiler_error())
    }

    /// Parse and precheck a `syntax.gr` source string, returning all structured
    /// diagnostics (useful for LSP squiggles inside `syntax.gr` and test assertions).
    pub fn compile_source_detailed(
        source: &str,
    ) -> Result<SyntaxCompileOutput, SyntaxCompileFailure> {
        let parsed = match parse_syntax_source(source) {
            Ok(p) => p,
            Err(err) => {
                return Err(SyntaxCompileFailure {
                    errors: vec![err],
                    warnings: Vec::new(),
                });
            }
        };

        let mut report = parsed.parse_diagnostics;
        let catalog_report = parsed.catalog.precheck();
        report.errors.extend(catalog_report.errors);
        report.warnings.extend(catalog_report.warnings);

        if !report.is_ok() {
            return Err(SyntaxCompileFailure {
                errors: report.errors,
                warnings: report.warnings,
            });
        }

        Ok(SyntaxCompileOutput {
            catalog: parsed.catalog,
            warnings: report.warnings,
        })
    }

    /// Parse a `grapheme-syntax/1` JSON document, or extract an inline catalog
    /// from a `grapheme.capability/v1` manifest (`compiler.syntax_catalog`).
    ///
    /// Capability manifests that only name a catalog path, or that omit syntax
    /// fields entirely, return a clear error instead of an empty catalog.
    pub fn parse_json(raw: &str) -> Result<Self, CompilerError> {
        let doc: JsonValue = serde_json::from_str(raw).map_err(|err| {
            CompilerError::type_error(format!("invalid syntax catalog JSON: {err}"))
        })?;
        Self::from_json_value(&doc)
    }

    /// Parse from a decoded JSON document and verify via the precheck gate.
    pub fn from_json_value(doc: &JsonValue) -> Result<Self, CompilerError> {
        let obj = doc.as_object().ok_or_else(|| {
            CompilerError::type_error("syntax catalog document must be a JSON object")
        })?;

        if looks_like_capability_manifest(obj) {
            return Self::from_capability_manifest(obj);
        }

        Self::from_catalog_object(obj)
    }

    fn from_capability_manifest(obj: &Map<String, JsonValue>) -> Result<Self, CompilerError> {
        if let Some(schema) = obj.get("$schema") {
            let schema = schema.as_str().ok_or_else(|| {
                CompilerError::type_error("capability manifest '$schema' must be a string")
            })?;
            if schema != crate::capability_catalog::CAPABILITY_MANIFEST_SCHEMA
                && schema != SYNTAX_CATALOG_SCHEMA
            {
                return Err(CompilerError::type_error(format!(
                    "unsupported capability manifest schema '{schema}'; expected '{}'",
                    crate::capability_catalog::CAPABILITY_MANIFEST_SCHEMA
                )));
            }
        }

        let compiler = obj.get("compiler").ok_or_else(|| {
            CompilerError::type_error(
                "capability manifest is missing 'compiler'; RFC-0021 §3.1 requires compiler.syntax_catalog",
            )
        })?;
        let compiler_obj = compiler.as_object().ok_or_else(|| {
            CompilerError::type_error("capability manifest 'compiler' field must be an object")
        })?;

        if compiler_obj.contains_key("syntax") && !compiler_obj.contains_key("syntax_catalog") {
            return Err(CompilerError::type_error(
                "capability manifest uses 'compiler.syntax'; RFC-0021 §3.1 requires 'compiler.syntax_catalog'",
            ));
        }

        match compiler_obj.get("syntax_catalog") {
            Some(JsonValue::Object(catalog_obj)) => Self::from_catalog_object(catalog_obj),
            Some(JsonValue::String(path)) => Err(CompilerError::type_error(format!(
                "capability manifest compiler.syntax_catalog is a path '{path}'; load the catalog file instead of passing the manifest to SyntaxCatalog::parse_json"
            ))),
            Some(_) => Err(CompilerError::type_error(
                "capability manifest compiler.syntax_catalog must be a catalog object or a file path string",
            )),
            None if compiler_obj.contains_key("syntax_source") => Err(CompilerError::type_error(
                "capability manifest declares compiler.syntax_source but no compiler.syntax_catalog; compile syntax.gr before loading the catalog",
            )),
            None => Err(CompilerError::type_error(
                "capability manifest does not contain compiler.syntax_catalog",
            )),
        }
    }

    fn from_catalog_object(obj: &Map<String, JsonValue>) -> Result<Self, CompilerError> {
        reject_unknown_fields(
            obj,
            &["$schema", "syntaxes", "blocks", "consts"],
            "syntax catalog",
        )?;

        match obj.get("$schema") {
            Some(schema_val) => {
                let schema = schema_val.as_str().ok_or_else(|| {
                    CompilerError::type_error("syntax catalog '$schema' must be a string")
                })?;
                if schema != SYNTAX_CATALOG_SCHEMA {
                    return Err(CompilerError::type_error(format!(
                        "unsupported syntax catalog schema '{schema}'; expected '{SYNTAX_CATALOG_SCHEMA}'"
                    )));
                }
            }
            None => {
                return Err(CompilerError::type_error(format!(
                    "syntax catalog is missing '$schema'; expected '{SYNTAX_CATALOG_SCHEMA}'"
                )));
            }
        }

        let mut catalog = Self::empty();

        if let Some(consts_val) = obj.get("consts") {
            let consts_obj = consts_val.as_object().ok_or_else(|| {
                CompilerError::type_error("syntax catalog 'consts' must be a JSON object")
            })?;
            for (k, v) in consts_obj {
                require_ident(k, "syntax catalog const name")?;
                let cv = parse_const_json(v, k)?;
                catalog.consts.insert(k.clone(), cv);
            }
        }

        if let Some(blocks_val) = obj.get("blocks") {
            let blocks_obj = blocks_val.as_object().ok_or_else(|| {
                CompilerError::type_error("syntax catalog 'blocks' must be a JSON object")
            })?;
            for (name, block_val) in blocks_obj {
                require_ident(name, "syntax catalog block name")?;
                let block = parse_block_json(block_val, name)?;
                catalog.blocks.insert(name.clone(), block);
            }
        }

        let syntaxes_val = obj.get("syntaxes").ok_or_else(|| {
            CompilerError::type_error("syntax catalog is missing 'syntaxes' array")
        })?;
        let arr = syntaxes_val.as_array().ok_or_else(|| {
            CompilerError::type_error("syntax catalog 'syntaxes' must be a JSON array")
        })?;
        for (idx, item) in arr.iter().enumerate() {
            let spec = parse_syntax_json(item, idx)?;
            if catalog.syntaxes.contains_key(&spec.keyword) {
                return Err(CompilerError::type_error(format!(
                    "[SYN003] duplicate syntax registration for keyword '{}'",
                    spec.keyword
                )));
            }
            catalog.syntaxes.insert(spec.keyword.clone(), spec);
        }

        let report = catalog.precheck();
        if let Some(err) = report.into_compiler_error() {
            return Err(err);
        }

        Ok(catalog)
    }

    /// Serialize this catalog into deterministic `grapheme-syntax/1` JSON.
    pub fn to_json_value(&self) -> JsonValue {
        let mut root = Map::new();
        root.insert(
            "$schema".to_string(),
            JsonValue::String(SYNTAX_CATALOG_SCHEMA.to_string()),
        );

        let syntaxes: Vec<JsonValue> = self.syntaxes.values().map(syntax_to_json).collect();
        root.insert("syntaxes".to_string(), JsonValue::Array(syntaxes));

        if !self.blocks.is_empty() {
            let mut blocks_map = Map::new();
            for (name, block) in &self.blocks {
                blocks_map.insert(name.clone(), block_to_json(block));
            }
            root.insert("blocks".to_string(), JsonValue::Object(blocks_map));
        }

        if !self.consts.is_empty() {
            let mut consts_map = Map::new();
            for (name, val) in &self.consts {
                consts_map.insert(name.clone(), const_to_json(val));
            }
            root.insert("consts".to_string(), JsonValue::Object(consts_map));
        }

        JsonValue::Object(root)
    }

    /// Serialize this catalog into pretty-printed `grapheme-syntax/1` JSON.
    pub fn to_json_pretty(&self) -> Result<String, CompilerError> {
        serde_json::to_string_pretty(&self.to_json_value()).map_err(|err| {
            CompilerError::ArtifactEmitError(format!("failed to serialize syntax catalog: {err}"))
        })
    }

    /// Merge another catalog into `self`, failing closed (`SYN003`) on conflicting
    /// head keywords or conflicting block schemas.
    pub fn merge(&mut self, other: &Self) -> Result<(), CompilerError> {
        // Check all conflicts before mutating so a failed merge leaves `self` intact.
        for (kw, spec) in &other.syntaxes {
            if let Some(existing) = self.syntaxes.get(kw)
                && !syntax_semantically_eq(existing, spec)
            {
                return Err(CompilerError::type_error(format!(
                    "[SYN003] conflicting syntax registration for head keyword '{kw}' across capabilities"
                )));
            }
        }
        for (name, block) in &other.blocks {
            if let Some(existing) = self.blocks.get(name)
                && !block_semantically_eq(existing, block)
            {
                return Err(CompilerError::type_error(format!(
                    "[SYN003] conflicting block schema registration for '{name}' across capabilities"
                )));
            }
        }
        for (name, val) in &other.consts {
            if let Some(existing) = self.consts.get(name)
                && existing != val
            {
                return Err(CompilerError::type_error(format!(
                    "[SYN003] conflicting const '{name}' across capabilities"
                )));
            }
        }

        let mut merged = self.clone();
        for (kw, spec) in &other.syntaxes {
            merged
                .syntaxes
                .entry(kw.clone())
                .or_insert_with(|| spec.clone());
        }
        for (name, block) in &other.blocks {
            merged
                .blocks
                .entry(name.clone())
                .or_insert_with(|| block.clone());
        }
        for (name, val) in &other.consts {
            merged
                .consts
                .entry(name.clone())
                .or_insert_with(|| val.clone());
        }

        let report = merged.precheck();
        if let Some(err) = report.into_compiler_error() {
            return Err(err);
        }
        *self = merged;
        Ok(())
    }

    /// Run the RFC-0021 Section 4 precheck gate (`SYN001`–`SYN008` and `SYNW01`–`SYNW04`).
    pub fn precheck(&self) -> SyntaxPrecheckReport {
        let mut report = SyntaxPrecheckReport::default();

        // Check each block's local structural/LL(1) invariants once.
        let mut referenced_blocks: BTreeSet<String> = BTreeSet::new();

        for syntax in self.syntaxes.values() {
            precheck_syntax(syntax, &self.blocks, &mut referenced_blocks, &mut report);
        }

        // Also validate any unreferenced/orphan blocks so authoring errors surface early.
        for (name, block) in &self.blocks {
            if !referenced_blocks.contains(name) {
                let empty_env = BTreeMap::new();
                let mut visited = BTreeSet::new();
                let mut uses_target = false;
                precheck_block(
                    name,
                    block,
                    &self.blocks,
                    &empty_env,
                    false,
                    &mut visited,
                    &mut uses_target,
                    &mut report,
                );
            }
        }

        report
    }
}

// ── Precheck Gate Implementation ─────────────────────────────

fn precheck_syntax(
    syntax: &SyntaxSpec,
    blocks: &BTreeMap<String, BlockSpec>,
    referenced_blocks: &mut BTreeSet<String>,
    report: &mut SyntaxPrecheckReport,
) {
    let kw = syntax.keyword.as_str();

    // SYN001: Core keyword collision.
    if is_core_keyword(kw) {
        report.errors.push(
            SyntaxDiagnostic::error(
                "SYN001",
                format!("syntax keyword '{kw}' collides with core Grapheme keyword '{kw}'"),
                syntax.span,
            )
            .with_hint("choose a non-core head keyword in syntax.gr"),
        );
    } else if is_future_reserved_keyword(kw) {
        // SYN002: Future-reserved keyword collision.
        report.errors.push(
            SyntaxDiagnostic::error(
                "SYN002",
                format!("syntax keyword '{kw}' is reserved for future Grapheme evolution"),
                syntax.span,
            )
            .with_hint("choose a different head keyword not on the reserved list"),
        );
    } else if is_soft_contextual_keyword(kw) {
        // SYNW01: Soft contextual overlap on head keyword.
        report.warnings.push(
            SyntaxDiagnostic::warning(
                "SYNW01",
                format!("syntax keyword '{kw}' overlaps contextual Grapheme keyword '{kw}'"),
                syntax.span,
            )
            .with_hint(
                "allowed, but consider a more distinct head keyword to avoid reader confusion",
            ),
        );
    }

    // SYNW02: Head keyword naming convention (lowercase ASCII snake_case).
    if !is_lowercase_snake_case(kw) {
        report.warnings.push(
            SyntaxDiagnostic::warning(
                "SYNW02",
                format!(
                    "syntax keyword '{kw}' does not follow lowercase ASCII naming convention ([a-z][a-z0-9_]*)"
                ),
                syntax.span,
            ),
        );
    }

    // Check headers: SYN004(d) duplicate header keywords, SYN008 duplicate header slot names.
    let mut header_keywords = BTreeSet::new();
    let mut header_slot_names = BTreeSet::new();
    let mut root_env: BTreeMap<String, SlotType> = BTreeMap::new();

    for header in &syntax.headers {
        if !header_keywords.insert(header.keyword.clone()) {
            report.errors.push(SyntaxDiagnostic::error(
                "SYN004",
                format!(
                    "duplicate header modifier '{}' in syntax '{}'",
                    header.keyword, syntax.keyword
                ),
                header.span,
            ));
        }
        if !header_slot_names.insert(header.name.clone()) {
            report.errors.push(SyntaxDiagnostic::error(
                "SYN008",
                format!(
                    "duplicate header slot name '{}' in syntax '{}'",
                    header.name, syntax.keyword
                ),
                header.span,
            ));
        }
        precheck_slot_type(&header.ty, &header.name, &root_env, header.span, report);
        root_env.insert(header.name.clone(), header.ty.clone());
    }

    let has_target = syntax
        .target
        .as_ref()
        .is_some_and(target_spec_owns_operations);
    let mut visited = BTreeSet::new();
    let mut uses_target_scoped_symbol = false;

    precheck_block_with_tracking(
        &format!("syntax {}", syntax.keyword),
        &syntax.body,
        blocks,
        &root_env,
        has_target,
        &mut visited,
        referenced_blocks,
        &mut uses_target_scoped_symbol,
        report,
    );

    // SYNW04: Unused target binding.
    if has_target && !uses_target_scoped_symbol && syntax.verify.is_none() {
        report.warnings.push(
            SyntaxDiagnostic::warning(
                "SYNW04",
                format!(
                    "syntax '{}' declares `on <Target>` but no clause references a target-scoped symbol and no `verify` hook is configured",
                    syntax.keyword
                ),
                syntax.target.as_ref().and_then(|t| t.span).or(syntax.span),
            ),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn precheck_block(
    context_name: &str,
    block: &BlockSpec,
    blocks: &BTreeMap<String, BlockSpec>,
    enclosing_env: &BTreeMap<String, SlotType>,
    has_target: bool,
    visited: &mut BTreeSet<(String, Vec<(String, String)>)>,
    uses_target_scoped_symbol: &mut bool,
    report: &mut SyntaxPrecheckReport,
) {
    let mut dummy_refs = BTreeSet::new();
    precheck_block_with_tracking(
        context_name,
        block,
        blocks,
        enclosing_env,
        has_target,
        visited,
        &mut dummy_refs,
        uses_target_scoped_symbol,
        report,
    );
}

#[allow(clippy::too_many_arguments)]
fn precheck_block_with_tracking(
    context_name: &str,
    block: &BlockSpec,
    blocks: &BTreeMap<String, BlockSpec>,
    enclosing_env: &BTreeMap<String, SlotType>,
    has_target: bool,
    visited: &mut BTreeSet<(String, Vec<(String, String)>)>,
    referenced_blocks: &mut BTreeSet<String>,
    uses_target_scoped_symbol: &mut bool,
    report: &mut SyntaxPrecheckReport,
) {
    // Prevent infinite recursion on self-referencing blocks (e.g. `Group -> Group`).
    let env_sig: Vec<(String, String)> = enclosing_env
        .iter()
        .map(|(k, v)| (k.clone(), format!("{v:?}")))
        .collect();
    if !visited.insert((context_name.to_string(), env_sig)) {
        return;
    }

    // SYN004(c): Mapping blocks cannot mix `map` with `clause`/`prop` or have multiple `map`s.
    if let Some(map_spec) = &block.map {
        if !block.clauses.is_empty() || !block.props.is_empty() {
            report.errors.push(
                SyntaxDiagnostic::error(
                    "SYN004",
                    format!(
                        "{context_name} mixes `map` entries with `clause` or `prop` entries; mapping blocks must be dedicated to `map` entries in v1"
                    ),
                    map_spec.span.or(block.span),
                ),
            );
        }
        for extra_span in &block.extra_maps {
            report.errors.push(SyntaxDiagnostic::error(
                "SYN004",
                format!("{context_name} declares multiple `map` rules; at most one `map` rule is allowed per block"),
                Some(*extra_span),
            ));
        }

        // SYN008: Duplicate slot capture name in `map`.
        if map_spec.key_name == map_spec.value_name {
            report.errors.push(SyntaxDiagnostic::error(
                "SYN008",
                format!(
                    "duplicate slot name '{}' in `map` rule of {context_name}",
                    map_spec.key_name
                ),
                map_spec.value_span.or(map_spec.span),
            ));
        }

        precheck_slot_type(
            &map_spec.key_ty,
            &map_spec.key_name,
            enclosing_env,
            map_spec.key_span.or(map_spec.span),
            report,
        );
        let mut map_env = enclosing_env.clone();
        map_env.insert(map_spec.key_name.clone(), map_spec.key_ty.clone());
        precheck_slot_type(
            &map_spec.value_ty,
            &map_spec.value_name,
            &map_env,
            map_spec.value_span.or(map_spec.span),
            report,
        );
        if slot_uses_target_scope(&map_spec.key_ty) || slot_uses_target_scope(&map_spec.value_ty) {
            *uses_target_scoped_symbol = true;
        }
    }

    // SYN004(a)/(b): Unique clause keywords and non-overlapping prop names.
    let mut clause_keywords = BTreeSet::new();
    let mut prop_names = BTreeSet::new();
    let mut all_clause_slot_sets: Vec<BTreeSet<String>> = Vec::new();

    for clause in &block.clauses {
        if !clause_keywords.insert(clause.keyword.clone()) {
            report.errors.push(SyntaxDiagnostic::error(
                "SYN004",
                format!(
                    "ambiguous LL(1) clause starter '{}' declared more than once in {context_name}",
                    clause.keyword
                ),
                clause.span,
            ));
        }
        if is_soft_contextual_keyword(&clause.keyword) {
            report.warnings.push(SyntaxDiagnostic::warning(
                "SYNW01",
                format!(
                    "clause keyword '{}' in {context_name} overlaps contextual Grapheme keyword '{}'",
                    clause.keyword, clause.keyword
                ),
                clause.span,
            ));
        }

        let mut clause_env = enclosing_env.clone();
        let mut clause_slots = BTreeSet::new();

        for item in &clause.pattern {
            match item {
                PatternItem::Glue { token, span } => {
                    if token.is_empty()
                        || token.chars().all(char::is_whitespace)
                        || token.contains('\n')
                        || token.contains('\r')
                    {
                        report.errors.push(SyntaxDiagnostic::error(
                            "SYN006",
                            format!(
                                "invalid glue token {token:?} in clause '{}' of {context_name}: glue cannot be empty, whitespace-only, or contain a newline",
                                clause.keyword
                            ),
                            *span,
                        ));
                    } else if is_forbidden_glue_token(token) {
                        report.errors.push(
                            SyntaxDiagnostic::error(
                                "SYN006",
                                format!(
                                    "forbidden delimiter glue token '{token}' in clause '{}' of {context_name}",
                                    clause.keyword
                                ),
                                *span,
                            )
                            .with_hint(
                                "structural delimiters (`{ } ( ) [ ] ; , \" ' // @ $`) cannot be used as clause glue tokens",
                            ),
                        );
                    }
                }
                PatternItem::Slot { name, ty, span, .. } => {
                    if !clause_slots.insert(name.clone()) {
                        report.errors.push(SyntaxDiagnostic::error(
                            "SYN008",
                            format!(
                                "duplicate slot name '{name}' in clause '{}' of {context_name}",
                                clause.keyword
                            ),
                            *span,
                        ));
                    }
                    precheck_slot_type(ty, name, &clause_env, *span, report);
                    if slot_uses_target_scope(ty) && has_target {
                        *uses_target_scoped_symbol = true;
                    }
                    // Shared nested blocks may carry Target scope from another
                    // syntax. When this enclosing syntax has no operation-owning
                    // target, the slot is resolved unscoped instead of SYN005.
                    clause_env.insert(name.clone(), ty.clone());
                }
            }
        }

        all_clause_slot_sets.push(clause_slots);

        if let Some(block_name) = &clause.block {
            if let Some(child_block) = blocks.get(block_name) {
                referenced_blocks.insert(block_name.clone());
                precheck_block_with_tracking(
                    &format!("block {block_name}"),
                    child_block,
                    blocks,
                    &clause_env,
                    has_target,
                    visited,
                    referenced_blocks,
                    uses_target_scoped_symbol,
                    report,
                );
            } else {
                report.errors.push(SyntaxDiagnostic::error(
                    "SYN007",
                    format!(
                        "clause '{}' in {context_name} references undeclared block '{block_name}'",
                        clause.keyword
                    ),
                    clause.span,
                ));
            }
        }
    }

    for prop in &block.props {
        if clause_keywords.contains(&prop.name) {
            report.errors.push(SyntaxDiagnostic::error(
                "SYN004",
                format!(
                    "property '{}' collides with clause keyword '{}' in {context_name}",
                    prop.name, prop.name
                ),
                prop.span,
            ));
        }
        if !prop_names.insert(prop.name.clone()) {
            report.errors.push(SyntaxDiagnostic::error(
                "SYN004",
                format!("duplicate property '{}' in {context_name}", prop.name),
                prop.span,
            ));
        }
        precheck_slot_type(&prop.ty, &prop.name, enclosing_env, prop.span, report);
        if slot_uses_target_scope(&prop.ty) && has_target {
            *uses_target_scoped_symbol = true;
        }
    }

    // Validate declarative constraints (`unique`, `required`, `at_most_one`, `exhaustive`).
    for constraint in &block.constraints {
        match constraint {
            ConstraintSpec::Unique { fields, span } => {
                let matched = all_clause_slot_sets
                    .iter()
                    .any(|slots| fields.iter().all(|f| slots.contains(f)));
                if !matched {
                    report.errors.push(SyntaxDiagnostic::error(
                        "SYN007",
                        format!(
                            "`unique({})` in {context_name} does not match the slots of any declared clause",
                            fields.join(", ")
                        ),
                        *span,
                    ));
                }
            }
            ConstraintSpec::Required { member, span }
            | ConstraintSpec::AtMostOne { member, span } => {
                if !clause_keywords.contains(member) && !prop_names.contains(member) {
                    let kind = match constraint {
                        ConstraintSpec::Required { .. } => "required",
                        _ => "at_most_one",
                    };
                    report.errors.push(SyntaxDiagnostic::error(
                        "SYN007",
                        format!(
                            "`{kind} {member}` in {context_name} references undeclared clause or property '{member}'"
                        ),
                        *span,
                    ));
                }
            }
            ConstraintSpec::Exhaustive { span } => {
                let valid = block
                    .map
                    .as_ref()
                    .is_some_and(|m| matches!(m.key_ty, SlotType::VariantOf(_)));
                if !valid {
                    report.errors.push(SyntaxDiagnostic::error(
                        "SYN007",
                        format!(
                            "`exhaustive` in {context_name} requires a `map <v: Variant(...)> => ...` rule"
                        ),
                        *span,
                    ));
                }
            }
        }
    }
}

fn precheck_slot_type(
    ty: &SlotType,
    slot_name: &str,
    env: &BTreeMap<String, SlotType>,
    span: Option<SourceSpan>,
    report: &mut SyntaxPrecheckReport,
) {
    match ty {
        SlotType::IntRange { min, max } => {
            if min > max {
                report.errors.push(SyntaxDiagnostic::error(
                    "SYN007",
                    format!(
                        "invalid Int range `{min}..={max}` on slot '{slot_name}': lower bound exceeds upper bound"
                    ),
                    span,
                ));
            }
        }
        SlotType::Enum(variants) => {
            if variants.len() < 2 {
                report.errors.push(SyntaxDiagnostic::error(
                    "SYN007",
                    format!(
                        "inline enum on slot '{slot_name}' must declare at least 2 variants (found {})",
                        variants.len()
                    ),
                    span,
                ));
            }
            let mut seen = BTreeSet::new();
            for v in variants {
                if !seen.insert(v.clone()) {
                    report.errors.push(SyntaxDiagnostic::error(
                        "SYN007",
                        format!("duplicate enum variant '{v}' on slot '{slot_name}'"),
                        span,
                    ));
                }
                if matches!(v.as_str(), "true" | "false" | "None") {
                    report.warnings.push(SyntaxDiagnostic::warning(
                        "SYNW03",
                        format!(
                            "inline enum variant '{v}' on slot '{slot_name}' shadows literal '{v}'"
                        ),
                        span,
                    ));
                }
            }
        }
        SlotType::PrefixedEnum(branches) => {
            let all_bare = branches
                .iter()
                .all(|b| matches!(b, PrefixedEnumBranch::Variant(_)));
            if branches.is_empty() || (all_bare && branches.len() < 2) {
                report.errors.push(SyntaxDiagnostic::error(
                    "SYN007",
                    format!(
                        "prefix-typed enum on slot '{slot_name}' must declare at least 2 variants or a prefixed branch"
                    ),
                    span,
                ));
            }
            let mut seen = BTreeSet::new();
            for branch in branches {
                let head = branch.head_name();
                if !seen.insert(head.to_string()) {
                    report.errors.push(SyntaxDiagnostic::error(
                        "SYN007",
                        format!("duplicate enum variant/prefix '{head}' on slot '{slot_name}'"),
                        span,
                    ));
                }
                if matches!(head, "true" | "false" | "None") {
                    report.warnings.push(SyntaxDiagnostic::warning(
                        "SYNW03",
                        format!(
                            "enum branch '{head}' on slot '{slot_name}' shadows literal '{head}'"
                        ),
                        span,
                    ));
                }
            }
        }
        SlotType::ParamOf(target_slot) => {
            let ok = env.get(target_slot).is_some_and(|bound| match bound {
                SlotType::Symbol { kinds, .. } => {
                    !kinds.is_empty() && kinds.iter().all(|k| k.is_operation())
                }
                _ => false,
            });
            if !ok {
                report.errors.push(SyntaxDiagnostic::error(
                    "SYN005",
                    format!(
                        "`Param({target_slot})` on slot '{slot_name}' requires '{target_slot}' to be bound in enclosing scope as `Query | Mutation | Task`"
                    ),
                    span,
                ));
            }
        }
        SlotType::VariantOf(target_slot) => {
            let ok = env.get(target_slot).is_some_and(|bound| match bound {
                SlotType::Symbol { kinds, .. } => {
                    !kinds.is_empty() && kinds.iter().all(|k| k.is_variant_container())
                }
                _ => false,
            });
            if !ok {
                report.errors.push(SyntaxDiagnostic::error(
                    "SYN005",
                    format!(
                        "`Variant({target_slot})` on slot '{slot_name}' requires '{target_slot}' to be bound in enclosing scope as `Enum | Error`"
                    ),
                    span,
                ));
            }
        }
        SlotType::Union(members) => {
            for member in members {
                precheck_slot_type(member, slot_name, env, span, report);
            }
        }
        SlotType::String
        | SlotType::Int
        | SlotType::Float
        | SlotType::Bool
        | SlotType::Ident
        | SlotType::Path
        | SlotType::Call
        | SlotType::Symbol { .. } => {}
    }
}

fn target_kind_owns_operations(kind: SyntaxTargetKind) -> bool {
    matches!(kind, SyntaxTargetKind::Store | SyntaxTargetKind::Database)
}

fn target_spec_owns_operations(target: &SyntaxTargetSpec) -> bool {
    target
        .kinds
        .iter()
        .copied()
        .any(target_kind_owns_operations)
}

fn slot_uses_target_scope(ty: &SlotType) -> bool {
    match ty {
        SlotType::Symbol {
            scope: SymbolScope::Target,
            ..
        } => true,
        SlotType::Union(items) => items.iter().any(slot_uses_target_scope),
        _ => false,
    }
}

fn is_lowercase_snake_case(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

// ── `syntax.gr` Parser ───────────────────────────────────────

struct ParsedSyntaxFile {
    catalog: SyntaxCatalog,
    parse_diagnostics: SyntaxPrecheckReport,
}

fn pair_span(pair: &Pair<'_, Rule>) -> SourceSpan {
    let (line, col) = pair.as_span().start_pos().line_col();
    let (end_line, end_col) = pair.as_span().end_pos().line_col();
    SourceSpan {
        line: line as u32,
        column: col as u32,
        end_line: end_line as u32,
        end_column: end_col as u32,
    }
}

fn parse_syntax_source(source: &str) -> Result<ParsedSyntaxFile, SyntaxDiagnostic> {
    let mut pairs = SyntaxSchemaParser::parse(Rule::syntax_program, source).map_err(|err| {
        let span = match err.line_col {
            pest::error::LineColLocation::Pos((line, col)) => {
                Some(SourceSpan::point(line as u32, col as u32))
            }
            pest::error::LineColLocation::Span((line, col), (end_line, end_col)) => {
                Some(SourceSpan {
                    line: line as u32,
                    column: col as u32,
                    end_line: end_line as u32,
                    end_column: end_col as u32,
                })
            }
        };
        SyntaxDiagnostic::error("SYN000", format!("syntax.gr parse error: {err}"), span)
    })?;

    let root = pairs
        .next()
        .ok_or_else(|| SyntaxDiagnostic::error("SYN000", "empty syntax.gr parse tree", None))?;

    let mut catalog = SyntaxCatalog::empty();
    let mut diags = SyntaxPrecheckReport::default();

    // First pass: collect `const` definitions so `Int(MIN..=MAX)` can resolve consts
    // regardless of declaration order.
    let items: Vec<Pair<'_, Rule>> = root
        .into_inner()
        .filter(|p| p.as_rule() != Rule::EOI)
        .collect();

    for item in &items {
        if item.as_rule() == Rule::const_def {
            let span = pair_span(item);
            let mut inner = item.clone().into_inner();
            let _kw = inner.next();
            let name = inner.next().unwrap().as_str().to_string();
            let val_pair = inner.next().unwrap();
            let val = parse_const_pair(val_pair, &mut diags)?;
            match catalog.consts.entry(name) {
                std::collections::btree_map::Entry::Occupied(entry) => {
                    diags.errors.push(SyntaxDiagnostic::error(
                        "SYN007",
                        format!("duplicate const declaration '{}' in syntax.gr", entry.key()),
                        Some(span),
                    ));
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(val);
                }
            }
        }
    }

    // Second pass: determine whether each `block` is referenced from a syntax with a target,
    // and collect raw `syntax` and `block` definitions.
    // For target scoping of `Query | Mutation | Task` inside `block`:
    // we first parse syntax headers to know which blocks are reachable from a `syntax ... on ...`.
    let mut raw_syntaxes: Vec<Pair<'_, Rule>> = Vec::new();
    let mut raw_blocks: Vec<Pair<'_, Rule>> = Vec::new();

    for item in items {
        match item.as_rule() {
            Rule::syntax_def => raw_syntaxes.push(item),
            Rule::block_def => raw_blocks.push(item),
            Rule::const_def => {}
            other => {
                return Err(SyntaxDiagnostic::error(
                    "SYN000",
                    format!("unexpected top-level rule in syntax.gr: {other:?}"),
                    Some(pair_span(&item)),
                ));
            }
        }
    }

    // Parse all `syntax` defs first.
    let mut target_blocks: BTreeSet<String> = BTreeSet::new();
    for syn_pair in raw_syntaxes {
        let span = pair_span(&syn_pair);
        let spec = parse_syntax_def(syn_pair, &catalog.consts, &mut diags)?;
        if spec
            .target
            .as_ref()
            .is_some_and(target_spec_owns_operations)
        {
            for clause in &spec.body.clauses {
                if let Some(b) = &clause.block {
                    target_blocks.insert(b.clone());
                }
            }
        }
        match catalog.syntaxes.entry(spec.keyword.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => {
                diags.errors.push(SyntaxDiagnostic::error(
                    "SYN003",
                    format!(
                        "duplicate syntax keyword '{}' declared in syntax.gr",
                        entry.key()
                    ),
                    Some(span),
                ));
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(spec);
            }
        }
    }

    // Propagate target reachability through nested `block` references before parsing blocks.
    let block_edges: BTreeMap<String, Vec<String>> = raw_blocks
        .iter()
        .map(|bp| {
            let mut inner = bp.clone().into_inner();
            let _kw = inner.next();
            let name = inner.next().unwrap().as_str().to_string();
            let mut children = Vec::new();
            for member in inner {
                if member.as_rule() == Rule::block_member {
                    for sub in member.into_inner() {
                        if sub.as_rule() == Rule::clause_decl {
                            for p in sub.into_inner() {
                                if p.as_rule() == Rule::clause_block_ref {
                                    let mut br = p.into_inner();
                                    let _bkw = br.next();
                                    if let Some(id) = br.next() {
                                        children.push(id.as_str().to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            (name, children)
        })
        .collect();

    loop {
        let mut changed = false;
        let current: Vec<String> = target_blocks.iter().cloned().collect();
        for b in current {
            if let Some(children) = block_edges.get(&b) {
                for c in children {
                    if target_blocks.insert(c.clone()) {
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    for block_pair in raw_blocks {
        let span = pair_span(&block_pair);
        let mut inner = block_pair.into_inner();
        let _kw = inner.next();
        let name = inner.next().unwrap().as_str().to_string();
        let default_target_scope = target_blocks.contains(&name);
        let mut block = BlockSpec {
            span: Some(span),
            ..BlockSpec::default()
        };
        for member in inner {
            if member.as_rule() == Rule::block_member {
                parse_block_member(
                    member,
                    &catalog.consts,
                    default_target_scope,
                    &mut block,
                    &mut diags,
                )?;
            }
        }
        match catalog.blocks.entry(name) {
            std::collections::btree_map::Entry::Occupied(entry) => {
                diags.errors.push(SyntaxDiagnostic::error(
                    "SYN007",
                    format!("duplicate block declaration '{}' in syntax.gr", entry.key()),
                    Some(span),
                ));
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(block);
            }
        }
    }

    Ok(ParsedSyntaxFile {
        catalog,
        parse_diagnostics: diags,
    })
}

fn parse_const_pair(
    pair: Pair<'_, Rule>,
    _diags: &mut SyntaxPrecheckReport,
) -> Result<SyntaxConstValue, SyntaxDiagnostic> {
    let span = pair_span(&pair);
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| SyntaxDiagnostic::error("SYN000", "empty const value", Some(span)))?;
    match inner.as_rule() {
        Rule::string_lit => Ok(SyntaxConstValue::String(unquote_string(inner.as_str())?)),
        Rule::int_lit => {
            let cleaned = inner.as_str().replace('_', "");
            let n = cleaned.parse::<i64>().map_err(|_| {
                SyntaxDiagnostic::error(
                    "SYN000",
                    format!("invalid integer literal '{}'", inner.as_str()),
                    Some(span),
                )
            })?;
            Ok(SyntaxConstValue::Int(n))
        }
        Rule::float_lit => {
            let cleaned = inner.as_str().replace('_', "");
            let f = cleaned.parse::<f64>().map_err(|_| {
                SyntaxDiagnostic::error(
                    "SYN000",
                    format!("invalid float literal '{}'", inner.as_str()),
                    Some(span),
                )
            })?;
            Ok(SyntaxConstValue::Float(f))
        }
        Rule::bool_lit => Ok(SyntaxConstValue::Bool(inner.as_str() == "true")),
        other => Err(SyntaxDiagnostic::error(
            "SYN000",
            format!("unexpected const value rule: {other:?}"),
            Some(span),
        )),
    }
}

fn parse_syntax_def(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    diags: &mut SyntaxPrecheckReport,
) -> Result<SyntaxSpec, SyntaxDiagnostic> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let _kw = inner.next();
    let keyword_pair = inner.next().unwrap();
    let keyword = keyword_pair.as_str().to_string();

    let mut target: Option<SyntaxTargetSpec> = None;
    let mut headers: Vec<HeaderSpec> = Vec::new();
    let mut body = BlockSpec {
        span: Some(span),
        ..BlockSpec::default()
    };
    let mut verify: Option<String> = None;

    for part in inner {
        match part.as_rule() {
            Rule::target_clause => {
                let t_span = pair_span(&part);
                let mut kinds = Vec::new();
                let mut optional = false;
                for tp in part.into_inner() {
                    match tp.as_rule() {
                        Rule::target_kind => {
                            if let Some(k) = SyntaxTargetKind::parse(tp.as_str()) {
                                kinds.push(k);
                            }
                        }
                        Rule::optional_mark => optional = true,
                        _ => {}
                    }
                }
                target = Some(SyntaxTargetSpec {
                    required: !optional,
                    kinds,
                    span: Some(t_span),
                });
            }
            Rule::syntax_member => {
                let default_target_scope = target.as_ref().is_some_and(target_spec_owns_operations);
                let sub = part.into_inner().next().unwrap();
                match sub.as_rule() {
                    Rule::header_decl => {
                        headers.push(parse_header_decl(sub, consts, default_target_scope, diags)?);
                    }
                    Rule::verify_decl => {
                        let v_span = pair_span(&sub);
                        let mut v_inner = sub.into_inner();
                        let _kw_v = v_inner.next();
                        let _kw_w = v_inner.next();
                        let fn_name = v_inner.next().unwrap().as_str().to_string();
                        if verify.is_some() {
                            diags.errors.push(SyntaxDiagnostic::error(
                                "SYN004",
                                format!(
                                    "duplicate `verify with` declaration in syntax '{keyword}'"
                                ),
                                Some(v_span),
                            ));
                        } else {
                            verify = Some(fn_name);
                        }
                    }
                    _ => {
                        parse_block_member_inner(
                            sub,
                            consts,
                            default_target_scope,
                            &mut body,
                            diags,
                        )?;
                    }
                }
            }
            _ => {}
        }
    }

    Ok(SyntaxSpec {
        keyword,
        target,
        headers,
        body,
        verify,
        span: Some(span),
    })
}

fn parse_header_decl(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    default_target_scope: bool,
    diags: &mut SyntaxPrecheckReport,
) -> Result<HeaderSpec, SyntaxDiagnostic> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let _kw = inner.next();
    let keyword = inner.next().unwrap().as_str().to_string();
    let slot_pair = inner.next().unwrap();
    let (name, ty, slot_opt, _) = parse_slot_decl(slot_pair, consts, default_target_scope, diags)?;
    let trailing_opt = inner
        .next()
        .is_some_and(|p| p.as_rule() == Rule::optional_mark);
    Ok(HeaderSpec {
        keyword,
        name,
        ty,
        optional: slot_opt || trailing_opt,
        span: Some(span),
    })
}

fn parse_block_member(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    default_target_scope: bool,
    block: &mut BlockSpec,
    diags: &mut SyntaxPrecheckReport,
) -> Result<(), SyntaxDiagnostic> {
    if let Some(sub) = pair.into_inner().next() {
        parse_block_member_inner(sub, consts, default_target_scope, block, diags)?;
    }
    Ok(())
}

fn parse_block_member_inner(
    sub: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    default_target_scope: bool,
    block: &mut BlockSpec,
    diags: &mut SyntaxPrecheckReport,
) -> Result<(), SyntaxDiagnostic> {
    match sub.as_rule() {
        Rule::clause_decl => {
            block
                .clauses
                .push(parse_clause_decl(sub, consts, default_target_scope, diags)?);
        }
        Rule::prop_decl => {
            block
                .props
                .push(parse_prop_decl(sub, consts, default_target_scope, diags)?);
        }
        Rule::map_decl => {
            let m = parse_map_decl(sub, consts, default_target_scope, diags)?;
            if block.map.is_some() {
                if let Some(sp) = m.span {
                    block.extra_maps.push(sp);
                }
            } else {
                block.map = Some(m);
            }
        }
        Rule::constraint_decl => {
            block.constraints.push(parse_constraint_decl(sub));
        }
        other => {
            return Err(SyntaxDiagnostic::error(
                "SYN000",
                format!("unexpected block member rule: {other:?}"),
                Some(pair_span(&sub)),
            ));
        }
    }
    Ok(())
}

fn parse_clause_decl(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    default_target_scope: bool,
    diags: &mut SyntaxPrecheckReport,
) -> Result<ClauseSpec, SyntaxDiagnostic> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let _kw = inner.next();
    let keyword = inner.next().unwrap().as_str().to_string();
    let mut pattern = Vec::new();
    let mut block_name = None;
    let mut block_optional = false;

    for part in inner {
        match part.as_rule() {
            Rule::pattern_item => {
                let item = part.into_inner().next().unwrap();
                match item.as_rule() {
                    Rule::slot_decl => {
                        let (name, ty, optional, s_span) =
                            parse_slot_decl(item, consts, default_target_scope, diags)?;
                        pattern.push(PatternItem::Slot {
                            name,
                            ty,
                            optional,
                            span: Some(s_span),
                        });
                    }
                    Rule::glue_token => {
                        let g_span = pair_span(&item);
                        let g_inner = item.into_inner().next().unwrap();
                        let token = match g_inner.as_rule() {
                            Rule::glue_quoted => {
                                let str_pair = g_inner.into_inner().next().unwrap();
                                let token = unquote_string(str_pair.as_str())?;
                                validate_quoted_glue(&token, g_span)?;
                                token
                            }
                            _ => g_inner.as_str().to_string(),
                        };
                        pattern.push(PatternItem::Glue {
                            token,
                            span: Some(g_span),
                        });
                    }
                    _ => {}
                }
            }
            Rule::clause_block_ref => {
                let mut br = part.into_inner();
                let _bkw = br.next();
                block_name = Some(br.next().unwrap().as_str().to_string());
                block_optional = br
                    .next()
                    .is_some_and(|p| p.as_rule() == Rule::optional_mark);
            }
            _ => {}
        }
    }

    Ok(ClauseSpec {
        keyword,
        pattern,
        block: block_name,
        block_optional,
        span: Some(span),
    })
}

fn parse_prop_decl(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    default_target_scope: bool,
    diags: &mut SyntaxPrecheckReport,
) -> Result<PropSpec, SyntaxDiagnostic> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let _kw = inner.next();
    let name = inner.next().unwrap().as_str().to_string();
    let ty_pair = inner.next().unwrap();
    let ty = parse_slot_type(ty_pair, consts, default_target_scope, diags)?;
    let optional = inner
        .next()
        .is_some_and(|p| p.as_rule() == Rule::optional_mark);
    Ok(PropSpec {
        name,
        ty,
        optional,
        span: Some(span),
    })
}

fn parse_map_decl(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    default_target_scope: bool,
    diags: &mut SyntaxPrecheckReport,
) -> Result<MapEntrySpec, SyntaxDiagnostic> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let _kw = inner.next();
    let key_pair = inner.next().unwrap();
    let val_pair = inner.next().unwrap();
    let (key_name, key_ty, key_optional, key_span) =
        parse_slot_decl(key_pair, consts, default_target_scope, diags)?;
    let (value_name, value_ty, value_optional, value_span) =
        parse_slot_decl(val_pair, consts, default_target_scope, diags)?;
    Ok(MapEntrySpec {
        key_name,
        key_ty,
        key_optional,
        key_span: Some(key_span),
        value_name,
        value_ty,
        value_optional,
        value_span: Some(value_span),
        span: Some(span),
    })
}

fn parse_constraint_decl(pair: Pair<'_, Rule>) -> ConstraintSpec {
    let span = pair_span(&pair);
    let sub = pair.into_inner().next().unwrap();
    match sub.as_rule() {
        Rule::unique_constraint => {
            let fields = sub
                .into_inner()
                .filter(|p| p.as_rule() == Rule::ident)
                .map(|p| p.as_str().to_string())
                .collect();
            ConstraintSpec::Unique {
                fields,
                span: Some(span),
            }
        }
        Rule::exhaustive_constraint => ConstraintSpec::Exhaustive { span: Some(span) },
        Rule::required_constraint => {
            let member = sub
                .into_inner()
                .find(|p| p.as_rule() == Rule::ident)
                .unwrap()
                .as_str()
                .to_string();
            ConstraintSpec::Required {
                member,
                span: Some(span),
            }
        }
        Rule::at_most_one_constraint => {
            let member = sub
                .into_inner()
                .find(|p| p.as_rule() == Rule::ident)
                .unwrap()
                .as_str()
                .to_string();
            ConstraintSpec::AtMostOne {
                member,
                span: Some(span),
            }
        }
        _ => unreachable!("all constraint_decl alternatives handled"),
    }
}

fn parse_slot_decl(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    default_target_scope: bool,
    diags: &mut SyntaxPrecheckReport,
) -> Result<(String, SlotType, bool, SourceSpan), SyntaxDiagnostic> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let ty_pair = inner.next().unwrap();
    let ty = parse_slot_type(ty_pair, consts, default_target_scope, diags)?;
    let optional = inner
        .next()
        .is_some_and(|p| p.as_rule() == Rule::optional_mark);
    Ok((name, ty, optional, span))
}

fn parse_slot_type(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    default_target_scope: bool,
    diags: &mut SyntaxPrecheckReport,
) -> Result<SlotType, SyntaxDiagnostic> {
    let sub = pair.into_inner().next().unwrap();
    match sub.as_rule() {
        Rule::symbol_union_type => {
            let mut explicit_any = false;
            let mut kinds = Vec::new();
            for p in sub.into_inner() {
                match p.as_rule() {
                    Rule::kw_any => explicit_any = true,
                    Rule::symbol_kind => {
                        if let Some(k) = SyntaxSymbolKind::parse(p.as_str()) {
                            kinds.push(k);
                        }
                    }
                    _ => {}
                }
            }
            let owns_ops = !kinds.is_empty() && kinds.iter().all(|k| k.is_operation());
            let scope = if explicit_any {
                SymbolScope::Any
            } else if default_target_scope && owns_ops {
                SymbolScope::Target
            } else {
                SymbolScope::Any
            };
            Ok(SlotType::Symbol { kinds, scope })
        }
        Rule::atom_union_type => {
            let mut members = Vec::new();
            for atom in sub.into_inner() {
                members.push(parse_scalar_or_ref_atom(atom, consts, diags)?);
            }
            Ok(SlotType::Union(members))
        }
        Rule::scalar_or_ref_atom => parse_scalar_or_ref_atom(sub, consts, diags),
        Rule::enum_union_type => {
            let mut has_prefixed = false;
            let mut branches = Vec::new();
            for br in sub.into_inner() {
                let mut br_inner = br.into_inner();
                let head = br_inner.next().unwrap().as_str().to_string();
                if let Some(tail) = br_inner.next() {
                    has_prefixed = true;
                    branches.push(PrefixedEnumBranch::Prefixed {
                        prefix: head,
                        tail: tail.as_str().to_string(),
                    });
                } else {
                    branches.push(PrefixedEnumBranch::Variant(head));
                }
            }
            if has_prefixed {
                Ok(SlotType::PrefixedEnum(branches))
            } else {
                let variants = branches
                    .into_iter()
                    .map(|b| match b {
                        PrefixedEnumBranch::Variant(v) => v,
                        PrefixedEnumBranch::Prefixed { prefix, .. } => prefix,
                    })
                    .collect();
                Ok(SlotType::Enum(variants))
            }
        }
        other => Err(SyntaxDiagnostic::error(
            "SYN000",
            format!("unexpected slot_type rule: {other:?}"),
            Some(pair_span(&sub)),
        )),
    }
}

fn parse_scalar_or_ref_atom(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    diags: &mut SyntaxPrecheckReport,
) -> Result<SlotType, SyntaxDiagnostic> {
    let sub = pair.into_inner().next().unwrap();
    match sub.as_rule() {
        Rule::ty_string => Ok(SlotType::String),
        Rule::ty_int => Ok(SlotType::Int),
        Rule::ty_float => Ok(SlotType::Float),
        Rule::ty_bool => Ok(SlotType::Bool),
        Rule::ty_ident => Ok(SlotType::Ident),
        Rule::ty_path => Ok(SlotType::Path),
        Rule::ty_call => Ok(SlotType::Call),
        Rule::int_range_type => {
            let mut inner = sub.into_inner();
            let _ty = inner.next();
            let min = parse_int_bound(inner.next().unwrap(), consts, diags)?;
            let max = parse_int_bound(inner.next().unwrap(), consts, diags)?;
            Ok(SlotType::IntRange { min, max })
        }
        Rule::param_of_type => {
            let mut inner = sub.into_inner();
            let _ty = inner.next();
            let target = inner.next().unwrap().as_str().to_string();
            Ok(SlotType::ParamOf(target))
        }
        Rule::variant_of_type => {
            let mut inner = sub.into_inner();
            let _ty = inner.next();
            let target = inner.next().unwrap().as_str().to_string();
            Ok(SlotType::VariantOf(target))
        }
        other => Err(SyntaxDiagnostic::error(
            "SYN000",
            format!("unexpected scalar_or_ref_atom rule: {other:?}"),
            Some(pair_span(&sub)),
        )),
    }
}

fn parse_int_bound(
    pair: Pair<'_, Rule>,
    consts: &BTreeMap<String, SyntaxConstValue>,
    diags: &mut SyntaxPrecheckReport,
) -> Result<i64, SyntaxDiagnostic> {
    let span = pair_span(&pair);
    let inner = pair.into_inner().next().unwrap();
    match inner.as_rule() {
        Rule::int_lit => {
            let cleaned = inner.as_str().replace('_', "");
            cleaned.parse::<i64>().map_err(|_| {
                SyntaxDiagnostic::error(
                    "SYN007",
                    format!("invalid integer bound '{}'", inner.as_str()),
                    Some(span),
                )
            })
        }
        Rule::ident => {
            let name = inner.as_str();
            match consts.get(name) {
                Some(SyntaxConstValue::Int(n)) => Ok(*n),
                Some(_) => {
                    diags.errors.push(SyntaxDiagnostic::error(
                        "SYN007",
                        format!("const '{name}' used as Int range bound must be an Int"),
                        Some(span),
                    ));
                    Ok(0)
                }
                None => {
                    diags.errors.push(SyntaxDiagnostic::error(
                        "SYN007",
                        format!("undeclared const '{name}' in Int range bound"),
                        Some(span),
                    ));
                    Ok(0)
                }
            }
        }
        _ => unreachable!(),
    }
}

fn unquote_string(raw: &str) -> Result<String, SyntaxDiagnostic> {
    serde_json::from_str::<String>(raw).map_err(|err| {
        SyntaxDiagnostic::error(
            "SYN000",
            format!("invalid string literal {raw}: {err}"),
            None,
        )
    })
}

fn validate_quoted_glue(token: &str, span: SourceSpan) -> Result<(), SyntaxDiagnostic> {
    if token.is_empty()
        || token.chars().all(char::is_whitespace)
        || token.contains('\n')
        || token.contains('\r')
    {
        return Err(SyntaxDiagnostic::error(
            "SYN006",
            format!(
                "quoted glue literal {token:?} is empty, whitespace-only, or contains a newline"
            ),
            Some(span),
        ));
    }
    Ok(())
}

fn looks_like_capability_manifest(obj: &Map<String, JsonValue>) -> bool {
    if obj
        .get("$schema")
        .and_then(JsonValue::as_str)
        .is_some_and(|s| s == crate::capability_catalog::CAPABILITY_MANIFEST_SCHEMA)
    {
        return true;
    }
    obj.contains_key("compiler") && !obj.contains_key("syntaxes")
}

fn reject_unknown_fields(
    obj: &Map<String, JsonValue>,
    allowed: &[&str],
    context: &str,
) -> Result<(), CompilerError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(CompilerError::type_error(format!(
                "{context} has unknown field '{key}'"
            )));
        }
    }
    Ok(())
}

fn is_syntax_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn require_ident(s: &str, context: &str) -> Result<(), CompilerError> {
    if is_syntax_ident(s) {
        Ok(())
    } else {
        Err(CompilerError::type_error(format!(
            "{context} '{s}' is not a valid identifier"
        )))
    }
}

// ── JSON Serialization (`grapheme-syntax/1`) ─────────────────

fn syntax_to_json(spec: &SyntaxSpec) -> JsonValue {
    let mut obj = Map::new();
    obj.insert(
        "keyword".to_string(),
        JsonValue::String(spec.keyword.clone()),
    );
    if let Some(target) = &spec.target {
        let kinds: Vec<JsonValue> = target
            .kinds
            .iter()
            .map(|k| JsonValue::String(k.as_str().to_string()))
            .collect();
        obj.insert(
            "target".to_string(),
            json!({ "required": target.required, "kinds": kinds }),
        );
    }
    if !spec.headers.is_empty() {
        let headers: Vec<JsonValue> = spec
            .headers
            .iter()
            .map(|h| {
                let mut hm = Map::new();
                hm.insert("keyword".to_string(), JsonValue::String(h.keyword.clone()));
                hm.insert("name".to_string(), JsonValue::String(h.name.clone()));
                hm.insert("type".to_string(), slot_type_to_json(&h.ty));
                if h.optional {
                    hm.insert("optional".to_string(), JsonValue::Bool(true));
                }
                JsonValue::Object(hm)
            })
            .collect();
        obj.insert("headers".to_string(), JsonValue::Array(headers));
    }
    obj.insert("body".to_string(), block_to_json(&spec.body));
    if let Some(verify) = &spec.verify {
        obj.insert("verify".to_string(), JsonValue::String(verify.clone()));
    }
    JsonValue::Object(obj)
}

fn block_to_json(block: &BlockSpec) -> JsonValue {
    let mut obj = Map::new();
    if let Some(map_spec) = &block.map {
        obj.insert(
            "map".to_string(),
            {
                let mut key = json!({ "name": map_spec.key_name, "type": slot_type_to_json(&map_spec.key_ty) });
                let mut value = json!({ "name": map_spec.value_name, "type": slot_type_to_json(&map_spec.value_ty) });
                if map_spec.key_optional {
                    key["optional"] = JsonValue::Bool(true);
                }
                if map_spec.value_optional {
                    value["optional"] = JsonValue::Bool(true);
                }
                json!({ "key": key, "value": value })
            },
        );
    } else {
        let clauses: Vec<JsonValue> = block.clauses.iter().map(clause_to_json).collect();
        obj.insert("clauses".to_string(), JsonValue::Array(clauses));
        if !block.props.is_empty() {
            let props: Vec<JsonValue> = block
                .props
                .iter()
                .map(|p| {
                    let mut pm = Map::new();
                    pm.insert("name".to_string(), JsonValue::String(p.name.clone()));
                    pm.insert("type".to_string(), slot_type_to_json(&p.ty));
                    if p.optional {
                        pm.insert("optional".to_string(), JsonValue::Bool(true));
                    }
                    JsonValue::Object(pm)
                })
                .collect();
            obj.insert("props".to_string(), JsonValue::Array(props));
        }
    }
    if !block.constraints.is_empty() {
        let constraints: Vec<JsonValue> =
            block.constraints.iter().map(constraint_to_json).collect();
        obj.insert("constraints".to_string(), JsonValue::Array(constraints));
    }
    JsonValue::Object(obj)
}

fn clause_to_json(clause: &ClauseSpec) -> JsonValue {
    let mut obj = Map::new();
    obj.insert(
        "keyword".to_string(),
        JsonValue::String(clause.keyword.clone()),
    );
    let pattern: Vec<JsonValue> = clause
        .pattern
        .iter()
        .map(|item| match item {
            PatternItem::Glue { token, .. } => json!({ "glue": token }),
            PatternItem::Slot {
                name, ty, optional, ..
            } => {
                let mut sm = Map::new();
                sm.insert("slot".to_string(), JsonValue::String(name.clone()));
                if let SlotType::Symbol { kinds, scope } = ty {
                    let k_arr: Vec<JsonValue> = kinds
                        .iter()
                        .map(|k| JsonValue::String(k.as_str().to_string()))
                        .collect();
                    sm.insert("type".to_string(), json!({ "symbol": k_arr }));
                    let scope_str = match scope {
                        SymbolScope::Target => "target",
                        SymbolScope::Any => "any",
                    };
                    sm.insert(
                        "scope".to_string(),
                        JsonValue::String(scope_str.to_string()),
                    );
                } else {
                    sm.insert("type".to_string(), slot_type_to_json(ty));
                }
                if *optional {
                    sm.insert("optional".to_string(), JsonValue::Bool(true));
                }
                JsonValue::Object(sm)
            }
        })
        .collect();
    obj.insert("pattern".to_string(), JsonValue::Array(pattern));
    if let Some(block_name) = &clause.block {
        obj.insert("block".to_string(), JsonValue::String(block_name.clone()));
        if clause.block_optional {
            obj.insert("block_optional".to_string(), JsonValue::Bool(true));
        }
    }
    JsonValue::Object(obj)
}

fn constraint_to_json(c: &ConstraintSpec) -> JsonValue {
    match c {
        ConstraintSpec::Unique { fields, .. } => json!({ "unique": fields }),
        ConstraintSpec::Exhaustive { .. } => json!({ "exhaustive": true }),
        ConstraintSpec::Required { member, .. } => json!({ "required": member }),
        ConstraintSpec::AtMostOne { member, .. } => json!({ "at_most_one": member }),
    }
}

fn slot_type_to_json(ty: &SlotType) -> JsonValue {
    match ty {
        SlotType::String => JsonValue::String("String".to_string()),
        SlotType::Int => JsonValue::String("Int".to_string()),
        SlotType::IntRange { min, max } => json!({ "int_range": [min, max] }),
        SlotType::Float => JsonValue::String("Float".to_string()),
        SlotType::Bool => JsonValue::String("Bool".to_string()),
        SlotType::Ident => JsonValue::String("Ident".to_string()),
        SlotType::Path => JsonValue::String("Path".to_string()),
        SlotType::Call => JsonValue::String("Call".to_string()),
        SlotType::Enum(variants) => json!({ "enum": variants }),
        SlotType::PrefixedEnum(branches) => {
            let arr: Vec<JsonValue> = branches
                .iter()
                .map(|b| match b {
                    PrefixedEnumBranch::Variant(v) => json!({ "variant": v }),
                    PrefixedEnumBranch::Prefixed { prefix, tail } => {
                        json!({ "prefix": prefix, "tail": tail })
                    }
                })
                .collect();
            json!({ "prefixed_enum": arr })
        }
        SlotType::Symbol { kinds, scope } => {
            let k_arr: Vec<JsonValue> = kinds
                .iter()
                .map(|k| JsonValue::String(k.as_str().to_string()))
                .collect();
            let scope_str = match scope {
                SymbolScope::Target => "target",
                SymbolScope::Any => "any",
            };
            json!({ "symbol": k_arr, "scope": scope_str })
        }
        SlotType::ParamOf(slot) => json!({ "param_of": slot }),
        SlotType::VariantOf(slot) => json!({ "variant_of": slot }),
        SlotType::Union(items) => {
            let arr: Vec<JsonValue> = items.iter().map(slot_type_to_json).collect();
            json!({ "union": arr })
        }
    }
}

fn const_to_json(val: &SyntaxConstValue) -> JsonValue {
    match val {
        SyntaxConstValue::String(s) => JsonValue::String(s.clone()),
        SyntaxConstValue::Int(i) => json!(i),
        SyntaxConstValue::Float(f) => json!(f),
        SyntaxConstValue::Bool(b) => JsonValue::Bool(*b),
    }
}

// ── JSON Deserialization (`grapheme-syntax/1`) ───────────────

fn parse_const_json(val: &JsonValue, name: &str) -> Result<SyntaxConstValue, CompilerError> {
    if let Some(s) = val.as_str() {
        Ok(SyntaxConstValue::String(s.to_string()))
    } else if let Some(b) = val.as_bool() {
        Ok(SyntaxConstValue::Bool(b))
    } else if let Some(i) = val.as_i64() {
        Ok(SyntaxConstValue::Int(i))
    } else if let Some(f) = val.as_f64() {
        Ok(SyntaxConstValue::Float(f))
    } else {
        Err(CompilerError::type_error(format!(
            "syntax catalog const '{name}' must be a scalar literal"
        )))
    }
}

fn parse_syntax_json(val: &JsonValue, idx: usize) -> Result<SyntaxSpec, CompilerError> {
    let obj = val.as_object().ok_or_else(|| {
        CompilerError::type_error(format!("syntaxes[{idx}] must be a JSON object"))
    })?;
    reject_unknown_fields(
        obj,
        &["keyword", "target", "headers", "body", "verify"],
        &format!("syntaxes[{idx}]"),
    )?;

    let keyword = obj
        .get("keyword")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            CompilerError::type_error(format!("syntaxes[{idx}].keyword must be a string"))
        })?
        .to_string();
    require_ident(&keyword, &format!("syntaxes[{idx}].keyword"))?;

    let target = if let Some(t_val) = obj.get("target") {
        let t_obj = t_val.as_object().ok_or_else(|| {
            CompilerError::type_error(format!("syntaxes[{idx}].target must be an object"))
        })?;
        reject_unknown_fields(
            t_obj,
            &["required", "kinds"],
            &format!("syntaxes[{idx}].target"),
        )?;
        let required = t_obj
            .get("required")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let kinds_arr = t_obj
            .get("kinds")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                CompilerError::type_error(format!("syntaxes[{idx}].target.kinds must be an array"))
            })?;
        if kinds_arr.is_empty() {
            return Err(CompilerError::type_error(format!(
                "syntaxes[{idx}].target.kinds must not be empty"
            )));
        }
        let mut kinds = Vec::new();
        let mut seen_kinds = BTreeSet::new();
        for kv in kinds_arr {
            let ks = kv.as_str().ok_or_else(|| {
                CompilerError::type_error(format!(
                    "syntaxes[{idx}].target.kinds entries must be strings"
                ))
            })?;
            let kind = SyntaxTargetKind::parse(ks).ok_or_else(|| {
                CompilerError::type_error(format!(
                    "unknown target kind '{ks}' in syntax '{keyword}'"
                ))
            })?;
            if !seen_kinds.insert(kind) {
                return Err(CompilerError::type_error(format!(
                    "duplicate target kind '{ks}' in syntax '{keyword}'"
                )));
            }
            kinds.push(kind);
        }
        Some(SyntaxTargetSpec {
            required,
            kinds,
            span: None,
        })
    } else {
        None
    };

    let mut headers = Vec::new();
    if let Some(h_val) = obj.get("headers") {
        let arr = h_val.as_array().ok_or_else(|| {
            CompilerError::type_error(format!("syntaxes[{idx}].headers must be an array"))
        })?;
        for (h_idx, hv) in arr.iter().enumerate() {
            let ho = hv.as_object().ok_or_else(|| {
                CompilerError::type_error(format!(
                    "syntaxes[{idx}].headers[{h_idx}] must be an object"
                ))
            })?;
            reject_unknown_fields(
                ho,
                &["keyword", "name", "type", "optional"],
                &format!("syntaxes[{idx}].headers[{h_idx}]"),
            )?;
            let h_kw = ho
                .get("keyword")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    CompilerError::type_error(format!(
                        "syntaxes[{idx}].headers[{h_idx}].keyword must be a string"
                    ))
                })?
                .to_string();
            require_ident(&h_kw, &format!("syntaxes[{idx}].headers[{h_idx}].keyword"))?;
            let h_name = ho
                .get("name")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    CompilerError::type_error(format!(
                        "syntaxes[{idx}].headers[{h_idx}].name must be a string"
                    ))
                })?
                .to_string();
            require_ident(&h_name, &format!("syntaxes[{idx}].headers[{h_idx}].name"))?;
            let h_ty_val = ho.get("type").ok_or_else(|| {
                CompilerError::type_error(format!(
                    "syntaxes[{idx}].headers[{h_idx}] missing 'type'"
                ))
            })?;
            let h_ty = parse_slot_type_json(h_ty_val, None)?;
            let optional = ho
                .get("optional")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            headers.push(HeaderSpec {
                keyword: h_kw,
                name: h_name,
                ty: h_ty,
                optional,
                span: None,
            });
        }
    }

    let body_val = obj.get("body").ok_or_else(|| {
        CompilerError::type_error(format!("syntaxes[{idx}] missing 'body' object"))
    })?;
    let body = parse_block_json(body_val, &format!("syntax {keyword}"))?;

    let verify = match obj.get("verify") {
        Some(v) => {
            let name = v.as_str().ok_or_else(|| {
                CompilerError::type_error(format!("syntaxes[{idx}].verify must be a string"))
            })?;
            require_ident(name, &format!("syntaxes[{idx}].verify"))?;
            Some(name.to_string())
        }
        None => None,
    };

    Ok(SyntaxSpec {
        keyword,
        target,
        headers,
        body,
        verify,
        span: None,
    })
}

fn parse_block_json(val: &JsonValue, context: &str) -> Result<BlockSpec, CompilerError> {
    let obj = val.as_object().ok_or_else(|| {
        CompilerError::type_error(format!("block '{context}' must be a JSON object"))
    })?;
    reject_unknown_fields(
        obj,
        &["clauses", "props", "map", "constraints"],
        &format!("block '{context}'"),
    )?;

    let mut block = BlockSpec::default();

    if let Some(clauses_val) = obj.get("clauses") {
        let arr = clauses_val.as_array().ok_or_else(|| {
            CompilerError::type_error(format!("block '{context}'.clauses must be an array"))
        })?;
        for (idx, cv) in arr.iter().enumerate() {
            block.clauses.push(parse_clause_json(cv, context, idx)?);
        }
    }

    if let Some(props_val) = obj.get("props") {
        let arr = props_val.as_array().ok_or_else(|| {
            CompilerError::type_error(format!("block '{context}'.props must be an array"))
        })?;
        for (idx, pv) in arr.iter().enumerate() {
            let po = pv.as_object().ok_or_else(|| {
                CompilerError::type_error(format!(
                    "block '{context}'.props[{idx}] must be an object"
                ))
            })?;
            reject_unknown_fields(
                po,
                &["name", "type", "optional", "scope"],
                &format!("block '{context}'.props[{idx}]"),
            )?;
            let name = po
                .get("name")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    CompilerError::type_error(format!(
                        "block '{context}'.props[{idx}].name must be a string"
                    ))
                })?
                .to_string();
            require_ident(&name, &format!("block '{context}'.props[{idx}].name"))?;
            let ty_val = po.get("type").ok_or_else(|| {
                CompilerError::type_error(format!("block '{context}'.props[{idx}] missing 'type'"))
            })?;
            let ty = parse_slot_type_json(ty_val, po.get("scope").and_then(JsonValue::as_str))?;
            let optional = po
                .get("optional")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            block.props.push(PropSpec {
                name,
                ty,
                optional,
                span: None,
            });
        }
    }

    if let Some(map_val) = obj.get("map") {
        let mo = map_val.as_object().ok_or_else(|| {
            CompilerError::type_error(format!("block '{context}'.map must be an object"))
        })?;
        reject_unknown_fields(mo, &["key", "value"], &format!("block '{context}'.map"))?;
        let key_obj = mo
            .get("key")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| {
                CompilerError::type_error(format!("block '{context}'.map.key must be an object"))
            })?;
        reject_unknown_fields(
            key_obj,
            &["name", "type", "optional", "scope"],
            &format!("block '{context}'.map.key"),
        )?;
        let val_obj = mo
            .get("value")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| {
                CompilerError::type_error(format!("block '{context}'.map.value must be an object"))
            })?;
        reject_unknown_fields(
            val_obj,
            &["name", "type", "optional", "scope"],
            &format!("block '{context}'.map.value"),
        )?;
        let key_name = key_obj
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                CompilerError::type_error(format!(
                    "block '{context}'.map.key.name must be a string"
                ))
            })?
            .to_string();
        require_ident(&key_name, &format!("block '{context}'.map.key.name"))?;
        let key_ty = parse_slot_type_json(
            key_obj.get("type").ok_or_else(|| {
                CompilerError::type_error(format!("block '{context}'.map.key missing 'type'"))
            })?,
            key_obj.get("scope").and_then(JsonValue::as_str),
        )?;
        let key_optional = key_obj
            .get("optional")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let value_name = val_obj
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                CompilerError::type_error(format!(
                    "block '{context}'.map.value.name must be a string"
                ))
            })?
            .to_string();
        require_ident(&value_name, &format!("block '{context}'.map.value.name"))?;
        let value_ty = parse_slot_type_json(
            val_obj.get("type").ok_or_else(|| {
                CompilerError::type_error(format!("block '{context}'.map.value missing 'type'"))
            })?,
            val_obj.get("scope").and_then(JsonValue::as_str),
        )?;
        let value_optional = val_obj
            .get("optional")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        block.map = Some(MapEntrySpec {
            key_name,
            key_ty,
            key_optional,
            key_span: None,
            value_name,
            value_ty,
            value_optional,
            value_span: None,
            span: None,
        });
    }

    if let Some(c_val) = obj.get("constraints") {
        let arr = c_val.as_array().ok_or_else(|| {
            CompilerError::type_error(format!("block '{context}'.constraints must be an array"))
        })?;
        for (idx, cv) in arr.iter().enumerate() {
            block
                .constraints
                .push(parse_constraint_json(cv, context, idx)?);
        }
    }

    Ok(block)
}

fn parse_clause_json(
    val: &JsonValue,
    context: &str,
    idx: usize,
) -> Result<ClauseSpec, CompilerError> {
    let obj = val.as_object().ok_or_else(|| {
        CompilerError::type_error(format!(
            "block '{context}'.clauses[{idx}] must be an object"
        ))
    })?;
    reject_unknown_fields(
        obj,
        &["keyword", "pattern", "block", "block_optional"],
        &format!("block '{context}'.clauses[{idx}]"),
    )?;
    let keyword = obj
        .get("keyword")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            CompilerError::type_error(format!(
                "block '{context}'.clauses[{idx}].keyword must be a string"
            ))
        })?
        .to_string();
    require_ident(
        &keyword,
        &format!("block '{context}'.clauses[{idx}].keyword"),
    )?;

    let mut pattern = Vec::new();
    if let Some(pat_val) = obj.get("pattern") {
        let arr = pat_val.as_array().ok_or_else(|| {
            CompilerError::type_error(format!(
                "block '{context}'.clauses[{idx}].pattern must be an array"
            ))
        })?;
        for (p_idx, pv) in arr.iter().enumerate() {
            let po = pv.as_object().ok_or_else(|| {
                CompilerError::type_error(format!(
                    "block '{context}'.clauses[{idx}].pattern[{p_idx}] must be an object"
                ))
            })?;
            if let Some(glue) = po.get("glue").and_then(JsonValue::as_str) {
                reject_unknown_fields(
                    po,
                    &["glue"],
                    &format!("block '{context}'.clauses[{idx}].pattern[{p_idx}]"),
                )?;
                pattern.push(PatternItem::Glue {
                    token: glue.to_string(),
                    span: None,
                });
            } else if let Some(slot_name) = po.get("slot").and_then(JsonValue::as_str) {
                reject_unknown_fields(
                    po,
                    &["slot", "type", "optional", "scope"],
                    &format!("block '{context}'.clauses[{idx}].pattern[{p_idx}]"),
                )?;
                require_ident(
                    slot_name,
                    &format!("block '{context}'.clauses[{idx}].pattern[{p_idx}].slot"),
                )?;
                let ty_val = po.get("type").ok_or_else(|| {
                    CompilerError::type_error(format!(
                        "block '{context}'.clauses[{idx}].pattern[{p_idx}] missing 'type'"
                    ))
                })?;
                let ty = parse_slot_type_json(ty_val, po.get("scope").and_then(JsonValue::as_str))?;
                let optional = po
                    .get("optional")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                pattern.push(PatternItem::Slot {
                    name: slot_name.to_string(),
                    ty,
                    optional,
                    span: None,
                });
            } else {
                return Err(CompilerError::type_error(format!(
                    "block '{context}'.clauses[{idx}].pattern[{p_idx}] must declare 'slot' or 'glue'"
                )));
            }
        }
    }

    let block = match obj.get("block") {
        Some(v) => {
            let name = v.as_str().ok_or_else(|| {
                CompilerError::type_error(format!(
                    "block '{context}'.clauses[{idx}].block must be a string"
                ))
            })?;
            require_ident(name, &format!("block '{context}'.clauses[{idx}].block"))?;
            Some(name.to_string())
        }
        None => None,
    };
    let block_optional = obj
        .get("block_optional")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    Ok(ClauseSpec {
        keyword,
        pattern,
        block,
        block_optional,
        span: None,
    })
}

fn parse_constraint_json(
    val: &JsonValue,
    context: &str,
    idx: usize,
) -> Result<ConstraintSpec, CompilerError> {
    let obj = val.as_object().ok_or_else(|| {
        CompilerError::type_error(format!(
            "block '{context}'.constraints[{idx}] must be an object"
        ))
    })?;
    if obj.len() != 1 {
        return Err(CompilerError::type_error(format!(
            "block '{context}'.constraints[{idx}] must declare exactly one constraint kind"
        )));
    }
    if let Some(u) = obj.get("unique").and_then(JsonValue::as_array) {
        if u.is_empty() {
            return Err(CompilerError::type_error(format!(
                "block '{context}'.constraints[{idx}].unique must not be empty"
            )));
        }
        let mut fields = Vec::new();
        let mut seen = BTreeSet::new();
        for f in u {
            let s = f.as_str().ok_or_else(|| {
                CompilerError::type_error(format!(
                    "block '{context}'.constraints[{idx}].unique entries must be strings"
                ))
            })?;
            require_ident(
                s,
                &format!("block '{context}'.constraints[{idx}].unique entry"),
            )?;
            if !seen.insert(s.to_string()) {
                return Err(CompilerError::type_error(format!(
                    "block '{context}'.constraints[{idx}].unique has duplicate field '{s}'"
                )));
            }
            fields.push(s.to_string());
        }
        Ok(ConstraintSpec::Unique { fields, span: None })
    } else if obj.get("exhaustive").and_then(JsonValue::as_bool) == Some(true) {
        Ok(ConstraintSpec::Exhaustive { span: None })
    } else if let Some(m) = obj.get("required").and_then(JsonValue::as_str) {
        require_ident(m, &format!("block '{context}'.constraints[{idx}].required"))?;
        Ok(ConstraintSpec::Required {
            member: m.to_string(),
            span: None,
        })
    } else if let Some(m) = obj.get("at_most_one").and_then(JsonValue::as_str) {
        require_ident(
            m,
            &format!("block '{context}'.constraints[{idx}].at_most_one"),
        )?;
        Ok(ConstraintSpec::AtMostOne {
            member: m.to_string(),
            span: None,
        })
    } else {
        Err(CompilerError::type_error(format!(
            "unrecognized constraint in block '{context}'.constraints[{idx}]"
        )))
    }
}

fn parse_slot_type_json(
    val: &JsonValue,
    outer_scope: Option<&str>,
) -> Result<SlotType, CompilerError> {
    if let Some(s) = val.as_str() {
        return match s {
            "String" => Ok(SlotType::String),
            "Int" => Ok(SlotType::Int),
            "Float" => Ok(SlotType::Float),
            "Bool" => Ok(SlotType::Bool),
            "Ident" => Ok(SlotType::Ident),
            "Path" => Ok(SlotType::Path),
            "Call" => Ok(SlotType::Call),
            other => Err(CompilerError::type_error(format!(
                "unknown scalar slot type '{other}'"
            ))),
        };
    }

    let obj = val
        .as_object()
        .ok_or_else(|| CompilerError::type_error("slot type must be a string or object"))?;

    if obj.len() != 1
        && !(obj.len() == 2 && obj.contains_key("symbol") && obj.contains_key("scope"))
    {
        return Err(CompilerError::type_error(format!(
            "slot type object must declare exactly one type kind: {val}"
        )));
    }

    if let Some(range) = obj.get("int_range").and_then(JsonValue::as_array) {
        reject_unknown_fields(obj, &["int_range"], "int_range slot type")?;
        if range.len() != 2 {
            return Err(CompilerError::type_error(
                "int_range must be a 2-element array [min, max]",
            ));
        }
        let min = range[0]
            .as_i64()
            .ok_or_else(|| CompilerError::type_error("int_range[0] must be an integer"))?;
        let max = range[1]
            .as_i64()
            .ok_or_else(|| CompilerError::type_error("int_range[1] must be an integer"))?;
        return Ok(SlotType::IntRange { min, max });
    }

    if let Some(variants) = obj.get("enum").and_then(JsonValue::as_array) {
        reject_unknown_fields(obj, &["enum"], "enum slot type")?;
        if variants.len() < 2 {
            return Err(CompilerError::type_error(
                "enum slot type must declare at least 2 variants",
            ));
        }
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for v in variants {
            let s = v
                .as_str()
                .ok_or_else(|| CompilerError::type_error("enum variants must be strings"))?;
            require_ident(s, "enum variant")?;
            if !seen.insert(s.to_string()) {
                return Err(CompilerError::type_error(format!(
                    "duplicate enum variant '{s}'"
                )));
            }
            out.push(s.to_string());
        }
        return Ok(SlotType::Enum(out));
    }

    if let Some(branches) = obj.get("prefixed_enum").and_then(JsonValue::as_array) {
        reject_unknown_fields(obj, &["prefixed_enum"], "prefixed_enum slot type")?;
        if branches.is_empty() {
            return Err(CompilerError::type_error(
                "prefixed_enum slot type must not be empty",
            ));
        }
        let mut out = Vec::new();
        for b in branches {
            let bo = b.as_object().ok_or_else(|| {
                CompilerError::type_error("prefixed_enum entries must be objects")
            })?;
            if let Some(v) = bo.get("variant").and_then(JsonValue::as_str) {
                reject_unknown_fields(bo, &["variant"], "prefixed_enum variant")?;
                require_ident(v, "prefixed_enum variant")?;
                out.push(PrefixedEnumBranch::Variant(v.to_string()));
            } else if let Some(prefix) = bo.get("prefix").and_then(JsonValue::as_str) {
                reject_unknown_fields(bo, &["prefix", "tail"], "prefixed_enum prefix")?;
                require_ident(prefix, "prefixed_enum prefix")?;
                let tail = bo
                    .get("tail")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("Ident")
                    .to_string();
                if tail != "Ident" {
                    return Err(CompilerError::type_error(format!(
                        "prefixed_enum tail must be 'Ident', found '{tail}'"
                    )));
                }
                out.push(PrefixedEnumBranch::Prefixed {
                    prefix: prefix.to_string(),
                    tail,
                });
            } else {
                return Err(CompilerError::type_error(
                    "prefixed_enum entry must contain 'variant' or 'prefix'",
                ));
            }
        }
        return Ok(SlotType::PrefixedEnum(out));
    }

    if let Some(sym_arr) = obj.get("symbol").and_then(JsonValue::as_array) {
        reject_unknown_fields(obj, &["symbol", "scope"], "symbol slot type")?;
        if sym_arr.is_empty() {
            return Err(CompilerError::type_error(
                "symbol slot type must declare at least one kind",
            ));
        }
        let mut kinds = Vec::new();
        let mut seen = BTreeSet::new();
        for k in sym_arr {
            let ks = k
                .as_str()
                .ok_or_else(|| CompilerError::type_error("symbol kinds must be strings"))?;
            let kind = SyntaxSymbolKind::parse(ks)
                .ok_or_else(|| CompilerError::type_error(format!("unknown symbol kind '{ks}'")))?;
            if !seen.insert(kind) {
                return Err(CompilerError::type_error(format!(
                    "duplicate symbol kind '{ks}'"
                )));
            }
            kinds.push(kind);
        }
        let scope_str = outer_scope
            .or_else(|| obj.get("scope").and_then(JsonValue::as_str))
            .unwrap_or("any");
        let scope = match scope_str {
            "target" => SymbolScope::Target,
            "any" => SymbolScope::Any,
            other => {
                return Err(CompilerError::type_error(format!(
                    "unknown symbol scope '{other}'; expected 'target' or 'any'"
                )));
            }
        };
        return Ok(SlotType::Symbol { kinds, scope });
    }

    if let Some(slot) = obj.get("param_of").and_then(JsonValue::as_str) {
        reject_unknown_fields(obj, &["param_of"], "param_of slot type")?;
        require_ident(slot, "param_of slot")?;
        return Ok(SlotType::ParamOf(slot.to_string()));
    }

    if let Some(slot) = obj.get("variant_of").and_then(JsonValue::as_str) {
        reject_unknown_fields(obj, &["variant_of"], "variant_of slot type")?;
        require_ident(slot, "variant_of slot")?;
        return Ok(SlotType::VariantOf(slot.to_string()));
    }

    if let Some(arr) = obj.get("union").and_then(JsonValue::as_array) {
        reject_unknown_fields(obj, &["union"], "union slot type")?;
        if arr.len() < 2 {
            return Err(CompilerError::type_error(
                "union slot type must declare at least 2 members",
            ));
        }
        let mut members = Vec::new();
        for m in arr {
            members.push(parse_slot_type_json(m, None)?);
        }
        return Ok(SlotType::Union(members));
    }

    Err(CompilerError::type_error(format!(
        "unrecognized slot type object: {val}"
    )))
}

// ── Span-insensitive Semantic Equality (for idempotent merges) ──

fn syntax_semantically_eq(a: &SyntaxSpec, b: &SyntaxSpec) -> bool {
    syntax_to_json(a) == syntax_to_json(b)
}

fn block_semantically_eq(a: &BlockSpec, b: &BlockSpec) -> bool {
    block_to_json(a) == block_to_json(b)
}
