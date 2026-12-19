//! Evaluated view tree (grapheme-ui design, phase P1).
//!
//! [`crate::StoreSession`] builds an [`EvalTree`] instead of a `serde_json::Value`
//! per node. [`EvalTree::to_json`] is the `grapheme-ui/1` document that
//! [`crate::AppSnapshot::ir`] and [`crate::AppSnapshot::ir_json`] expose.
//! Keys, action ids, and that JSON document stay as they are today.
//!
//! Store field values are [`crate::store_value::StoreValue`]. View evaluation
//! reads them directly. JSON is produced when a snapshot or `ir` export asks
//! for it.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use grapheme_artifact::VIEW_IR_VERSION;
use serde_json::{Map, Number, Value as JsonValue};

use crate::store_session::ViewAction;

/// Index of a string in a [`StringInterner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Interned(pub u32);

/// Index of an [`EvalNode`] in an [`EvalTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

/// A string table, optionally layered over a frozen, shared base.
///
/// A session keeps the strings its program names in a base table that never
/// changes after load. Each evaluated tree gets its own layer over that base
/// for the strings it computes, so evaluation never copies or grows the base,
/// and a tree's computed strings are freed with the tree.
#[derive(Debug, Clone, Default)]
pub struct StringInterner {
    base: Option<Arc<StringInterner>>,
    /// Ids below this resolve in `base`.
    offset: u32,
    strings: Vec<String>,
    index: HashMap<String, u32>,
}

impl StringInterner {
    /// An empty table whose lookups fall back to `base`.
    pub(crate) fn layered(base: Arc<StringInterner>) -> Self {
        let offset = u32::try_from(base.len()).expect("string interner overflow");
        Self {
            base: Some(base),
            offset,
            strings: Vec::new(),
            index: HashMap::new(),
        }
    }

    /// The id of `value`, inserting it when it is new.
    pub fn intern(&mut self, value: &str) -> Interned {
        if let Some(id) = self.lookup(value) {
            return id;
        }
        let id = u32::try_from(self.strings.len())
            .ok()
            .and_then(|local| local.checked_add(self.offset))
            .expect("string interner overflow");
        self.strings.push(value.to_string());
        self.index.insert(value.to_string(), id);
        Interned(id)
    }

    /// The id of `value` when it is already in the table or its base.
    pub fn lookup(&self, value: &str) -> Option<Interned> {
        if let Some(id) = self.base.as_ref().and_then(|base| base.lookup(value)) {
            return Some(id);
        }
        self.index.get(value).copied().map(Interned)
    }

    /// The string for `id`.
    pub fn resolve(&self, id: Interned) -> &str {
        if id.0 < self.offset {
            return self.base.as_ref().map_or("", |base| base.resolve(id));
        }
        self.strings
            .get((id.0 - self.offset) as usize)
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Number of distinct strings, including the base's.
    pub fn len(&self) -> usize {
        self.offset as usize + self.strings.len()
    }

    /// True when neither this table nor its base holds a string.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of strings this table holds itself, not counting the base.
    pub fn own_len(&self) -> usize {
        self.strings.len()
    }

    /// Heap bytes this table holds itself, by capacity: every string twice
    /// (the list and the index key) plus both tables' slots. The shared base
    /// is not counted. Allocator overhead is not counted either, so this is a
    /// lower bound on what the allocator gave out.
    pub fn heap_bytes(&self) -> usize {
        let text: usize = self
            .strings
            .iter()
            .chain(self.index.keys())
            .map(String::capacity)
            .sum();
        let list = self.strings.capacity() * std::mem::size_of::<String>();
        // hashbrown stores one control byte per bucket next to each slot.
        let index = self.index.capacity() * (std::mem::size_of::<(String, u32)>() + 1);
        text + list + index
    }

    /// Heap bytes of the shared base, as [`Self::heap_bytes`] counts them.
    pub fn base_heap_bytes(&self) -> usize {
        self.base
            .as_ref()
            .map_or(0, |base| base.heap_bytes() + base.base_heap_bytes())
    }
}

/// One evaluated view. `nodes` is an arena; [`Self::root`] indexes it.
///
/// `evaluated` is false only for the placeholder left by deserialization or
/// [`Default`]. Session snapshots set it, and [`crate::AppSnapshot::ir_json`]
/// then exports [`Self::to_json`].
#[derive(Debug, Clone)]
pub struct EvalTree {
    pub root: NodeId,
    nodes: Vec<EvalNode>,
    intern: Arc<StringInterner>,
    evaluated: bool,
}

impl Default for EvalTree {
    fn default() -> Self {
        let mut intern = StringInterner::default();
        let key = intern.intern("");
        Self {
            root: NodeId(0),
            nodes: vec![EvalNode {
                prim: None,
                key,
                role: None,
                view: None,
                props: PropMap::default(),
                events: EventMap::default(),
                children: Vec::new(),
                reads: FieldSet::default(),
            }],
            intern: Arc::new(intern),
            evaluated: false,
        }
    }
}

impl PartialEq for EvalTree {
    fn eq(&self, other: &Self) -> bool {
        self.to_json() == other.to_json() && self.read_names() == other.read_names()
    }
}

impl EvalTree {
    /// This tree was produced by evaluation or [`Self::from_json`], not [`Default`].
    pub fn is_evaluated(&self) -> bool {
        self.evaluated
    }

    /// Node count, including the root.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// No nodes. The placeholder from [`Default`] has one blank node.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The root node.
    pub fn root(&self) -> &EvalNode {
        self.node(self.root)
    }

    /// The node at `id`.
    ///
    /// # Panics
    ///
    /// Panics when `id` was not issued by this tree.
    pub fn node(&self, id: NodeId) -> &EvalNode {
        &self.nodes[id.0 as usize]
    }

    /// Every node, in arena order. Children are stored earlier than their parent.
    pub fn nodes(&self) -> &[EvalNode] {
        &self.nodes
    }

    /// The string table this tree resolves against: the strings this
    /// evaluation computed, layered over the program's shared table.
    pub fn interner(&self) -> &StringInterner {
        &self.intern
    }

    /// The string for `id`.
    pub fn resolve(&self, id: Interned) -> &str {
        self.intern.resolve(id)
    }

    /// `{ "$ir": "grapheme-ui/1", "root": node }`, the same document as `AppSnapshot::ir`.
    pub fn to_json(&self) -> JsonValue {
        serde_json::json!({
            "$ir": VIEW_IR_VERSION,
            "root": self.node_json(self.root),
        })
    }

    /// Parse a document from [`Self::to_json`]. Reads are empty: the JSON export
    /// does not carry them.
    pub fn from_json(value: &JsonValue) -> Result<Self, String> {
        let root = value
            .get("root")
            .ok_or_else(|| "view document is missing root".to_string())?;
        let mut intern = StringInterner::default();
        let mut builder = TreeBuilder::default();
        let root = node_from_json(root, &mut builder, &mut intern)?;
        Ok(builder.finish(root, Arc::new(intern)))
    }

    fn read_names(&self) -> Vec<Vec<String>> {
        self.nodes
            .iter()
            .map(|node| {
                node.reads
                    .fields
                    .iter()
                    .map(|id| self.resolve(*id).to_string())
                    .collect()
            })
            .collect()
    }

    fn node_json(&self, id: NodeId) -> JsonValue {
        let node = self.node(id);
        let mut map = Map::new();
        if let Some(prim) = node.prim {
            map.insert("$prim".to_string(), JsonValue::from(self.resolve(prim)));
        }
        if !node.children.is_empty() {
            let children = node
                .children
                .iter()
                .map(|child| self.node_json(*child))
                .collect();
            map.insert("children".to_string(), JsonValue::Array(children));
        }
        if !node.events.is_empty() {
            map.insert("events".to_string(), node.events.to_json(&self.intern));
        }
        map.insert("key".to_string(), JsonValue::from(self.resolve(node.key)));
        if !node.props.is_empty() {
            map.insert("props".to_string(), node.props.to_json(&self.intern));
        }
        if let Some(role) = node.role {
            map.insert("role".to_string(), JsonValue::from(self.resolve(role)));
        }
        if let Some(view) = node.view {
            map.insert("view".to_string(), JsonValue::from(self.resolve(view)));
        }
        JsonValue::Object(map)
    }

    pub(crate) fn intern_mut(&mut self) -> &mut StringInterner {
        Arc::make_mut(&mut self.intern)
    }
}

/// A realized element. `if` and `for` are already expanded.
#[derive(Debug, Clone)]
pub struct EvalNode {
    /// Element name (`Button`, `Text`, …). Absent only on a placeholder node.
    pub prim: Option<Interned>,
    /// Runtime identity: parent key + child name, `for` item key, or ordinal.
    pub key: Interned,
    pub role: Option<Interned>,
    /// Set when this node was produced by a `$view` reference.
    pub view: Option<Interned>,
    pub props: PropMap,
    pub events: EventMap,
    pub children: Vec<NodeId>,
    /// Store fields read while evaluating this node's props, events, and the
    /// `if` / `for` controls it expanded. Unused until incremental eval.
    pub reads: FieldSet,
}

impl EvalNode {
    /// Element name, when this node has one.
    pub fn prim<'a>(&self, tree: &'a EvalTree) -> Option<&'a str> {
        self.prim.map(|id| tree.resolve(id))
    }

    /// Runtime key.
    pub fn key<'a>(&self, tree: &'a EvalTree) -> &'a str {
        tree.resolve(self.key)
    }

    /// Accessibility role from the catalog, when the element has one.
    pub fn role<'a>(&self, tree: &'a EvalTree) -> Option<&'a str> {
        self.role.map(|id| tree.resolve(id))
    }

    /// View name, when a `$view` reference produced this node.
    pub fn view_name<'a>(&self, tree: &'a EvalTree) -> Option<&'a str> {
        self.view.map(|id| tree.resolve(id))
    }

    /// Child node ids, in source order.
    pub fn children(&self) -> &[NodeId] {
        &self.children
    }

    /// Prop `name`, when the element set it.
    pub fn prop<'a>(&'a self, tree: &EvalTree, name: &str) -> Option<&'a PropValue> {
        self.props.get(&tree.intern, name)
    }

    /// String prop, when the value is a string.
    pub fn prop_str<'a>(&self, tree: &'a EvalTree, name: &str) -> Option<&'a str> {
        self.prop(tree, name).and_then(|value| value.as_str(tree))
    }

    /// Bool prop.
    pub fn prop_bool(&self, tree: &EvalTree, name: &str) -> Option<bool> {
        self.prop(tree, name).and_then(PropValue::as_bool)
    }

    /// Numeric prop as `f64`. Integers convert exactly when they fit.
    pub fn prop_f64(&self, tree: &EvalTree, name: &str) -> Option<f64> {
        self.prop(tree, name).and_then(PropValue::as_f64)
    }

    /// The text a label would show for this prop: strings unquoted, everything
    /// else in compact JSON.
    pub fn prop_display(&self, tree: &EvalTree, name: &str) -> Option<String> {
        self.prop(tree, name)
            .map(|value| value.display(&tree.intern))
    }

    /// Binding for `event` (`click`, `change`, …).
    pub fn event<'a>(&'a self, tree: &EvalTree, event: &str) -> Option<&'a EventBinding> {
        self.events.get(&tree.intern, event)
    }

    /// Action id written onto `event`, after binding epochs are assigned.
    pub fn event_id<'a>(&self, tree: &'a EvalTree, event: &str) -> Option<&'a str> {
        self.event(tree, event)
            .and_then(|binding| binding.id)
            .map(|id| tree.resolve(id))
    }

    /// Store fields recorded in [`Self::reads`].
    pub fn read_fields<'a>(&self, tree: &'a EvalTree) -> Vec<&'a str> {
        self.reads
            .fields
            .iter()
            .map(|id| tree.resolve(*id))
            .collect()
    }
}

/// Props keyed by interned name. Lookup is by the name string.
#[derive(Debug, Clone, Default)]
pub struct PropMap {
    pub(crate) entries: Vec<(Interned, PropValue)>,
}

impl PropMap {
    /// No props.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `(name, value)` in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (Interned, &PropValue)> {
        self.entries.iter().map(|(name, value)| (*name, value))
    }

    pub(crate) fn get<'a>(&'a self, intern: &StringInterner, name: &str) -> Option<&'a PropValue> {
        self.entries
            .iter()
            .find(|(id, _)| intern.resolve(*id) == name)
            .map(|(_, value)| value)
    }

    fn to_json(&self, intern: &StringInterner) -> JsonValue {
        let mut map = Map::new();
        for (name, value) in &self.entries {
            map.insert(intern.resolve(*name).to_string(), value.to_json(intern));
        }
        JsonValue::Object(map)
    }

    fn from_object(map: &Map<String, JsonValue>, intern: &mut StringInterner) -> Self {
        let mut entries = Vec::with_capacity(map.len());
        for (name, value) in map {
            entries.push((intern.intern(name), classify_value(value, intern)));
        }
        Self { entries }
    }
}

/// One bound event. `id` is filled when epochs are assigned
/// (`nodeKey#event@epoch`).
#[derive(Debug, Clone)]
pub struct EventBinding {
    pub target: Interned,
    pub args: PropMap,
    pub payload_params: Vec<Interned>,
    pub id: Option<Interned>,
}

impl EventBinding {
    /// Mutation or task this event calls.
    pub fn target<'a>(&self, tree: &'a EvalTree) -> &'a str {
        tree.resolve(self.target)
    }

    /// Action id, once the snapshot has been bound.
    pub fn action_id<'a>(&self, tree: &'a EvalTree) -> Option<&'a str> {
        self.id.map(|id| tree.resolve(id))
    }

    /// Payload parameter names the event expects at invoke time.
    pub fn payload_params<'a>(&self, tree: &'a EvalTree) -> Vec<&'a str> {
        self.payload_params
            .iter()
            .map(|id| tree.resolve(*id))
            .collect()
    }
}

/// Events keyed by interned event name.
#[derive(Debug, Clone, Default)]
pub struct EventMap {
    pub(crate) entries: Vec<(Interned, EventBinding)>,
}

impl EventMap {
    /// No events.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `(event, binding)` in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (Interned, &EventBinding)> {
        self.entries.iter().map(|(name, binding)| (*name, binding))
    }

    pub(crate) fn get<'a>(
        &'a self,
        intern: &StringInterner,
        name: &str,
    ) -> Option<&'a EventBinding> {
        self.entries
            .iter()
            .find(|(id, _)| intern.resolve(*id) == name)
            .map(|(_, binding)| binding)
    }

    fn to_json(&self, intern: &StringInterner) -> JsonValue {
        let mut map = Map::new();
        for (name, binding) in &self.entries {
            let mut event = Map::new();
            event.insert(
                "$action".to_string(),
                JsonValue::from(intern.resolve(binding.target)),
            );
            event.insert("args".to_string(), binding.args.to_json(intern));
            if let Some(id) = binding.id {
                event.insert("id".to_string(), JsonValue::from(intern.resolve(id)));
            }
            if !binding.payload_params.is_empty() {
                let params = binding
                    .payload_params
                    .iter()
                    .map(|id| JsonValue::from(intern.resolve(*id)))
                    .collect();
                event.insert("payload_params".to_string(), JsonValue::Array(params));
            }
            map.insert(intern.resolve(*name).to_string(), JsonValue::Object(event));
        }
        JsonValue::Object(map)
    }

    fn from_object(
        map: &Map<String, JsonValue>,
        intern: &mut StringInterner,
    ) -> Result<Self, String> {
        let mut entries = Vec::with_capacity(map.len());
        for (name, value) in map {
            let binding = value
                .as_object()
                .ok_or_else(|| format!("event '{name}' is not an object"))?;
            let target = binding
                .get("$action")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| format!("event '{name}' is missing $action"))?;
            let args = match binding.get("args").and_then(JsonValue::as_object) {
                Some(args) => PropMap::from_object(args, intern),
                None => PropMap::default(),
            };
            let payload_params = match binding.get("payload_params").and_then(JsonValue::as_array) {
                Some(params) => params
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .map(|param| intern.intern(param))
                    .collect(),
                None => Vec::new(),
            };
            let id = binding
                .get("id")
                .and_then(JsonValue::as_str)
                .map(|text| intern.intern(text));
            entries.push((
                intern.intern(name),
                EventBinding {
                    target: intern.intern(target),
                    args,
                    payload_params,
                    id,
                },
            ));
        }
        Ok(Self { entries })
    }
}

/// Store fields a node read. Names are interned and sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldSet {
    fields: Vec<Interned>,
}

impl FieldSet {
    /// No recorded reads.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Field names, in sorted order.
    pub fn iter<'a>(&'a self, tree: &'a EvalTree) -> impl Iterator<Item = &'a str> {
        self.fields.iter().map(|id| tree.resolve(*id))
    }
}

/// A prop value. Style blocks and theme colours are slotted; other objects
/// are [`Self::Record`] so the JSON export stays byte-identical.
#[derive(Debug, Clone, PartialEq)]
pub enum PropValue {
    /// JSON null.
    Unit,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(Interned),
    Color(Color),
    /// A one-key tagged object whose key starts with `$` (`{"$expr_error": …}`).
    /// Theme roles use [`Self::Color`] instead.
    Enum(Interned, Interned),
    List(Vec<PropValue>),
    Style(Box<StyleSlots>),
    /// A JSON object that is not a style block or a tagged colour.
    Record(Vec<(Interned, PropValue)>),
}

impl PropValue {
    /// Bool, when this value is one.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Integer, when this value is one.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            _ => None,
        }
    }

    /// Number as `f64`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(value) => Some(*value as f64),
            Self::Float(value) => Some(*value),
            _ => None,
        }
    }

    /// String contents, when this value is a string.
    pub fn as_str<'a>(&self, tree: &'a EvalTree) -> Option<&'a str> {
        match self {
            Self::String(id) => Some(tree.resolve(*id)),
            _ => None,
        }
    }

    /// Style block, when this value is one.
    pub fn as_style(&self) -> Option<&StyleSlots> {
        match self {
            Self::Style(style) => Some(style.as_ref()),
            _ => None,
        }
    }

    /// Colour, when this value is a theme role or a hex literal.
    pub fn as_color(&self) -> Option<&Color> {
        match self {
            Self::Color(color) => Some(color),
            _ => None,
        }
    }

    /// Label text: a string is unquoted; every other value is compact JSON.
    pub fn display(&self, intern: &StringInterner) -> String {
        match self {
            Self::String(id) => intern.resolve(*id).to_string(),
            other => other.to_json(intern).to_string(),
        }
    }

    fn to_json(&self, intern: &StringInterner) -> JsonValue {
        match self {
            Self::Unit => JsonValue::Null,
            Self::Bool(value) => JsonValue::from(*value),
            Self::Int(value) => JsonValue::from(*value),
            Self::Float(value) => JsonValue::from(*value),
            Self::String(id) => JsonValue::from(intern.resolve(*id)),
            Self::Color(color) => color.to_json(intern),
            Self::Enum(tag, variant) => {
                let mut map = Map::new();
                map.insert(
                    intern.resolve(*tag).to_string(),
                    JsonValue::from(intern.resolve(*variant)),
                );
                JsonValue::Object(map)
            }
            Self::List(items) => {
                JsonValue::Array(items.iter().map(|item| item.to_json(intern)).collect())
            }
            Self::Style(style) => style.to_json(intern),
            Self::Record(fields) => {
                let mut map = Map::new();
                for (name, value) in fields {
                    map.insert(intern.resolve(*name).to_string(), value.to_json(intern));
                }
                JsonValue::Object(map)
            }
        }
    }
}

/// A theme role or an authored hex colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Color {
    /// `#rgb`, `#rgba`, `#rrggbb`, or `#rrggbbaa`. `literal` is the source text.
    Rgba(Rgba),
    /// `{ "$role": name }`.
    Role(Interned),
}

/// A `{ "$theme", "$key" }` colour. Kept off [`Color`] so hosts that match
/// `Color` exhaustively (grapheme-ui 0.4) still build. The view IR is the
/// source of truth; this is only the evaluated-tree copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePaint {
    pub theme: Interned,
    pub key: Interned,
}

impl ThemePaint {
    fn to_json(&self, intern: &StringInterner) -> JsonValue {
        serde_json::json!({
            "$theme": intern.resolve(self.theme),
            "$key": intern.resolve(self.key),
        })
    }
}

impl Color {
    /// Theme role name.
    pub fn role<'a>(&self, tree: &'a EvalTree) -> Option<&'a str> {
        match self {
            Self::Role(id) => Some(tree.resolve(*id)),
            Self::Rgba(_) => None,
        }
    }

    fn to_json(&self, intern: &StringInterner) -> JsonValue {
        match self {
            Self::Rgba(rgba) => JsonValue::from(intern.resolve(rgba.literal)),
            Self::Role(role) => {
                let mut map = Map::new();
                map.insert("$role".to_string(), JsonValue::from(intern.resolve(*role)));
                JsonValue::Object(map)
            }
        }
    }
}

/// sRGB channels from a hex literal. `literal` keeps the original spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
    pub literal: Interned,
}

/// An integer or a float, so `4` and `4.0` export as different JSON.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StyleNumber {
    Int(i64),
    Float(f64),
}

impl StyleNumber {
    /// The number as `f64`.
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Int(value) => value as f64,
            Self::Float(value) => value,
        }
    }

    fn to_json(self) -> JsonValue {
        match self {
            Self::Int(value) => JsonValue::from(value),
            Self::Float(value) => JsonValue::from(value),
        }
    }

    fn from_json(value: &JsonValue) -> Option<Self> {
        let number = value.as_number()?;
        if let Some(int) = number.as_i64() {
            Some(Self::Int(int))
        } else {
            number.as_f64().map(Self::Float)
        }
    }
}

/// A length unit. Bare numbers and `Npx` are px and stay JSON numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthUnit {
    /// `px`. JSON number when it is the whole value; `{ "$length": { "unit": "px" } }` is accepted and canonicalized to that number.
    Px,
    /// `rem`.
    Rem,
    /// `em`.
    Em,
    /// `vw`, 1% of the viewport width.
    Vw,
    /// `vh`, 1% of the viewport height.
    Vh,
    /// `ch`, the width of the `0` glyph.
    Ch,
}

impl LengthUnit {
    /// The source suffix: `px`, `rem`, `em`, `vw`, `vh`, or `ch`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Px => "px",
            Self::Rem => "rem",
            Self::Em => "em",
            Self::Vw => "vw",
            Self::Vh => "vh",
            Self::Ch => "ch",
        }
    }

    /// Parses a unit suffix.
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "px" => Self::Px,
            "rem" => Self::Rem,
            "em" => Self::Em,
            "vw" => Self::Vw,
            "vh" => Self::Vh,
            "ch" => Self::Ch,
            _ => return None,
        })
    }
}

/// A style length that is not stored as a bare px number.
///
/// `16` and `16px` stay a JSON number on the existing px fields. Anything else
/// — another unit, `clamp` / `min` / `max`, or `+` / `-` of those — is
/// `{ "$length": … }` and is carried here. A px argument inside a length is
/// [`FluidLength::Unit`] with [`LengthUnit::Px`]; its JSON form is still a number.
/// Renderers interpret the value. Core does not resolve it to pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum FluidLength {
    /// One number and a unit.
    Unit {
        value: StyleNumber,
        unit: LengthUnit,
    },
    /// `clamp(min, preferred, max)`.
    Clamp {
        min: Box<FluidLength>,
        preferred: Box<FluidLength>,
        max: Box<FluidLength>,
    },
    /// `min` of two or more lengths.
    Min(Vec<FluidLength>),
    /// `max` of two or more lengths.
    Max(Vec<FluidLength>),
    /// `left + right`. Chains are left-associative.
    Add {
        left: Box<FluidLength>,
        right: Box<FluidLength>,
    },
    /// `left - right`. Chains are left-associative.
    Sub {
        left: Box<FluidLength>,
        right: Box<FluidLength>,
    },
}

impl FluidLength {
    /// Parses a length: a JSON number (px) or `{ "$length": … }`.
    pub fn from_json(value: &JsonValue) -> Option<Self> {
        if let Some(number) = StyleNumber::from_json(value) {
            return Some(Self::Unit {
                value: number,
                unit: LengthUnit::Px,
            });
        }
        let map = value.as_object()?;
        if map.len() != 1 {
            return None;
        }
        let body = map.get("$length")?.as_object()?;
        if let Some(op) = body.get("op").and_then(JsonValue::as_str) {
            if body.len() != 2 || body.get("args").is_none() {
                return None;
            }
            let args = body.get("args")?.as_array()?;
            let parsed = args
                .iter()
                .map(Self::from_json)
                .collect::<Option<Vec<_>>>()?;
            return match op {
                "clamp" if parsed.len() == 3 => {
                    let mut parsed = parsed;
                    let max = parsed.pop()?;
                    let preferred = parsed.pop()?;
                    let min = parsed.pop()?;
                    Some(Self::Clamp {
                        min: Box::new(min),
                        preferred: Box::new(preferred),
                        max: Box::new(max),
                    })
                }
                "min" if parsed.len() >= 2 => Some(Self::Min(parsed)),
                "max" if parsed.len() >= 2 => Some(Self::Max(parsed)),
                "add" if parsed.len() == 2 => {
                    let mut parsed = parsed;
                    let right = parsed.pop()?;
                    let left = parsed.pop()?;
                    Some(Self::Add {
                        left: Box::new(left),
                        right: Box::new(right),
                    })
                }
                "sub" if parsed.len() == 2 => {
                    let mut parsed = parsed;
                    let right = parsed.pop()?;
                    let left = parsed.pop()?;
                    Some(Self::Sub {
                        left: Box::new(left),
                        right: Box::new(right),
                    })
                }
                _ => None,
            };
        }
        if body.len() != 2 {
            return None;
        }
        let unit = LengthUnit::parse(body.get("unit")?.as_str()?)?;
        let number = StyleNumber::from_json(body.get("value")?)?;
        Some(Self::Unit {
            value: number,
            unit,
        })
    }

    /// `Some` when `value` is a `{ "$length": … }` object, not a bare px number.
    pub fn from_fluid_json(value: &JsonValue) -> Option<Self> {
        let map = value.as_object()?;
        if !map.contains_key("$length") {
            return None;
        }
        Self::from_json(value)
    }

    /// Canonical JSON. Px units are numbers. Other units and functions are `{ "$length": … }`.
    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Unit {
                value,
                unit: LengthUnit::Px,
            } => value.to_json(),
            Self::Unit { value, unit } => serde_json::json!({
                "$length": { "value": value.to_json(), "unit": unit.as_str() }
            }),
            Self::Clamp {
                min,
                preferred,
                max,
            } => serde_json::json!({
                "$length": {
                    "op": "clamp",
                    "args": [min.to_json(), preferred.to_json(), max.to_json()]
                }
            }),
            Self::Min(args) => serde_json::json!({
                "$length": { "op": "min", "args": args.iter().map(Self::to_json).collect::<Vec<_>>() }
            }),
            Self::Max(args) => serde_json::json!({
                "$length": { "op": "max", "args": args.iter().map(Self::to_json).collect::<Vec<_>>() }
            }),
            Self::Add { left, right } => serde_json::json!({
                "$length": { "op": "add", "args": [left.to_json(), right.to_json()] }
            }),
            Self::Sub { left, right } => serde_json::json!({
                "$length": { "op": "sub", "args": [left.to_json(), right.to_json()] }
            }),
        }
    }
}

/// `min` / `max` when at least one axis is not a bare px number.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FluidEdges {
    /// Horizontal axis.
    pub width: Option<FluidLength>,
    /// Vertical axis.
    pub height: Option<FluidLength>,
}

impl FluidEdges {
    fn to_json(&self) -> JsonValue {
        let mut map = Map::new();
        if let Some(width) = &self.width {
            map.insert("width".to_string(), width.to_json());
        }
        if let Some(height) = &self.height {
            map.insert("height".to_string(), height.to_json());
        }
        JsonValue::Object(map)
    }
}

/// `padding` when at least one edge is not a bare px number.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FluidPadding {
    /// Top edge.
    pub top: Option<FluidLength>,
    /// Right edge.
    pub right: Option<FluidLength>,
    /// Bottom edge.
    pub bottom: Option<FluidLength>,
    /// Left edge.
    pub left: Option<FluidLength>,
}

impl FluidPadding {
    fn to_json(&self) -> JsonValue {
        let mut map = Map::new();
        let mut put = |name: &str, value: &Option<FluidLength>| {
            if let Some(value) = value {
                map.insert(name.to_string(), value.to_json());
            }
        };
        put("top", &self.top);
        put("right", &self.right);
        put("bottom", &self.bottom);
        put("left", &self.left);
        JsonValue::Object(map)
    }
}

/// One edge of a fluid `margin`. `auto` is horizontal centering data, not a length.
#[derive(Debug, Clone, PartialEq)]
pub enum FluidMarginEdge {
    /// A length.
    Length(FluidLength),
    /// `auto`.
    Auto,
}

impl FluidMarginEdge {
    fn to_json(&self) -> JsonValue {
        match self {
            Self::Length(length) => length.to_json(),
            Self::Auto => JsonValue::from("auto"),
        }
    }
}

/// `margin` when at least one edge is not a bare px number or `auto`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FluidMargin {
    /// Top edge.
    pub top: Option<FluidMarginEdge>,
    /// Right edge.
    pub right: Option<FluidMarginEdge>,
    /// Bottom edge.
    pub bottom: Option<FluidMarginEdge>,
    /// Left edge.
    pub left: Option<FluidMarginEdge>,
}

impl FluidMargin {
    fn to_json(&self) -> JsonValue {
        let mut map = Map::new();
        let mut put = |name: &str, value: &Option<FluidMarginEdge>| {
            if let Some(value) = value {
                map.insert(name.to_string(), value.to_json());
            }
        };
        put("top", &self.top);
        put("right", &self.right);
        put("bottom", &self.bottom);
        put("left", &self.left);
        JsonValue::Object(map)
    }
}

/// `border` when `width` is not a bare px number.
#[derive(Debug, Clone, PartialEq)]
pub struct FluidBorder {
    /// Border width.
    pub width: FluidLength,
    /// Authored colour, when the colour is a role or a hex literal.
    pub color: Option<Color>,
    /// Theme token colour, when the colour is `{ "$theme", "$key" }`.
    pub theme: Option<ThemePaint>,
}

impl FluidBorder {
    fn to_json(&self, intern: &StringInterner) -> JsonValue {
        serde_json::json!({
            "width": self.width.to_json(),
            "color": self.theme.as_ref().map(|theme| theme.to_json(intern)).unwrap_or_else(|| {
                self.color.as_ref().map(|color| color.to_json(intern)).unwrap_or(JsonValue::Null)
            }),
        })
    }
}

/// Lengths on one element that are not bare px numbers.
///
/// The matching px field (`size`, `padding`, `width`, …) is unset when the
/// value lives here. A compound property moves as a whole when any part is
/// fluid, so a px sibling is [`FluidLength`] with [`LengthUnit::Px`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StyleFluid {
    /// `width`, when it is not `fill`, `hug`, or a px number.
    pub width: Option<FluidLength>,
    /// `height`, when it is not `fill`, `hug`, or a px number.
    pub height: Option<FluidLength>,
    /// `min`, when an axis is not a px number.
    pub min: Option<FluidEdges>,
    /// `max`, when an axis is not a px number.
    pub max: Option<FluidEdges>,
    /// `padding`, when an edge is not a px number.
    pub padding: Option<FluidPadding>,
    /// `gap`, when it is not a px number.
    pub gap: Option<FluidLength>,
    /// `size`, when it is not a px number.
    pub size: Option<FluidLength>,
    /// `radius`, when it is not an integer px number.
    pub radius: Option<FluidLength>,
    /// `top`, when it is not an integer px number.
    pub top: Option<FluidLength>,
    /// `margin`, when an edge is not a px number or `auto`.
    pub margin: Option<FluidMargin>,
    /// `border`, when `width` is not an integer px number.
    pub border: Option<FluidBorder>,
}

/// `width` or `height`: `fill`, `hug`, or a length in px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StyleSize {
    Fill,
    Hug,
    Px(StyleNumber),
}

impl StyleSize {
    fn to_json(self) -> JsonValue {
        match self {
            Self::Fill => JsonValue::from("fill"),
            Self::Hug => JsonValue::from("hug"),
            Self::Px(length) => length.to_json(),
        }
    }
}

/// `min` or `max`: optional width and height in px.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StyleEdges {
    pub width: Option<StyleNumber>,
    pub height: Option<StyleNumber>,
}

impl StyleEdges {
    fn to_json(self) -> JsonValue {
        let mut map = Map::new();
        if let Some(width) = self.width {
            map.insert("width".to_string(), width.to_json());
        }
        if let Some(height) = self.height {
            map.insert("height".to_string(), height.to_json());
        }
        JsonValue::Object(map)
    }
}

/// `padding`: one length, or per-edge insets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StylePadding {
    Uniform(StyleNumber),
    Edges {
        top: Option<StyleNumber>,
        right: Option<StyleNumber>,
        bottom: Option<StyleNumber>,
        left: Option<StyleNumber>,
    },
}

impl StylePadding {
    fn to_json(self) -> JsonValue {
        match self {
            Self::Uniform(length) => length.to_json(),
            Self::Edges {
                top,
                right,
                bottom,
                left,
            } => {
                let mut map = Map::new();
                if let Some(top) = top {
                    map.insert("top".to_string(), top.to_json());
                }
                if let Some(right) = right {
                    map.insert("right".to_string(), right.to_json());
                }
                if let Some(bottom) = bottom {
                    map.insert("bottom".to_string(), bottom.to_json());
                }
                if let Some(left) = left {
                    map.insert("left".to_string(), left.to_json());
                }
                JsonValue::Object(map)
            }
        }
    }
}

/// Font weight: a name (`regular`, `bold`, …) or a step from 100 to 900.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StyleWeight {
    Named(Interned),
    Steps(i64),
}

impl StyleWeight {
    fn to_json(self, intern: &StringInterner) -> JsonValue {
        match self {
            Self::Named(name) => JsonValue::from(intern.resolve(name)),
            Self::Steps(steps) => JsonValue::from(steps),
        }
    }
}

/// A `style { }` block after evaluation. Absent fields were not set.
/// Interaction states are nested blocks with the same slots.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StyleSlots {
    pub width: Option<StyleSize>,
    pub height: Option<StyleSize>,
    pub min: Option<StyleEdges>,
    pub max: Option<StyleEdges>,
    pub padding: Option<StylePadding>,
    pub gap: Option<StyleNumber>,
    pub align: Option<Interned>,
    pub justify: Option<Interned>,
    pub fill: Option<Color>,
    /// Set when `fill` is a theme token rather than a role or a hex colour.
    pub fill_theme: Option<ThemePaint>,
    pub color: Option<Color>,
    /// Set when `color` is a theme token rather than a role or a hex colour.
    pub color_theme: Option<ThemePaint>,
    pub size: Option<StyleNumber>,
    pub weight: Option<StyleWeight>,
    pub hover: Option<Box<StyleSlots>>,
    pub pressed: Option<Box<StyleSlots>>,
    pub focused: Option<Box<StyleSlots>>,
    pub disabled: Option<Box<StyleSlots>>,
    pub font: Option<Interned>,
    pub line_height: Option<StyleNumber>,
    pub letter_spacing: Option<StyleNumber>,
    pub transform: Option<Interned>,
    pub radius: Option<StyleNumber>,
    pub border: Option<StyleBorder>,
    pub decoration: Option<Interned>,
    pub whitespace: Option<Interned>,
    pub opacity: Option<StyleNumber>,
    pub margin: Option<StyleMargin>,
    pub position: Option<Interned>,
    pub top: Option<StyleNumber>,
    pub wrap: Option<bool>,
    /// `visible: true` or `visible: false`. Absent when the key was not set.
    pub visible: Option<bool>,
    pub columns: Option<Vec<StyleNumber>>,
    pub direction: Option<Interned>,
    pub below: Vec<StyleBelow>,
    /// Lengths that are not bare px numbers. See [`StyleFluid`].
    pub fluid: StyleFluid,
}

/// `border: { width, color }`.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleBorder {
    pub width: StyleNumber,
    pub color: Option<Color>,
    pub theme: Option<ThemePaint>,
}

/// A length, or `auto` on a horizontal margin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StyleLength {
    Px(StyleNumber),
    Auto,
}

/// `margin` after `x` / `y` have been expanded to edges.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StyleMargin {
    pub top: Option<StyleLength>,
    pub right: Option<StyleLength>,
    pub bottom: Option<StyleLength>,
    pub left: Option<StyleLength>,
}

/// `below(px) { … }`. `style` holds the keys that apply at that max width.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleBelow {
    pub px: i64,
    pub style: StyleSlots,
}

impl StyleSlots {
    fn to_json(&self, intern: &StringInterner) -> JsonValue {
        let mut map = Map::new();
        if let Some(align) = self.align {
            map.insert("align".to_string(), JsonValue::from(intern.resolve(align)));
        }
        if let Some(theme) = &self.color_theme {
            map.insert("color".to_string(), theme.to_json(intern));
        } else if let Some(color) = &self.color {
            map.insert("color".to_string(), color.to_json(intern));
        }
        if let Some(disabled) = &self.disabled {
            map.insert("disabled".to_string(), disabled.to_json(intern));
        }
        if let Some(theme) = &self.fill_theme {
            map.insert("fill".to_string(), theme.to_json(intern));
        } else if let Some(fill) = &self.fill {
            map.insert("fill".to_string(), fill.to_json(intern));
        }
        if let Some(focused) = &self.focused {
            map.insert("focused".to_string(), focused.to_json(intern));
        }
        if let Some(gap) = self.gap {
            map.insert("gap".to_string(), gap.to_json());
        } else if let Some(gap) = &self.fluid.gap {
            map.insert("gap".to_string(), gap.to_json());
        }
        if let Some(height) = self.height {
            map.insert("height".to_string(), height.to_json());
        } else if let Some(height) = &self.fluid.height {
            map.insert("height".to_string(), height.to_json());
        }
        if let Some(hover) = &self.hover {
            map.insert("hover".to_string(), hover.to_json(intern));
        }
        if let Some(justify) = self.justify {
            map.insert(
                "justify".to_string(),
                JsonValue::from(intern.resolve(justify)),
            );
        }
        if let Some(max) = self.max {
            map.insert("max".to_string(), max.to_json());
        } else if let Some(max) = &self.fluid.max {
            map.insert("max".to_string(), max.to_json());
        }
        if let Some(min) = self.min {
            map.insert("min".to_string(), min.to_json());
        } else if let Some(min) = &self.fluid.min {
            map.insert("min".to_string(), min.to_json());
        }
        if let Some(padding) = self.padding {
            map.insert("padding".to_string(), padding.to_json());
        } else if let Some(padding) = &self.fluid.padding {
            map.insert("padding".to_string(), padding.to_json());
        }
        if let Some(pressed) = &self.pressed {
            map.insert("pressed".to_string(), pressed.to_json(intern));
        }
        if let Some(size) = self.size {
            map.insert("size".to_string(), size.to_json());
        } else if let Some(size) = &self.fluid.size {
            map.insert("size".to_string(), size.to_json());
        }
        if let Some(weight) = self.weight {
            map.insert("weight".to_string(), weight.to_json(intern));
        }
        if let Some(width) = self.width {
            map.insert("width".to_string(), width.to_json());
        } else if let Some(width) = &self.fluid.width {
            map.insert("width".to_string(), width.to_json());
        }
        if !self.below.is_empty() {
            map.insert(
                "below".to_string(),
                JsonValue::Array(
                    self.below
                        .iter()
                        .map(|below| {
                            let mut object = below
                                .style
                                .to_json(intern)
                                .as_object()
                                .cloned()
                                .unwrap_or_default();
                            object.insert("px".to_string(), JsonValue::from(below.px));
                            JsonValue::Object(object)
                        })
                        .collect(),
                ),
            );
        }
        if let Some(border) = &self.border {
            map.insert(
                "border".to_string(),
                serde_json::json!({
                    "width": border.width.to_json(),
                    "color": border.theme.as_ref().map(|theme| theme.to_json(intern)).unwrap_or_else(|| {
                        border.color.as_ref().map(|color| color.to_json(intern)).unwrap_or(JsonValue::Null)
                    }),
                }),
            );
        } else if let Some(border) = &self.fluid.border {
            map.insert("border".to_string(), border.to_json(intern));
        }
        if let Some(columns) = &self.columns {
            map.insert(
                "columns".to_string(),
                JsonValue::Array(columns.iter().copied().map(StyleNumber::to_json).collect()),
            );
        }
        if let Some(decoration) = self.decoration {
            map.insert(
                "decoration".to_string(),
                JsonValue::from(intern.resolve(decoration)),
            );
        }
        if let Some(direction) = self.direction {
            map.insert(
                "direction".to_string(),
                JsonValue::from(intern.resolve(direction)),
            );
        }
        if let Some(font) = self.font {
            map.insert("font".to_string(), JsonValue::from(intern.resolve(font)));
        }
        if let Some(letter_spacing) = self.letter_spacing {
            map.insert("letter_spacing".to_string(), letter_spacing.to_json());
        }
        if let Some(line_height) = self.line_height {
            map.insert("line_height".to_string(), line_height.to_json());
        }
        if let Some(margin) = self.margin {
            map.insert("margin".to_string(), margin.to_json());
        } else if let Some(margin) = &self.fluid.margin {
            map.insert("margin".to_string(), margin.to_json());
        }
        if let Some(opacity) = self.opacity {
            map.insert("opacity".to_string(), opacity.to_json());
        }
        if let Some(position) = self.position {
            map.insert(
                "position".to_string(),
                JsonValue::from(intern.resolve(position)),
            );
        }
        if let Some(radius) = self.radius {
            map.insert("radius".to_string(), radius.to_json());
        } else if let Some(radius) = &self.fluid.radius {
            map.insert("radius".to_string(), radius.to_json());
        }
        if let Some(top) = self.top {
            map.insert("top".to_string(), top.to_json());
        } else if let Some(top) = &self.fluid.top {
            map.insert("top".to_string(), top.to_json());
        }
        if let Some(transform) = self.transform {
            map.insert(
                "transform".to_string(),
                JsonValue::from(intern.resolve(transform)),
            );
        }
        if let Some(whitespace) = self.whitespace {
            map.insert(
                "whitespace".to_string(),
                JsonValue::from(intern.resolve(whitespace)),
            );
        }
        if let Some(wrap) = self.wrap {
            map.insert("wrap".to_string(), JsonValue::from(wrap));
        }
        if let Some(visible) = self.visible {
            map.insert("visible".to_string(), JsonValue::from(visible));
        }
        JsonValue::Object(map)
    }
}

impl StyleLength {
    fn to_json(self) -> JsonValue {
        match self {
            Self::Px(length) => length.to_json(),
            Self::Auto => JsonValue::from("auto"),
        }
    }
}

impl StyleMargin {
    fn to_json(self) -> JsonValue {
        let mut map = Map::new();
        let mut put = |name: &str, value: Option<StyleLength>| {
            if let Some(value) = value {
                map.insert(name.to_string(), value.to_json());
            }
        };
        put("top", self.top);
        put("right", self.right);
        put("bottom", self.bottom);
        put("left", self.left);
        JsonValue::Object(map)
    }
}

#[derive(Default)]
pub(crate) struct TreeBuilder {
    nodes: Vec<EvalNode>,
}

impl TreeBuilder {
    pub(crate) fn push(&mut self, node: EvalNode) -> NodeId {
        let id = NodeId(u32::try_from(self.nodes.len()).expect("view tree overflow"));
        self.nodes.push(node);
        id
    }

    pub(crate) fn node(&self, id: NodeId) -> &EvalNode {
        &self.nodes[id.0 as usize]
    }

    pub(crate) fn set_view(&mut self, id: NodeId, view: Interned) {
        self.nodes[id.0 as usize].view = Some(view);
    }

    pub(crate) fn finish(self, root: NodeId, intern: Arc<StringInterner>) -> EvalTree {
        EvalTree {
            root,
            nodes: self.nodes,
            intern,
            evaluated: true,
        }
    }
}

/// Classify an evaluated JSON value. Style-shaped objects become [`PropValue::Style`].
pub(crate) fn classify_value(value: &JsonValue, intern: &mut StringInterner) -> PropValue {
    match value {
        JsonValue::Null => PropValue::Unit,
        JsonValue::Bool(value) => PropValue::Bool(*value),
        JsonValue::Number(number) => classify_number(number),
        JsonValue::String(text) => PropValue::String(intern.intern(text)),
        JsonValue::Array(items) => PropValue::List(
            items
                .iter()
                .map(|item| classify_value(item, intern))
                .collect(),
        ),
        JsonValue::Object(map) => classify_object(map, intern),
    }
}

fn classify_number(number: &Number) -> PropValue {
    if let Some(int) = number.as_i64() {
        PropValue::Int(int)
    } else if let Some(float) = number.as_f64() {
        PropValue::Float(float)
    } else {
        PropValue::Unit
    }
}

fn classify_object(map: &Map<String, JsonValue>, intern: &mut StringInterner) -> PropValue {
    if let Some(color) = tagged_color(map, intern) {
        return PropValue::Color(color);
    }
    if let Some(tagged) = tagged_enum(map, intern) {
        return PropValue::Enum(tagged.0, tagged.1);
    }
    if let Some(style) = try_style(map, intern) {
        return PropValue::Style(Box::new(style));
    }
    let mut fields = Vec::with_capacity(map.len());
    for (name, value) in map {
        fields.push((intern.intern(name), classify_value(value, intern)));
    }
    PropValue::Record(fields)
}

fn tagged_color(map: &Map<String, JsonValue>, intern: &mut StringInterner) -> Option<Color> {
    if map.len() != 1 {
        return None;
    }
    let role = map.get("$role")?.as_str()?;
    Some(Color::Role(intern.intern(role)))
}

fn tagged_enum(
    map: &Map<String, JsonValue>,
    intern: &mut StringInterner,
) -> Option<(Interned, Interned)> {
    if map.len() != 1 {
        return None;
    }
    let (key, value) = map.iter().next()?;
    if !key.starts_with('$') || key == "$role" {
        return None;
    }
    let variant = value.as_str()?;
    Some((intern.intern(key), intern.intern(variant)))
}

fn try_style(map: &Map<String, JsonValue>, intern: &mut StringInterner) -> Option<StyleSlots> {
    try_style_inner(map, intern, true)
}

fn try_style_inner(
    map: &Map<String, JsonValue>,
    intern: &mut StringInterner,
    allow_below: bool,
) -> Option<StyleSlots> {
    let mut style = StyleSlots::default();
    for (key, value) in map {
        match key.as_str() {
            "width" => assign_size(&mut style.width, &mut style.fluid.width, value)?,
            "height" => assign_size(&mut style.height, &mut style.fluid.height, value)?,
            "min" => assign_edges(&mut style.min, &mut style.fluid.min, value)?,
            "max" => assign_edges(&mut style.max, &mut style.fluid.max, value)?,
            "padding" => assign_padding(&mut style.padding, &mut style.fluid.padding, value)?,
            "gap" => assign_number(&mut style.gap, &mut style.fluid.gap, value)?,
            "align" => style.align = Some(intern.intern(value.as_str()?)),
            "justify" => style.justify = Some(intern.intern(value.as_str()?)),
            "fill" => assign_paint(&mut style.fill, &mut style.fill_theme, value, intern)?,
            "color" => assign_paint(&mut style.color, &mut style.color_theme, value, intern)?,
            "size" => assign_number(&mut style.size, &mut style.fluid.size, value)?,
            "weight" => style.weight = Some(parse_weight(value, intern)?),
            "hover" => {
                style.hover = Some(Box::new(try_style_inner(
                    value.as_object()?,
                    intern,
                    false,
                )?))
            }
            "pressed" => {
                style.pressed = Some(Box::new(try_style_inner(
                    value.as_object()?,
                    intern,
                    false,
                )?))
            }
            "focused" => {
                style.focused = Some(Box::new(try_style_inner(
                    value.as_object()?,
                    intern,
                    false,
                )?))
            }
            "disabled" => {
                style.disabled = Some(Box::new(try_style_inner(
                    value.as_object()?,
                    intern,
                    false,
                )?))
            }
            "font" => style.font = Some(intern.intern(value.as_str()?)),
            "line_height" => style.line_height = Some(StyleNumber::from_json(value)?),
            "letter_spacing" => style.letter_spacing = Some(StyleNumber::from_json(value)?),
            "transform" => style.transform = Some(intern.intern(value.as_str()?)),
            "radius" => assign_number(&mut style.radius, &mut style.fluid.radius, value)?,
            "border" => assign_border(&mut style.border, &mut style.fluid.border, value, intern)?,
            "decoration" => style.decoration = Some(intern.intern(value.as_str()?)),
            "whitespace" => style.whitespace = Some(intern.intern(value.as_str()?)),
            "opacity" => style.opacity = Some(StyleNumber::from_json(value)?),
            "margin" => assign_margin(&mut style.margin, &mut style.fluid.margin, value)?,
            "position" => style.position = Some(intern.intern(value.as_str()?)),
            "top" => assign_number(&mut style.top, &mut style.fluid.top, value)?,
            "wrap" => style.wrap = Some(value.as_bool()?),
            "visible" => style.visible = Some(value.as_bool()?),
            "columns" => style.columns = Some(parse_columns(value)?),
            "direction" => style.direction = Some(intern.intern(value.as_str()?)),
            "below" if allow_below => style.below = parse_below(value, intern)?,
            _ => return None,
        }
    }
    Some(style)
}

fn json_has_length(value: &JsonValue) -> bool {
    match value {
        JsonValue::Object(map) => map.contains_key("$length") || map.values().any(json_has_length),
        JsonValue::Array(items) => items.iter().any(json_has_length),
        _ => false,
    }
}

fn assign_number(
    slot: &mut Option<StyleNumber>,
    fluid: &mut Option<FluidLength>,
    value: &JsonValue,
) -> Option<()> {
    if let Some(length) = FluidLength::from_fluid_json(value) {
        *fluid = Some(length);
        return Some(());
    }
    *slot = Some(StyleNumber::from_json(value)?);
    Some(())
}

fn assign_size(
    slot: &mut Option<StyleSize>,
    fluid: &mut Option<FluidLength>,
    value: &JsonValue,
) -> Option<()> {
    if let Some(length) = FluidLength::from_fluid_json(value) {
        *fluid = Some(length);
        return Some(());
    }
    *slot = Some(parse_size(value)?);
    Some(())
}

fn assign_edges(
    slot: &mut Option<StyleEdges>,
    fluid: &mut Option<FluidEdges>,
    value: &JsonValue,
) -> Option<()> {
    if json_has_length(value) {
        *fluid = Some(parse_fluid_edges(value)?);
        return Some(());
    }
    *slot = Some(parse_edges(value)?);
    Some(())
}

fn parse_fluid_edges(value: &JsonValue) -> Option<FluidEdges> {
    let map = value.as_object()?;
    let mut edges = FluidEdges::default();
    for (key, value) in map {
        let length = FluidLength::from_json(value)?;
        match key.as_str() {
            "width" => edges.width = Some(length),
            "height" => edges.height = Some(length),
            _ => return None,
        }
    }
    if edges.width.is_none() && edges.height.is_none() {
        return None;
    }
    Some(edges)
}

fn assign_padding(
    slot: &mut Option<StylePadding>,
    fluid: &mut Option<FluidPadding>,
    value: &JsonValue,
) -> Option<()> {
    if json_has_length(value) {
        *fluid = Some(parse_fluid_padding(value)?);
        return Some(());
    }
    *slot = Some(parse_padding(value)?);
    Some(())
}

fn parse_fluid_padding(value: &JsonValue) -> Option<FluidPadding> {
    if let Some(length) = FluidLength::from_fluid_json(value) {
        return Some(FluidPadding {
            top: Some(length.clone()),
            right: Some(length.clone()),
            bottom: Some(length.clone()),
            left: Some(length),
        });
    }
    let map = value.as_object()?;
    let mut padding = FluidPadding::default();
    for (key, value) in map {
        let length = FluidLength::from_json(value)?;
        match key.as_str() {
            "top" => padding.top = Some(length),
            "right" => padding.right = Some(length),
            "bottom" => padding.bottom = Some(length),
            "left" => padding.left = Some(length),
            _ => return None,
        }
    }
    if padding.top.is_none()
        && padding.right.is_none()
        && padding.bottom.is_none()
        && padding.left.is_none()
    {
        return None;
    }
    Some(padding)
}

fn assign_margin(
    slot: &mut Option<StyleMargin>,
    fluid: &mut Option<FluidMargin>,
    value: &JsonValue,
) -> Option<()> {
    if json_has_length(value) {
        *fluid = Some(parse_fluid_margin(value)?);
        return Some(());
    }
    *slot = Some(parse_margin(value)?);
    Some(())
}

fn parse_fluid_margin(value: &JsonValue) -> Option<FluidMargin> {
    let edge = |value: &JsonValue| -> Option<FluidMarginEdge> {
        if value.as_str() == Some("auto") {
            return Some(FluidMarginEdge::Auto);
        }
        Some(FluidMarginEdge::Length(FluidLength::from_json(value)?))
    };
    if let Some(length) = FluidLength::from_fluid_json(value) {
        let edge = FluidMarginEdge::Length(length);
        return Some(FluidMargin {
            top: Some(edge.clone()),
            right: Some(edge.clone()),
            bottom: Some(edge.clone()),
            left: Some(edge),
        });
    }
    let map = value.as_object()?;
    let mut margin = FluidMargin::default();
    for (key, value) in map {
        let length = edge(value)?;
        match key.as_str() {
            "top" => margin.top = Some(length),
            "right" => margin.right = Some(length),
            "bottom" => margin.bottom = Some(length),
            "left" => margin.left = Some(length),
            _ => return None,
        }
    }
    if margin.top.is_none()
        && margin.right.is_none()
        && margin.bottom.is_none()
        && margin.left.is_none()
    {
        return None;
    }
    Some(margin)
}

fn assign_border(
    slot: &mut Option<StyleBorder>,
    fluid: &mut Option<FluidBorder>,
    value: &JsonValue,
    intern: &mut StringInterner,
) -> Option<()> {
    let map = value.as_object()?;
    if map.get("width").is_some_and(json_has_length) {
        let width = FluidLength::from_json(map.get("width")?)?;
        let color_value = map.get("color")?;
        let mut color = None;
        let mut theme = None;
        assign_paint(&mut color, &mut theme, color_value, intern)?;
        *fluid = Some(FluidBorder {
            width,
            color,
            theme,
        });
        return Some(());
    }
    *slot = Some(parse_border(value, intern)?);
    Some(())
}

fn parse_border(value: &JsonValue, intern: &mut StringInterner) -> Option<StyleBorder> {
    let map = value.as_object()?;
    let width = StyleNumber::from_json(map.get("width")?)?;
    let color_value = map.get("color")?;
    let mut color = None;
    let mut theme = None;
    assign_paint(&mut color, &mut theme, color_value, intern)?;
    Some(StyleBorder {
        width,
        color,
        theme,
    })
}

fn assign_paint(
    slot: &mut Option<Color>,
    theme: &mut Option<ThemePaint>,
    value: &JsonValue,
    intern: &mut StringInterner,
) -> Option<()> {
    if let Some(paint) = theme_paint(value, intern) {
        *theme = Some(paint);
        return Some(());
    }
    *slot = Some(parse_color(value, intern)?);
    Some(())
}

fn theme_paint(value: &JsonValue, intern: &mut StringInterner) -> Option<ThemePaint> {
    let map = value.as_object()?;
    let theme = map.get("$theme")?.as_str()?;
    let key = map.get("$key")?.as_str()?;
    Some(ThemePaint {
        theme: intern.intern(theme),
        key: intern.intern(key),
    })
}

fn parse_margin(value: &JsonValue) -> Option<StyleMargin> {
    if let Some(number) = StyleNumber::from_json(value) {
        let length = StyleLength::Px(number);
        return Some(StyleMargin {
            top: Some(length),
            right: Some(length),
            bottom: Some(length),
            left: Some(length),
        });
    }
    let map = value.as_object()?;
    let mut margin = StyleMargin::default();
    for (key, value) in map {
        let length = parse_margin_length(value)?;
        match key.as_str() {
            "top" => margin.top = Some(length),
            "right" => margin.right = Some(length),
            "bottom" => margin.bottom = Some(length),
            "left" => margin.left = Some(length),
            _ => return None,
        }
    }
    if margin.top.is_none()
        && margin.right.is_none()
        && margin.bottom.is_none()
        && margin.left.is_none()
    {
        return None;
    }
    Some(margin)
}

fn parse_margin_length(value: &JsonValue) -> Option<StyleLength> {
    if value.as_str() == Some("auto") {
        return Some(StyleLength::Auto);
    }
    StyleNumber::from_json(value).map(StyleLength::Px)
}

fn parse_columns(value: &JsonValue) -> Option<Vec<StyleNumber>> {
    let items = value.as_array()?;
    if items.is_empty() {
        return None;
    }
    items.iter().map(StyleNumber::from_json).collect()
}

fn parse_below(value: &JsonValue, intern: &mut StringInterner) -> Option<Vec<StyleBelow>> {
    let mut out = Vec::new();
    for item in value.as_array()? {
        let map = item.as_object()?;
        let px = map.get("px")?.as_i64()?;
        let mut rest = map.clone();
        rest.remove("px");
        out.push(StyleBelow {
            px,
            style: try_style_inner(&rest, intern, false)?,
        });
    }
    Some(out)
}

fn parse_size(value: &JsonValue) -> Option<StyleSize> {
    match value {
        JsonValue::String(text) if text == "fill" => Some(StyleSize::Fill),
        JsonValue::String(text) if text == "hug" => Some(StyleSize::Hug),
        JsonValue::Number(_) => Some(StyleSize::Px(StyleNumber::from_json(value)?)),
        _ => None,
    }
}

fn parse_edges(value: &JsonValue) -> Option<StyleEdges> {
    let map = value.as_object()?;
    let mut edges = StyleEdges::default();
    for (key, value) in map {
        match key.as_str() {
            "width" => edges.width = Some(StyleNumber::from_json(value)?),
            "height" => edges.height = Some(StyleNumber::from_json(value)?),
            _ => return None,
        }
    }
    if edges.width.is_none() && edges.height.is_none() {
        return None;
    }
    Some(edges)
}

fn parse_padding(value: &JsonValue) -> Option<StylePadding> {
    if let Some(length) = StyleNumber::from_json(value) {
        return Some(StylePadding::Uniform(length));
    }
    let map = value.as_object()?;
    let mut top = None;
    let mut right = None;
    let mut bottom = None;
    let mut left = None;
    for (key, value) in map {
        let length = StyleNumber::from_json(value)?;
        match key.as_str() {
            "top" => top = Some(length),
            "right" => right = Some(length),
            "bottom" => bottom = Some(length),
            "left" => left = Some(length),
            _ => return None,
        }
    }
    Some(StylePadding::Edges {
        top,
        right,
        bottom,
        left,
    })
}

fn parse_color(value: &JsonValue, intern: &mut StringInterner) -> Option<Color> {
    if let Some(map) = value.as_object() {
        return tagged_color(map, intern);
    }
    let text = value.as_str()?;
    let (r, g, b, a) = parse_hex(text)?;
    Some(Color::Rgba(Rgba {
        r,
        g,
        b,
        a,
        literal: intern.intern(text),
    }))
}

fn parse_weight(value: &JsonValue, intern: &mut StringInterner) -> Option<StyleWeight> {
    match value {
        JsonValue::String(text) => Some(StyleWeight::Named(intern.intern(text))),
        JsonValue::Number(number) => number.as_i64().map(StyleWeight::Steps),
        _ => None,
    }
}

fn parse_hex(text: &str) -> Option<(u8, u8, u8, u8)> {
    let hex = text.strip_prefix('#')?;
    if !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |slice: &str| u8::from_str_radix(slice, 16).ok();
    match hex.len() {
        3 | 4 => {
            let chars: Vec<char> = hex.chars().collect();
            let nibble = |index: usize| {
                let value = chars.get(index)?.to_digit(16)?;
                Some((value * 17) as u8)
            };
            Some((
                nibble(0)?,
                nibble(1)?,
                nibble(2)?,
                if chars.len() == 4 { nibble(3)? } else { 255 },
            ))
        }
        6 | 8 => Some((
            channel(&hex[0..2])?,
            channel(&hex[2..4])?,
            channel(&hex[4..6])?,
            if hex.len() == 8 {
                channel(&hex[6..8])?
            } else {
                255
            },
        )),
        _ => None,
    }
}

fn node_from_json(
    value: &JsonValue,
    builder: &mut TreeBuilder,
    intern: &mut StringInterner,
) -> Result<NodeId, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "view node is not an object".to_string())?;
    let prim = obj
        .get("$prim")
        .and_then(JsonValue::as_str)
        .map(|text| intern.intern(text));
    let key = intern.intern(obj.get("key").and_then(JsonValue::as_str).unwrap_or(""));
    let role = obj
        .get("role")
        .and_then(JsonValue::as_str)
        .map(|text| intern.intern(text));
    let view = obj
        .get("view")
        .and_then(JsonValue::as_str)
        .map(|text| intern.intern(text));
    let props = match obj.get("props").and_then(JsonValue::as_object) {
        Some(map) => PropMap::from_object(map, intern),
        None => PropMap::default(),
    };
    let events = match obj.get("events").and_then(JsonValue::as_object) {
        Some(map) => EventMap::from_object(map, intern)?,
        None => EventMap::default(),
    };
    let mut children = Vec::new();
    if let Some(list) = obj.get("children").and_then(JsonValue::as_array) {
        for child in list {
            children.push(node_from_json(child, builder, intern)?);
        }
    }
    Ok(builder.push(EvalNode {
        prim,
        key,
        role,
        view,
        props,
        events,
        children,
        reads: FieldSet::default(),
    }))
}

/// Store fields named by `$var` paths and `{$state.field}` interpolations in
/// an unevaluated expression. Loop bindings (no `state.` prefix) are skipped.
pub(crate) fn collect_store_reads(value: &JsonValue, out: &mut BTreeSet<String>) {
    match value {
        JsonValue::Array(items) => {
            for item in items {
                collect_store_reads(item, out);
            }
        }
        JsonValue::Object(map) => {
            if map.len() == 1
                && let Some(path) = map.get("$var").and_then(JsonValue::as_str)
                && let Some(field) = store_field(path)
            {
                out.insert(field);
            }
            for child in map.values() {
                collect_store_reads(child, out);
            }
        }
        JsonValue::String(text) => collect_interpolation_reads(text, out),
        _ => {}
    }
}

fn store_field(path: &str) -> Option<String> {
    let path = path.strip_prefix("state.")?;
    let head = path.split('.').next().unwrap_or("");
    if head.is_empty() {
        None
    } else {
        Some(head.to_string())
    }
}

fn collect_interpolation_reads(text: &str, out: &mut BTreeSet<String>) {
    let mut rest = text;
    while let Some(pos) = rest.find("{$") {
        rest = &rest[pos + 2..];
        let end = rest.find('}').unwrap_or(rest.len());
        if let Some(field) = store_field(&rest[..end]) {
            out.insert(field);
        }
        rest = rest.get(end + 1..).unwrap_or("");
    }
}

pub(crate) fn field_set(names: &BTreeSet<String>, intern: &mut StringInterner) -> FieldSet {
    FieldSet {
        fields: names.iter().map(|name| intern.intern(name)).collect(),
    }
}

/// Write each action id onto the matching node's event. The last action for a
/// `(key, event)` wins, matching the previous scan from the end of the list.
pub(crate) fn attach_action_ids(tree: &mut EvalTree, actions: &[ViewAction]) {
    let mut index: HashMap<(&str, &str), Interned> = HashMap::with_capacity(actions.len());
    for action in actions {
        let id = if let Some(id) = tree.intern.lookup(&action.id) {
            id
        } else {
            tree.intern_mut().intern(&action.id)
        };
        index.insert((action.key.as_str(), action.event.as_str()), id);
    }
    let mut updates = Vec::new();
    {
        let intern = &tree.intern;
        for (node_index, node) in tree.nodes.iter().enumerate() {
            let key = intern.resolve(node.key);
            for (event_index, (event, _)) in node.events.entries.iter().enumerate() {
                let event = intern.resolve(*event);
                if let Some(id) = index.get(&(key, event)) {
                    updates.push((node_index, event_index, *id));
                }
            }
        }
    }
    for (node_index, event_index, id) in updates {
        tree.nodes[node_index].events.entries[event_index].1.id = Some(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn round_trip(value: &JsonValue) -> JsonValue {
        let mut intern = StringInterner::default();
        classify_value(value, &mut intern).to_json(&intern)
    }

    #[test]
    fn layered_interner_reuses_base_ids_and_owns_only_new_strings() {
        let mut base = StringInterner::default();
        let shared = base.intern("Text");
        let base = Arc::new(base);
        let mut layer = StringInterner::layered(Arc::clone(&base));
        assert_eq!(layer.intern("Text"), shared);
        assert_eq!(layer.own_len(), 0);
        assert_eq!(layer.heap_bytes(), StringInterner::default().heap_bytes());
        let computed = layer.intern("Count: 5");
        assert_eq!(layer.resolve(shared), "Text");
        assert_eq!(layer.resolve(computed), "Count: 5");
        assert_eq!(layer.lookup("Count: 5"), Some(computed));
        assert_eq!((layer.len(), layer.own_len()), (2, 1));
        assert_eq!(layer.base_heap_bytes(), base.heap_bytes());
        assert_eq!(base.len(), 1, "a layer never grows its base");
    }

    #[test]
    fn interner_reports_len_and_grows_heap_bytes() {
        let mut intern = StringInterner::default();
        assert!(intern.is_empty());
        let empty = intern.heap_bytes();
        intern.intern("hello");
        intern.intern("hello");
        assert_eq!(intern.len(), 1);
        let one = intern.heap_bytes();
        assert!(one >= empty + 2 * "hello".len(), "{empty} -> {one}");
        for i in 0..100 {
            intern.intern(&format!("value {i}"));
        }
        assert_eq!(intern.len(), 101);
        assert!(intern.heap_bytes() > one);
    }

    #[test]
    fn style_color_and_records_round_trip() {
        let style = json!({
            "width": "fill",
            "height": 12.5,
            "min": { "width": 10 },
            "padding": { "top": 1, "right": 2, "bottom": 3, "left": 4 },
            "gap": 4,
            "align": "center",
            "justify": "space_between",
            "fill": { "$role": "bg" },
            "color": "#abc",
            "size": 13,
            "weight": "bold",
            "hover": { "color": { "$role": "text" }, "weight": 600 }
        });
        assert_eq!(round_trip(&style), style);
        assert_eq!(round_trip(&json!(null)), JsonValue::Null);
        assert_eq!(round_trip(&json!(true)), json!(true));
        assert_eq!(round_trip(&json!("#abc")), json!("#abc"));
        assert_eq!(round_trip(&json!([1, "a", false])), json!([1, "a", false]));
        assert_eq!(
            round_trip(&json!({"label": "Like", "gap": 4})),
            json!({"label": "Like", "gap": 4})
        );
        assert_eq!(round_trip(&json!({"$role": "bg"})), json!({"$role": "bg"}));
        assert_eq!(round_trip(&json!({"padding": 4})), json!({"padding": 4}));

        let mut intern = StringInterner::default();
        let color = classify_value(&json!("#abc"), &mut intern);
        // A bare string stays a string. Hex is a colour only inside a style slot.
        assert!(matches!(color, PropValue::String(_)));
        let styled = classify_value(&json!({"color": "#abc"}), &mut intern);
        let PropValue::Style(slots) = styled else {
            panic!("style");
        };
        let Color::Rgba(rgba) = slots.color.clone().unwrap() else {
            panic!("rgba");
        };
        assert_eq!((rgba.r, rgba.g, rgba.b, rgba.a), (0xaa, 0xbb, 0xcc, 255));
        assert_eq!(intern.resolve(rgba.literal), "#abc");
    }

    #[test]
    fn adopted_style_keys_round_trip() {
        let style = json!({
            "font": "IBM Plex Sans",
            "line_height": 1.15,
            "letter_spacing": -0.02,
            "transform": "uppercase",
            "radius": 2,
            "border": { "width": 1, "color": "#1f3528" },
            "decoration": "none",
            "whitespace": "pre",
            "opacity": 0.8,
            "margin": { "left": "auto", "right": "auto" },
            "position": "sticky",
            "top": 0,
            "wrap": true,
            "visible": false,
            "columns": [1.4, 1],
            "direction": "column",
            "color": { "$theme": "SiteTheme", "$key": "ink" },
            "below": [{ "px": 760, "width": "fill" }]
        });
        assert_eq!(round_trip(&style), style);
    }

    #[test]
    fn visible_bool_round_trips_and_below_overrides_it() {
        let hidden_until = json!({
            "visible": false,
            "below": [{ "px": 720, "visible": true }]
        });
        let shown_until = json!({
            "direction": "row",
            "visible": true,
            "hover": { "visible": false },
            "below": [{ "px": 720, "direction": "column", "visible": false }]
        });
        assert_eq!(round_trip(&hidden_until), hidden_until);
        assert_eq!(round_trip(&shown_until), shown_until);

        let mut intern = StringInterner::default();
        let PropValue::Style(hidden) = classify_value(&hidden_until, &mut intern) else {
            panic!("hidden style");
        };
        assert_eq!(hidden.visible, Some(false));
        assert_eq!(hidden.below.len(), 1);
        assert_eq!(hidden.below[0].px, 720);
        assert_eq!(hidden.below[0].style.visible, Some(true));

        let PropValue::Style(shown) = classify_value(&shown_until, &mut intern) else {
            panic!("shown style");
        };
        assert_eq!(shown.visible, Some(true));
        assert_eq!(
            shown.hover.as_ref().and_then(|state| state.visible),
            Some(false)
        );
        assert_eq!(shown.below[0].style.visible, Some(false));

        let PropValue::Style(unset) = classify_value(&json!({"gap": 4}), &mut intern) else {
            panic!("gap style");
        };
        assert_eq!(unset.visible, None);

        let rejected = classify_value(&json!({"visible": "none", "gap": 4}), &mut intern);
        assert!(
            matches!(rejected, PropValue::Record(_)),
            "a non-bool visible stays a record, got {rejected:?}"
        );
    }

    #[test]
    fn fluid_lengths_round_trip() {
        let clamp = json!({
            "$length": {
                "op": "clamp",
                "args": [
                    { "$length": { "value": 1, "unit": "rem" } },
                    { "$length": { "value": 4, "unit": "vw" } },
                    { "$length": { "value": 3, "unit": "rem" } }
                ]
            }
        });
        let style = json!({
            "gap": { "$length": { "op": "min", "args": [
                { "$length": { "value": 4, "unit": "vw" } },
                { "$length": { "value": 2, "unit": "rem" } }
            ]}},
            "max": { "width": { "$length": { "value": 60, "unit": "ch" } }, "height": 100 },
            "padding": { "right": clamp, "left": clamp },
            "size": { "$length": { "op": "max", "args": [
                { "$length": { "value": 1.75, "unit": "rem" } },
                16
            ]}},
            "border": { "width": { "$length": { "value": 0.25, "unit": "rem" } }, "color": "#1f3528" },
            "margin": { "top": { "$length": { "value": 1, "unit": "em" } }, "left": "auto" },
            "top": { "$length": { "value": -2, "unit": "vh" } }
        });
        assert_eq!(round_trip(&style), style);

        let mut intern = StringInterner::default();
        let PropValue::Style(slots) = classify_value(&style, &mut intern) else {
            panic!("style");
        };
        assert!(slots.gap.is_none());
        let Some(FluidLength::Min(args)) = &slots.fluid.gap else {
            panic!("min gap");
        };
        assert_eq!(args.len(), 2);
        assert!(slots.max.is_none());
        let max = slots.fluid.max.as_ref().expect("max");
        assert!(matches!(
            max.width,
            Some(FluidLength::Unit {
                unit: LengthUnit::Ch,
                ..
            })
        ));
        assert!(matches!(
            max.height,
            Some(FluidLength::Unit {
                unit: LengthUnit::Px,
                ..
            })
        ));
        assert!(slots.padding.is_none());
        assert!(slots.fluid.padding.as_ref().unwrap().left.is_some());
        assert!(slots.size.is_none());
        assert!(matches!(slots.fluid.size, Some(FluidLength::Max(_))));
        assert!(slots.border.is_none());
        assert!(slots.fluid.border.is_some());
        assert!(slots.margin.is_none());
        assert!(matches!(
            slots.fluid.margin.as_ref().unwrap().left,
            Some(FluidMarginEdge::Auto)
        ));
        assert!(slots.top.is_none());
        assert!(slots.fluid.top.is_some());
    }

    #[test]
    fn length_addition_and_subtraction_round_trip() {
        let style = json!({
            "gap": { "$length": { "op": "sub", "args": [
                { "$length": { "value": 2, "unit": "rem" } },
                { "$length": { "value": 0.5, "unit": "rem" } }
            ]}},
            "size": { "$length": { "op": "clamp", "args": [
                { "$length": { "value": 1.7, "unit": "rem" } },
                { "$length": { "op": "add", "args": [
                    { "$length": { "value": 2.6, "unit": "vw" } },
                    { "$length": { "value": 0.6, "unit": "rem" } }
                ]}},
                { "$length": { "value": 2.4, "unit": "rem" } }
            ]}}
        });
        assert_eq!(round_trip(&style), style);

        let mut intern = StringInterner::default();
        let PropValue::Style(slots) = classify_value(&style, &mut intern) else {
            panic!("style");
        };
        let Some(FluidLength::Sub { left, right }) = &slots.fluid.gap else {
            panic!("sub gap");
        };
        assert!(matches!(
            left.as_ref(),
            FluidLength::Unit {
                unit: LengthUnit::Rem,
                ..
            }
        ));
        assert!(matches!(
            right.as_ref(),
            FluidLength::Unit {
                unit: LengthUnit::Rem,
                ..
            }
        ));
        let Some(FluidLength::Clamp { preferred, .. }) = &slots.fluid.size else {
            panic!("clamp size");
        };
        assert!(matches!(preferred.as_ref(), FluidLength::Add { .. }));
    }

    #[test]
    fn document_round_trip_keeps_events_children_and_view() {
        let doc = json!({
            "$ir": "grapheme-ui/1",
            "root": {
                "$prim": "Column",
                "children": [
                    {
                        "$prim": "Row",
                        "key": "CounterView/footer",
                        "view": "Footer",
                        "children": [
                            {
                                "$prim": "Text",
                                "key": "CounterView/footer/0",
                                "props": { "content": "footer" },
                                "role": "text"
                            }
                        ],
                        "role": "group"
                    }
                ],
                "events": {
                    "click": {
                        "$action": "Increment",
                        "args": { "by": 1 },
                        "id": "CounterView/add#click@1"
                    }
                },
                "key": "CounterView",
                "props": { "gap": 4 },
                "role": "group"
            }
        });
        let tree = EvalTree::from_json(&doc).unwrap();
        assert_eq!(tree.to_json(), doc);
        assert_eq!(tree.root().key(&tree), "CounterView");
        assert_eq!(
            tree.root().event_id(&tree, "click"),
            Some("CounterView/add#click@1")
        );
        let footer = tree.node(tree.root().children()[0]);
        assert_eq!(footer.view_name(&tree), Some("Footer"));
    }

    #[test]
    fn attach_action_ids_keeps_the_last_match() {
        let doc = json!({
            "$ir": "grapheme-ui/1",
            "root": {
                "key": "row",
                "events": { "click": { "$action": "Like", "args": {} } },
                "children": [
                    {
                        "key": "row",
                        "events": {
                            "click": { "$action": "Like" },
                            "change": { "$action": "Edit" }
                        }
                    },
                    {
                        "key": "other",
                        "events": { "click": { "$action": "Nope" } }
                    }
                ]
            }
        });
        let mut tree = EvalTree::from_json(&doc).unwrap();
        let actions = [
            action("row", "click", "first"),
            action("other", "click", "other-id"),
            action("row", "click", "second"),
            action("row", "change", "edit-id"),
        ];
        attach_action_ids(&mut tree, &actions);
        let json = tree.to_json();
        assert_eq!(json["root"]["events"]["click"]["id"], "second");
        assert_eq!(
            json["root"]["children"][0]["events"]["click"]["id"],
            "second"
        );
        assert_eq!(
            json["root"]["children"][0]["events"]["change"]["id"],
            "edit-id"
        );
        assert_eq!(
            json["root"]["children"][1]["events"]["click"]["id"],
            "other-id"
        );
    }

    fn action(key: &str, event: &str, id: &str) -> ViewAction {
        ViewAction {
            id: id.to_string(),
            key: key.to_string(),
            event: event.to_string(),
            target: "T".into(),
            bound_args: Map::new(),
            payload_params: Vec::new(),
            role: None,
            label: None,
        }
    }

    #[test]
    fn store_reads_skip_loop_bindings() {
        let expr = json!({
            "$expr": {
                "op": "+",
                "args": [
                    { "$var": "state.count" },
                    { "$var": "item.likes" },
                    "{$state.name}-{$item.id}"
                ]
            }
        });
        let mut reads = BTreeSet::new();
        collect_store_reads(&expr, &mut reads);
        assert_eq!(
            reads.into_iter().collect::<Vec<_>>(),
            vec!["count".to_string(), "name".to_string()]
        );
    }
}
