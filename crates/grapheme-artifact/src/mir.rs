use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use serde_json::{Map, Value as JsonValue};

/// 1-based source position recorded by the compiler.
///
/// Absent on artifacts produced before spans were stored, and on nodes the
/// parser did not locate. Not a language feature: hosts read it from errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirSpan {
    /// 1-based line.
    pub line: u32,
    /// 1-based column.
    pub column: u32,
}

use super::capability::Capability;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirProgram {
    pub functions: Vec<MirFunction>,
    pub capabilities: Vec<Capability>,
    /// `state` stores declared by the program (RFC-0007 Part A).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stores: Vec<MirStore>,
    /// `view` declarations. Compiler documents use [`VIEW_IR_COMPILER_VERSION`]
    /// (`$if` / `$for` nodes). Expanded session trees stay [`VIEW_IR_VERSION`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<MirView>,
    /// UI glyphs: `glyph Name on Store { … }` (RFC-0007 Part H).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_glyphs: Vec<MirUiGlyph>,
    /// User `error` declarations. Absent on artifacts that predate `throws`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<MirErrorDef>,
    /// Top-level `const NAME = literal` (adopted 2026-12-17).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consts: Vec<MirConst>,
    /// `theme Name { … }` blocks, including optional dark overrides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub themes: Vec<MirTheme>,
    /// Top-level `style Name { … }` blocks, already type-checked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_styles: Vec<MirNamedStyle>,
    /// `database` declarations (RFC-0018).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<MirDatabase>,
    /// Verified declarative syntax extensions (RFC-0021).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<MirExtension>,
}

/// Version tag for compiler `--emit ext-ir` documents (RFC-0021).
pub const EXT_IR_VERSION: &str = "grapheme-ext/1";

/// Resolved `on <Target>` metadata on a [`MirExtension`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirExtensionTarget {
    pub name: String,
    pub kind: String,
}

/// One compiler-verified parameter on a [`MirResolvedOperation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirResolvedParam {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    pub required: bool,
}

/// Compiler-enriched metadata for a resolved `Query`, `Mutation`, or `Task` symbol slot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirResolvedOperation {
    pub symbol: String,
    pub decl_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<MirResolvedParam>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

/// Compiler-enriched metadata for a non-operation resolved symbol slot (`Error`, `Enum`, `Struct`, etc.).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirResolvedSymbol {
    pub symbol: String,
    pub decl_kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
}

/// Structured call capture for a `Call` slot (`RequestId`, `Cors(origins: [...])`, `Auth("billing:read")`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirCallValue {
    pub call: String,
    #[serde(default)]
    pub args: BTreeMap<String, JsonValue>,
}

/// One typed slot value recorded in `grapheme-ext/1`.
///
/// Serialization stays untagged to match the RFC-0021 wire examples.
/// Deserialization dispatches on object keys and `decl_kind` so `Symbol`
/// values with `variants` are not mistaken for `Operation`, and literal
/// objects are not mistaken for `Call` / `Prefixed` / `Variant`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum MirExtensionSlotValue {
    Operation(MirResolvedOperation),
    Symbol(MirResolvedSymbol),
    Call(MirCallValue),
    Prefixed { prefix: String, field: String },
    Variant { variant: String },
    Literal(JsonValue),
}

impl<'de> Deserialize<'de> for MirExtensionSlotValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = JsonValue::deserialize(deserializer)?;
        slot_value_from_json(value).map_err(serde::de::Error::custom)
    }
}

fn slot_value_from_json(value: JsonValue) -> Result<MirExtensionSlotValue, String> {
    let JsonValue::Object(map) = &value else {
        return Ok(MirExtensionSlotValue::Literal(value));
    };

    if map.contains_key("decl_kind") && map.contains_key("symbol") {
        let kind = map
            .get("decl_kind")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let is_operation = matches!(kind, "Query" | "Mutation" | "Task")
            || map.contains_key("params")
            || map.contains_key("return_type")
            || map.contains_key("throws")
            || map.contains_key("capabilities")
            || map.contains_key("target");
        return if is_operation {
            serde_json::from_value(value)
                .map(MirExtensionSlotValue::Operation)
                .map_err(|e| e.to_string())
        } else {
            serde_json::from_value(value)
                .map(MirExtensionSlotValue::Symbol)
                .map_err(|e| e.to_string())
        };
    }

    if map.contains_key("call") && (map.len() == 1 || (map.len() == 2 && map.contains_key("args")))
    {
        return serde_json::from_value(value)
            .map(MirExtensionSlotValue::Call)
            .map_err(|e| e.to_string());
    }

    if map.len() == 2 && map.contains_key("prefix") && map.contains_key("field") {
        let prefix = map
            .get("prefix")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "prefixed slot 'prefix' must be a string".to_string())?
            .to_string();
        let field = map
            .get("field")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "prefixed slot 'field' must be a string".to_string())?
            .to_string();
        return Ok(MirExtensionSlotValue::Prefixed { prefix, field });
    }

    if map.len() == 1
        && let Some(variant) = map.get("variant").and_then(JsonValue::as_str)
    {
        return Ok(MirExtensionSlotValue::Variant {
            variant: variant.to_string(),
        });
    }

    Ok(MirExtensionSlotValue::Literal(value))
}

/// One key-value mapping entry inside a `map` block (`NotFound => 404`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirExtensionMapEntry {
    pub key: MirExtensionSlotValue,
    pub value: MirExtensionSlotValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<MirSpan>,
}

/// One lowered item inside a [`MirExtension`] or nested clause block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MirExtensionItem {
    Clause {
        clause: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        slots: BTreeMap<String, MirExtensionSlotValue>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        children: Vec<MirExtensionItem>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        entries: Vec<MirExtensionMapEntry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        span: Option<MirSpan>,
    },
    Prop {
        name: String,
        value: MirExtensionSlotValue,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        span: Option<MirSpan>,
    },
}

/// A verified declarative syntax extension lowered into MIR (RFC-0021).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirExtension {
    pub schema: String,
    pub keyword: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<MirExtensionTarget>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, MirExtensionSlotValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<MirExtensionItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<MirExtensionMapEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<MirSpan>,
}

/// A program's lowered declarative syntax extensions as a versioned compiler
/// Extension IR document (`grapheme-ext/1`).
pub fn ext_ir_document(extensions: &[MirExtension]) -> JsonValue {
    serde_json::json!({
        "$ir": EXT_IR_VERSION,
        "extensions": extensions,
    })
}

/// Version tag for compiler `--emit data-ir` documents (RFC-0018).
pub const DATA_IR_VERSION: &str = "grapheme-data/1";

/// A `database` declaration lowered into MIR (RFC-0018).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirDatabase {
    pub name: String,
    pub tables: Vec<MirTable>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<MirRelation>,
}

/// One table in a [`MirDatabase`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirTable {
    pub name: String,
    pub row_type: String,
    pub key_field: String,
    pub columns: Vec<MirColumn>,
}

/// One column on a [`MirTable`], derived from its row struct.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirColumn {
    pub name: String,
    pub type_name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// One foreign-key relation `from_table.from_column -> to_table.to_column`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirRelation {
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirJoinKind {
    Inner,
    Left,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirJoin {
    pub kind: MirJoinKind,
    pub table: String,
    pub alias: String,
    pub on: MirDataExpr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirSortDir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirOrderBy {
    pub expr: MirDataExpr,
    pub dir: MirSortDir,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MirSelect {
    Alias {
        alias: String,
    },
    Expr {
        expr: MirDataExpr,
    },
    Struct {
        type_name: String,
        fields: Vec<(String, MirDataExpr)>,
    },
}

/// Typed relational expression in `grapheme-data/1` IR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MirDataExpr {
    Literal {
        value: JsonValue,
    },
    Param {
        name: String,
    },
    Column {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
        field: String,
    },
    Unary {
        op: String,
        expr: Box<MirDataExpr>,
    },
    Binary {
        op: String,
        left: Box<MirDataExpr>,
        right: Box<MirDataExpr>,
    },
}

/// Lowered relational `query ... on Database` plan (RFC-0018).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirQueryPlan {
    pub database: String,
    pub table: String,
    pub alias: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joins: Vec<MirJoin>,
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<MirDataExpr>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order_by: Vec<MirOrderBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<MirDataExpr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub take: Option<MirDataExpr>,
    pub select: MirSelect,
    pub return_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirMutationKind {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirReturning {
    One,
    Many,
    Count,
    None,
}

/// Lowered relational `mutation ... on Database` plan (RFC-0018).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirMutationPlan {
    pub database: String,
    pub kind: MirMutationKind,
    pub table: String,
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<MirDataExpr>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<(String, MirDataExpr)>,
    pub returning: MirReturning,
    pub return_type: String,
}

/// A program's databases and relational query/mutation plans as a versioned
/// compiler Data IR document (`grapheme-data/1`).
pub fn data_ir_document(databases: &[MirDatabase], functions: &[MirFunction]) -> JsonValue {
    let mut plans = Vec::new();
    for func in functions {
        let Some(db_name) = &func.database else {
            continue;
        };
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    MirInst::DataQuery { plan } => {
                        plans.push(serde_json::json!({
                            "name": func.name,
                            "kind": "query",
                            "database": db_name,
                            "params": func.params,
                            "plan": plan,
                        }));
                    }
                    MirInst::DataMutation { plan } => {
                        plans.push(serde_json::json!({
                            "name": func.name,
                            "kind": "mutation",
                            "database": db_name,
                            "params": func.params,
                            "plan": plan,
                        }));
                    }
                    _ => {}
                }
            }
        }
    }
    serde_json::json!({
        "$ir": DATA_IR_VERSION,
        "databases": databases,
        "plans": plans,
    })
}

/// A static `const` literal. View IR inlines the value and also records it here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirConst {
    pub name: String,
    pub type_name: String,
    pub value: JsonValue,
}

/// One theme token. `dark`, when set, replaces `value` in the adaptive override.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirThemeToken {
    pub name: String,
    pub value: JsonValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dark: Option<JsonValue>,
}

/// `theme Name`. Keys are referenced as `Name.key` (`{ "$theme", "$key" }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirTheme {
    pub name: String,
    pub tokens: Vec<MirThemeToken>,
}

/// A named style after type-checking. Element `style Name` merges this object
/// under an inline `style { … }`, with inline keys winning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirNamedStyle {
    pub name: String,
    pub style: JsonValue,
}

/// A record-shaped `error` type. `message` is always one of the fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirErrorDef {
    pub name: String,
    pub fields: Vec<MirErrorField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirErrorField {
    pub name: String,
    /// Scalar name, list form such as `[Int]`, or a named type.
    pub type_name: String,
}

/// A UI application rooted on a store (RFC-0007 Part H).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirUiGlyph {
    pub name: String,
    pub store: String,
    /// View that is the glyph's rendered root (a declared view or a synthetic one).
    pub root: String,
    /// Executables and views reachable outside the rendered tree via `expose`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expose: Vec<String>,
    /// `glyph Name on Store theme ThemeName`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

/// Expanded runtime View IR (render / mount). `if` and `for` are already gone.
pub const VIEW_IR_VERSION: &str = "grapheme-ui/1";

/// Compiler `--emit view-ir` documents. Additive over v1: nodes may be `$if`
/// or `$for` and have neither `$prim` nor `$view` (RFC-0007 C.7).
pub const VIEW_IR_COMPILER_VERSION: &str = "grapheme-ui/2";

/// A program's views as a versioned compiler View IR document.
pub fn view_ir_document(views: &[MirView]) -> JsonValue {
    serde_json::json!({ "$ir": VIEW_IR_COMPILER_VERSION, "views": views })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirView {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// `view Name(a: T, b: T = default)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<MirViewParam>,
    /// `slot name` declarations, in source order. Each is placed by a `$slot` node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<String>,
    pub root: MirViewNode,
}

/// A bare typed view parameter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirViewParam {
    pub name: String,
    /// Scalar name, list form such as `[String]`, or a declared struct or enum.
    pub type_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<JsonValue>,
}

/// One View IR node: a primitive (`$prim`) or a reference to another view (`$view`).
/// Prop and binding argument values are unevaluated expressions over `$state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirViewNode {
    #[serde(rename = "$prim", default, skip_serializing_if = "Option::is_none")]
    pub prim: Option<String>,
    #[serde(rename = "$view", default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    /// Conditional child. The condition must be `Bool` (RFC-0007 C.7).
    #[serde(rename = "$if", default, skip_serializing_if = "Option::is_none")]
    pub when: Option<JsonValue>,
    /// `else` branch of `$if`. Empty when the `if` has no `else`.
    #[serde(rename = "$else", default, skip_serializing_if = "Vec::is_empty")]
    pub else_children: Vec<MirViewNode>,
    /// Repeated child template (RFC-0007 C.7).
    #[serde(rename = "$for", default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<MirViewFor>,
    /// Stable identity within the rendered tree; derived from the view name and child names.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub props: Map<String, JsonValue>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub events: BTreeMap<String, MirViewBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<MirViewNode>,
    /// This node is the hole where slot `name` is placed. The caller's `$fills` child replaces it.
    #[serde(rename = "$slot", default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    /// On a child of a view call: the slot name this subtree fills.
    #[serde(rename = "$fills", default, skip_serializing_if = "Option::is_none")]
    pub fills: Option<String>,
    /// Position of this element in the source, when the compiler recorded one.
    /// Not part of the serialized view IR. A JSON round trip leaves it unset.
    #[serde(skip)]
    pub span: Option<MirSpan>,
}

/// `for $item in source key key_expr { … }` lowered into View IR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirViewFor {
    pub item: String,
    /// `for $item, $index` — the index binding, when the source writes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    pub source: JsonValue,
    pub key: JsonValue,
}

/// `on event: Target(args)`: the mutation/task an event invokes, with its bound
/// arguments. Params listed in [`Self::payload_params`] are supplied at invoke
/// time (e.g. TextField `change` → `value`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirViewBinding {
    #[serde(rename = "$action")]
    pub target: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub args: Map<String, JsonValue>,
    /// Parameter names the event payload must supply (RFC-0007 Part D).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub payload_params: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirStore {
    pub name: String,
    pub fields: Vec<MirStoreField>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirStoreFieldKind {
    Plain,
    Const,
    Transient,
    Derive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirStoreField {
    pub name: String,
    pub kind: MirStoreFieldKind,
    pub type_name: String,
    /// Default value expression for stored fields; computed expression for derives.
    pub value: JsonValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<MirLifecycle>,
}

/// The `state_machine` governing a lifecycle field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirLifecycle {
    pub machine: String,
    pub transitions: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminals: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirParam {
    pub name: String,
    #[serde(default)]
    pub type_name: Option<String>,
    #[serde(default)]
    pub default: Option<JsonValue>,
    pub required: bool,
    /// True for `mut name: T` exclusive mutable borrow parameter (RFC-0009).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_mut: bool,
    /// True for `name: ref T` scoped read borrow parameter (RFC-0009).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_ref: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirFunction {
    pub name: String,
    pub kind: MirFunctionKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<MirParam>,
    #[serde(default)]
    pub retry_config: Option<MirRetryConfig>,
    #[serde(default)]
    pub timeout_config: Option<MirTimeoutConfig>,
    #[serde(default)]
    pub intent_config: Option<MirIntentConfig>,
    pub loop_config: Option<MirLoopConfig>,
    pub blocks: Vec<MirBlock>,
    /// Store this function is declared `on`; its runs commit store revisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// Database this function is declared `on` (RFC-0018).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Lifecycle field -> the states this function can run from. The compiler
    /// infers it from the function's transitions; the runtime refuses an invoke
    /// from any other state before running it. A field that is absent is
    /// unconstrained.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub from_states: BTreeMap<String, Vec<String>>,
    /// Position of this function's name in the source, when the compiler recorded one.
    /// Not part of the serialized MIR. A JSON round trip leaves it unset.
    #[serde(skip)]
    pub span: Option<MirSpan>,
    /// Declared `throws` type names, in source order. Empty when the op does not throw.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<String>,
    /// RFC-0009 `on param | ...` provenance anchors for returned references / `ref struct`s.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub return_on: Vec<String>,
    /// Serialized statement body for VM execution. Pipeline functions omit this.
    /// Ownership CFG MIR remains on `blocks` for verification and native backends;
    /// the interpreter uses this body so `return` values reach the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirIntentConfig {
    pub goal: Option<String>,
    pub risk: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirRetryConfig {
    pub max: u32,
    pub backoff_ms: Option<u32>,
    pub on_fail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirTimeoutConfig {
    pub ms: u32,
    pub on_timeout: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirLoopConfig {
    pub max: Option<u32>,
    pub each: Option<String>,
    pub until: Option<MirLoopUntil>,
    pub merge: MirLoopMergeMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirLoopMergeMode {
    Replace,
    Append,
    Reduce,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirLoopUntil {
    pub field: String,
    pub eq: JsonValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MirFunctionKind {
    Query,
    Mutation,
    /// Store-bound effect workflow (RFC-0007 Part F). May call capabilities;
    /// each `apply`/`transition` commits its own revision.
    Task,
    Subscription,
    Fragment,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirBlock {
    pub id: u32,
    pub instructions: Vec<MirInst>,
    pub terminator: MirTerminator,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirCompareOp {
    #[default]
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
}

/// Borrow access mode for [`MirInst::Borrow`] (RFC-0009).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirOwnershipMode {
    Read,
    Mut,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MirInst {
    Call {
        module: Option<String>,
        op: String,
        capability: Capability,
        arg_count: u16,
        args: JsonValue,
        stores_state: bool,
    },
    BranchCall {
        field: String,
        #[serde(default)]
        cmp: MirCompareOp,
        #[serde(alias = "eq")]
        value: JsonValue,
        then_target: String,
        else_target: Option<String>,
        max_depth: Option<u32>,
    },
    MatchCall {
        field: String,
        cases: Vec<MirMatchCase>,
        default_target: MirMatchTarget,
        max_depth: Option<u32>,
    },
    UsingEnter {
        scope_id: u32,
        activations: Vec<MirTagActivation>,
    },
    UsingExit {
        scope_id: u32,
    },
    /// Initialize an owned slot with a newly constructed rvalue (RFC-0009).
    SlotInit {
        slot: u32,
    },
    /// Copy/share a value (COW RC increment for heap values; bitcopy for scalars).
    Copy {
        dst: u32,
        src: u32,
    },
    /// Transfer ownership without RC increment; `src` slot becomes uninitialized.
    Move {
        dst: u32,
        src: u32,
    },
    /// Create a scoped borrow (zero-copy view or exclusive mutable reference) into `src`.
    Borrow {
        dst: u32,
        src: u32,
        mode: MirOwnershipMode,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        path: Vec<String>,
    },
    /// Combine multiple source borrow/value slots into a single view/aggregate borrow
    /// (e.g., `ref struct` construction or multi-anchor `on a | b` call results).
    AggregateBorrow {
        dst: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<u32>,
    },
    /// Explicitly terminate an active borrow created in `slot`.
    ReleaseBorrow {
        slot: u32,
    },
    /// Deterministically drop/release an owned slot (RC decrement / cleanup).
    Drop {
        slot: u32,
    },
    /// Declarative relational query against a `database` (RFC-0018).
    DataQuery {
        plan: Box<MirQueryPlan>,
    },
    /// Declarative relational mutation against a `database` (RFC-0018).
    DataMutation {
        plan: Box<MirMutationPlan>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirTagActivation {
    pub tag: String,
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub mutability: Option<String>,
    pub fields: JsonValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirMatchCase {
    pub eq: JsonValue,
    pub then_target: MirMatchTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MirMatchTarget {
    Target(String),
    Nested {
        field: String,
        cases: Vec<MirMatchCase>,
        default_target: Box<MirMatchTarget>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirTerminator {
    /// Legacy pipeline return (and implicit statement-body exit).
    ReturnState,
    /// Unconditional jump to target basic block `target` (branch merges, loop back-edges).
    Goto { target: u32 },
    /// Conditional branch to `then_block` or `else_block`.
    Branch { then_block: u32, else_block: u32 },
    /// Multi-way branch (`match` arms) to `targets`.
    Switch { targets: Vec<u32> },
    /// Explicit statement-body return (optionally carrying returned `slot` for escape verification).
    Return {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<u32>,
    },
    /// Error / unwind exit (`fail` or `?` propagation) after running LIFO cleanup drops.
    Unwind,
}

#[cfg(test)]
mod extension_slot_value_tests {
    use super::*;
    use serde_json::json;

    fn roundtrip(value: &MirExtensionSlotValue) -> MirExtensionSlotValue {
        let encoded = serde_json::to_value(value).expect("serialize slot");
        serde_json::from_value(encoded).expect("deserialize slot")
    }

    #[test]
    fn mir_extension_slot_value_roundtrips_every_variant() {
        let operation = MirExtensionSlotValue::Operation(MirResolvedOperation {
            symbol: "GetClaim".into(),
            decl_kind: "Query".into(),
            target: Some("Billing".into()),
            params: vec![MirResolvedParam {
                name: "id".into(),
                type_name: "String".into(),
                required: true,
            }],
            return_type: Some("Claim?".into()),
            throws: vec!["ClaimError".into()],
            capabilities: vec![],
        });
        let symbol = MirExtensionSlotValue::Symbol(MirResolvedSymbol {
            symbol: "ClaimError".into(),
            decl_kind: "Error".into(),
            variants: vec!["NotFound".into(), "Validation".into()],
        });
        let call = MirExtensionSlotValue::Call(MirCallValue {
            call: "Cors".into(),
            args: [("origins".into(), json!(["https://app.example.com"]))]
                .into_iter()
                .collect(),
        });
        let prefixed = MirExtensionSlotValue::Prefixed {
            prefix: "path".into(),
            field: "id".into(),
        };
        let variant = MirExtensionSlotValue::Variant {
            variant: "body".into(),
        };
        let literal_str = MirExtensionSlotValue::Literal(json!("/health"));
        let literal_obj = MirExtensionSlotValue::Literal(json!({"call": "not-a-call", "extra": 1}));
        let literal_variantish =
            MirExtensionSlotValue::Literal(json!({"variant": "body", "extra": true}));

        for value in [
            operation,
            symbol,
            call,
            prefixed,
            variant,
            literal_str,
            literal_obj,
            literal_variantish,
        ] {
            assert_eq!(roundtrip(&value), value);
        }
    }

    #[test]
    fn symbol_with_variants_does_not_deserialize_as_operation() {
        let raw = json!({
            "symbol": "ClaimError",
            "decl_kind": "Error",
            "variants": ["NotFound", "Validation"]
        });
        let decoded: MirExtensionSlotValue = serde_json::from_value(raw).unwrap();
        match decoded {
            MirExtensionSlotValue::Symbol(sym) => {
                assert_eq!(sym.variants, vec!["NotFound", "Validation"]);
            }
            other => panic!("expected Symbol, got {other:?}"),
        }
    }
}
