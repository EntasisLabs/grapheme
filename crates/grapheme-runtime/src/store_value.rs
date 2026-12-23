//! Typed values for store fields, `for` rows, and the expressions that read them.
//!
//! Lists and records sit behind [`Arc`], so cloning a store to change one field
//! copies the field map and not the rows. JSON is built only where a snapshot,
//! a revision diff, or a capability argument crosses the session boundary.
//!
//! Equality matches `serde_json`: `1` and `1.0` are different values. Expression
//! `==` still compares numbers by numeric value, the same way
//! [`grapheme_artifact::expr::evaluate`] does.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use grapheme_artifact::expr::{EXPR_ERROR_KEY, expr_parts};
use serde_json::{Map, Number, Value as JsonValue};

use crate::eval_tree::{PropValue, StringInterner, classify_value};

/// Stored fields of one store instance. Cloning is an [`Arc`] clone; the first
/// insert copies the map and shares unchanged list and record values.
#[derive(Debug, Clone, Default)]
pub(crate) struct StoreFields {
    map: Arc<BTreeMap<String, StoreValue>>,
}

impl StoreFields {
    pub(crate) fn get(&self, name: &str) -> Option<&StoreValue> {
        self.map.get(name)
    }

    pub(crate) fn insert(&mut self, name: String, value: StoreValue) {
        Arc::make_mut(&mut self.map).insert(name, value);
    }

    /// `{ field: value }` in the same key order as `serde_json::Map`.
    pub(crate) fn to_json(&self) -> Map<String, JsonValue> {
        let mut out = Map::new();
        for (name, value) in self.map.iter() {
            out.insert(name.clone(), value.to_json());
        }
        out
    }

    pub(crate) fn from_json(map: &Map<String, JsonValue>) -> Self {
        let mut fields = BTreeMap::new();
        for (name, value) in map {
            fields.insert(name.clone(), StoreValue::from_json(value));
        }
        Self {
            map: Arc::new(fields),
        }
    }

    /// The lane as one record, sharing each field value.
    pub(crate) fn to_record(&self) -> StoreValue {
        let mut fields = Vec::with_capacity(self.map.len());
        for (name, value) in self.map.iter() {
            fields.push((arc(name), value.clone()));
        }
        StoreValue::record(fields)
    }

    /// `path` against this object, including a final `count`.
    pub(crate) fn select(&self, path: &str) -> Option<StoreValue> {
        let (first, rest) = split_once(path)?;
        let value = self.map.get(first)?;
        match rest {
            None => Some(value.clone()),
            Some(rest) => value.select(rest),
        }
    }
}

/// Key type for deterministic ordered [`StoreValue::Map`] and [`StoreValue::Set`] (RFC-0008 §B.2 & §D.2).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum MapKey {
    Bool(bool),
    Int(i64),
    Char(char),
    String(Arc<str>),
    Tuple(Vec<MapKey>),
}

impl MapKey {
    pub(crate) fn from_store_value(value: &StoreValue) -> Result<Self, String> {
        match value {
            StoreValue::Bool(b) => Ok(Self::Bool(*b)),
            StoreValue::Int(i) => Ok(Self::Int(*i)),
            StoreValue::UInt(u) => i64::try_from(*u)
                .map(Self::Int)
                .map_err(|_| format!("integer key {u} exceeds i64 range")),
            StoreValue::Char(c) => Ok(Self::Char(*c)),
            StoreValue::String(s) => Ok(Self::String(Arc::clone(s))),
            StoreValue::Tuple(elems) => {
                let mut keys = Vec::with_capacity(elems.len());
                for elem in elems.iter() {
                    keys.push(Self::from_store_value(elem)?);
                }
                Ok(Self::Tuple(keys))
            }
            other => Err(format!(
                "type '{}' is not keyable for Map/Set; expected String, Int, Bool, Char, or a Tuple of keyable types",
                expr_type_name(other)
            )),
        }
    }

    pub(crate) fn to_store_value(&self) -> StoreValue {
        match self {
            Self::Bool(b) => StoreValue::Bool(*b),
            Self::Int(i) => StoreValue::Int(*i),
            Self::Char(c) => StoreValue::Char(*c),
            Self::String(s) => StoreValue::String(Arc::clone(s)),
            Self::Tuple(elems) => {
                StoreValue::tuple(elems.iter().map(Self::to_store_value).collect())
            }
        }
    }

    pub(crate) fn to_json(&self) -> JsonValue {
        match self {
            Self::Bool(b) => JsonValue::Bool(*b),
            Self::Int(i) => JsonValue::from(*i),
            Self::Char(c) => JsonValue::String(c.to_string()),
            Self::String(s) => JsonValue::from(s.as_ref()),
            Self::Tuple(elems) => JsonValue::Array(elems.iter().map(Self::to_json).collect()),
        }
    }
}

/// Payload carried by a tagged [`StoreValue::Variant`] (RFC-0008 §D.1).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum VariantPayload {
    Unit,
    Tuple(Arc<[StoreValue]>),
    Record(Arc<StoreRecord>),
}

/// One store or expression value.
///
/// Strings, record field names and error messages are owned, so a value
/// never depends on a string table. Strings, bytes, lists, tuples, maps, sets,
/// variants and records are shared: [`Clone`] bumps a refcount.
#[derive(Debug, Clone)]
pub(crate) enum StoreValue {
    None,
    Bool(bool),
    Int(i64),
    /// JSON integer that does not fit in `i64`.
    UInt(u64),
    Float(f64),
    Char(char),
    Bytes(Arc<[u8]>),
    String(Arc<str>),
    List(Arc<[StoreValue]>),
    Tuple(Arc<[StoreValue]>),
    Map(Arc<BTreeMap<MapKey, StoreValue>>),
    Set(Arc<BTreeSet<MapKey>>),
    Record(Arc<StoreRecord>),
    Variant {
        enum_name: Arc<str>,
        tag: Arc<str>,
        payload: VariantPayload,
    },
    /// `{"$expr_error": message}`.
    Error(Arc<str>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoreRecord {
    pub(crate) fields: Vec<(Arc<str>, StoreValue)>,
}

impl PartialEq for StoreValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::UInt(a), Self::UInt(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::Char(a), Self::Char(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a.as_ref() == b.as_ref(),
            (Self::String(a), Self::String(b)) => a == b,
            (Self::List(a), Self::List(b)) => a.as_ref() == b.as_ref(),
            (Self::Tuple(a), Self::Tuple(b)) => a.as_ref() == b.as_ref(),
            (Self::Map(a), Self::Map(b)) => a.as_ref() == b.as_ref(),
            (Self::Set(a), Self::Set(b)) => a.as_ref() == b.as_ref(),
            (Self::Record(a), Self::Record(b)) => a.fields == b.fields,
            (
                Self::Variant {
                    enum_name: ea,
                    tag: ta,
                    payload: pa,
                },
                Self::Variant {
                    enum_name: eb,
                    tag: tb,
                    payload: pb,
                },
            ) => (ea.is_empty() || eb.is_empty() || ea == eb) && ta == tb && pa == pb,
            (Self::Error(a), Self::Error(b)) => a == b,
            _ => false,
        }
    }
}

impl StoreValue {
    pub(crate) fn record(fields: Vec<(Arc<str>, StoreValue)>) -> Self {
        Self::Record(Arc::new(StoreRecord { fields }))
    }

    pub(crate) fn list(items: Vec<StoreValue>) -> Self {
        Self::List(Arc::from(items))
    }

    pub(crate) fn tuple(items: Vec<StoreValue>) -> Self {
        Self::Tuple(Arc::from(items))
    }

    pub(crate) fn bytes(raw: Vec<u8>) -> Self {
        Self::Bytes(Arc::from(raw))
    }

    pub(crate) fn map(entries: BTreeMap<MapKey, StoreValue>) -> Self {
        Self::Map(Arc::new(entries))
    }

    pub(crate) fn set(items: BTreeSet<MapKey>) -> Self {
        Self::Set(Arc::new(items))
    }

    /// Same bits as `serde_json` equality, with a pointer check so an unchanged
    /// collection compares in constant time.
    pub(crate) fn json_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bytes(a), Self::Bytes(b)) if Arc::ptr_eq(a, b) => true,
            (Self::List(a), Self::List(b)) if Arc::ptr_eq(a, b) => true,
            (Self::Tuple(a), Self::Tuple(b)) if Arc::ptr_eq(a, b) => true,
            (Self::Map(a), Self::Map(b)) if Arc::ptr_eq(a, b) => true,
            (Self::Set(a), Self::Set(b)) if Arc::ptr_eq(a, b) => true,
            (Self::Record(a), Self::Record(b)) if Arc::ptr_eq(a, b) => true,
            _ => self == other,
        }
    }

    pub(crate) fn from_json(value: &JsonValue) -> Self {
        match value {
            JsonValue::Null => Self::None,
            JsonValue::Bool(value) => Self::Bool(*value),
            JsonValue::Number(number) => from_number(number),
            JsonValue::String(text) => Self::String(arc(text)),
            JsonValue::Array(items) => Self::list(items.iter().map(Self::from_json).collect()),
            JsonValue::Object(map) => {
                if map.len() == 1
                    && let Some(b64) = map.get("$bytes").and_then(JsonValue::as_str)
                    && let Ok(raw) = grapheme_artifact::expr::decode_bytes_base64(b64)
                {
                    return Self::bytes(raw);
                }
                if let Some(tag) = map.get("$variant").and_then(JsonValue::as_str) {
                    if map.len() == 1 {
                        return Self::Variant {
                            enum_name: arc(""),
                            tag: arc(tag),
                            payload: VariantPayload::Unit,
                        };
                    }
                    if map.len() == 2
                        && let Some(values) = map.get("$values").and_then(JsonValue::as_array)
                    {
                        return Self::Variant {
                            enum_name: arc(""),
                            tag: arc(tag),
                            payload: VariantPayload::Tuple(Arc::from(
                                values.iter().map(Self::from_json).collect::<Vec<_>>(),
                            )),
                        };
                    }
                    let mut fields = Vec::with_capacity(map.len().saturating_sub(1));
                    for (name, v) in map {
                        if name != "$variant" {
                            fields.push((arc(name), Self::from_json(v)));
                        }
                    }
                    return Self::Variant {
                        enum_name: arc(""),
                        tag: arc(tag),
                        payload: VariantPayload::Record(Arc::new(StoreRecord { fields })),
                    };
                }
                let mut fields = Vec::with_capacity(map.len());
                for (name, value) in map {
                    fields.push((arc(name), Self::from_json(value)));
                }
                Self::record(fields)
            }
        }
    }

    pub(crate) fn to_json(&self) -> JsonValue {
        match self {
            Self::None => JsonValue::Null,
            Self::Bool(value) => JsonValue::from(*value),
            Self::Int(value) => JsonValue::from(*value),
            Self::UInt(value) => JsonValue::from(*value),
            Self::Float(value) => JsonValue::from(*value),
            Self::Char(ch) => JsonValue::String(ch.to_string()),
            Self::Bytes(raw) => grapheme_artifact::expr::bytes_to_json(raw),
            Self::String(id) => JsonValue::from(id.as_ref()),
            Self::List(items) | Self::Tuple(items) => {
                JsonValue::Array(items.iter().map(|item| item.to_json()).collect())
            }
            Self::Map(entries) => {
                // RFC-0008 §B.4: String-keyed (or empty) maps serialize as sorted JSON objects;
                // non-string-keyed maps serialize as sorted `[key, value]` pair arrays.
                let all_string_keys = entries
                    .keys()
                    .all(|key| matches!(key, MapKey::String(_)));
                if all_string_keys {
                    let mut map = Map::new();
                    for (k, v) in entries.iter() {
                        if let MapKey::String(s) = k {
                            map.insert(s.as_ref().to_string(), v.to_json());
                        }
                    }
                    JsonValue::Object(map)
                } else {
                    JsonValue::Array(
                        entries
                            .iter()
                            .map(|(k, v)| JsonValue::Array(vec![k.to_json(), v.to_json()]))
                            .collect(),
                    )
                }
            }
            Self::Set(items) => JsonValue::Array(items.iter().map(MapKey::to_json).collect()),
            Self::Record(record) => {
                let mut map = Map::new();
                for (name, value) in &record.fields {
                    map.insert(name.as_ref().to_string(), value.to_json());
                }
                JsonValue::Object(map)
            }
            Self::Variant { tag, payload, .. } => {
                let mut map = Map::new();
                map.insert("$variant".to_string(), JsonValue::from(tag.as_ref()));
                match payload {
                    VariantPayload::Unit => {}
                    VariantPayload::Tuple(elems) => {
                        map.insert(
                            "$values".to_string(),
                            JsonValue::Array(elems.iter().map(Self::to_json).collect()),
                        );
                    }
                    VariantPayload::Record(record) => {
                        for (name, value) in &record.fields {
                            map.insert(name.as_ref().to_string(), value.to_json());
                        }
                    }
                }
                JsonValue::Object(map)
            }
            Self::Error(message) => {
                let mut map = Map::new();
                map.insert(
                    EXPR_ERROR_KEY.to_string(),
                    JsonValue::from(message.as_ref()),
                );
                JsonValue::Object(map)
            }
        }
    }

    /// View-prop form. Strings go into the tree's table. Records go through the
    /// same style and colour classification as a JSON prop, so `ir` stays
    /// byte-identical. Row text and ids never hit that path.
    pub(crate) fn to_prop(&self, intern: &mut StringInterner) -> PropValue {
        match self {
            Self::None => PropValue::Unit,
            Self::Bool(value) => PropValue::Bool(*value),
            Self::Int(value) => PropValue::Int(*value),
            Self::UInt(value) => match i64::try_from(*value) {
                Ok(int) => PropValue::Int(int),
                Err(_) => PropValue::Float(*value as f64),
            },
            Self::Float(value) => PropValue::Float(*value),
            Self::Char(ch) => {
                let mut buf = [0u8; 4];
                PropValue::String(intern.intern(ch.encode_utf8(&mut buf)))
            }
            Self::String(text) => PropValue::String(intern.intern(text)),
            Self::List(items) | Self::Tuple(items) => {
                PropValue::List(items.iter().map(|item| item.to_prop(intern)).collect())
            }
            Self::Set(items) => PropValue::List(
                items
                    .iter()
                    .map(|item| item.to_store_value().to_prop(intern))
                    .collect(),
            ),
            Self::Error(message) => {
                PropValue::Enum(intern.intern(EXPR_ERROR_KEY), intern.intern(message))
            }
            Self::Record(_) | Self::Variant { .. } | Self::Map(_) | Self::Bytes(_) => {
                classify_value(&self.to_json(), intern)
            }
        }
    }

    pub(crate) fn as_list(&self) -> Option<&[StoreValue]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(id) => Some(id.as_ref()),
            _ => None,
        }
    }

    pub(crate) fn as_char(&self) -> Option<char> {
        match self {
            Self::Char(c) => Some(*c),
            Self::String(s) => {
                let mut chars = s.chars();
                let ch = chars.next()?;
                if chars.next().is_some() {
                    None
                } else {
                    Some(ch)
                }
            }
            _ => None,
        }
    }

    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(raw) => Some(raw.as_ref()),
            _ => None,
        }
    }

    pub(crate) fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            Self::UInt(value) => i64::try_from(*value).ok(),
            _ => None,
        }
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(value) => Some(*value as f64),
            Self::UInt(value) => Some(*value as f64),
            Self::Float(value) => Some(*value),
            _ => None,
        }
    }

    fn is_number(&self) -> bool {
        matches!(self, Self::Int(_) | Self::UInt(_) | Self::Float(_))
    }

    /// Unquoted string, or compact JSON for everything else.
    pub(crate) fn display(&self) -> String {
        match self {
            Self::String(id) => id.as_ref().to_string(),
            Self::Char(ch) => ch.to_string(),
            other => other.to_json().to_string(),
        }
    }

    /// Text used as a `for` row key. Matches `serde_json` number spelling.
    pub(crate) fn row_key(&self) -> Result<String, String> {
        let raw = match self {
            Self::String(id) => {
                let text = id.as_ref();
                if text.is_empty() {
                    return Err("for key must be a non-empty string or number".to_string());
                }
                text.to_string()
            }
            Self::Int(value) => value.to_string(),
            Self::UInt(value) => value.to_string(),
            Self::Float(value) => JsonValue::from(*value).to_string(),
            other => {
                return Err(format!(
                    "for key must be a non-empty string or number, found {}",
                    view_type_name(other)
                ));
            }
        };
        Ok(raw)
    }

    pub(crate) fn first_error(&self) -> Option<&str> {
        match self {
            Self::Error(message) => Some(message.as_ref()),
            Self::List(items) | Self::Tuple(items) => {
                items.iter().find_map(|item| item.first_error())
            }
            Self::Map(entries) => entries.values().find_map(|value| value.first_error()),
            Self::Variant { payload, .. } => match payload {
                VariantPayload::Unit => None,
                VariantPayload::Tuple(elems) => elems.iter().find_map(|item| item.first_error()),
                VariantPayload::Record(record) => record
                    .fields
                    .iter()
                    .find_map(|(_, value)| value.first_error()),
            },
            Self::Record(record) => {
                if record.fields.len() == 1 {
                    let (name, value) = &record.fields[0];
                    if name.as_ref() == EXPR_ERROR_KEY
                        && let Some(message) = value.as_str()
                    {
                        return Some(message);
                    }
                }
                record
                    .fields
                    .iter()
                    .find_map(|(_, value)| value.first_error())
            }
            _ => None,
        }
    }

    fn get_member<'a>(&'a self, name: &str) -> Option<&'a StoreValue> {
        let Self::Record(record) = self else {
            return None;
        };
        record
            .fields
            .iter()
            .find(|(key, _)| key.as_ref() == name)
            .map(|(_, value)| value)
    }

    /// Dotted path. A final `count` that is not a field is the length of a
    /// list, map, set or string. The result shares collection storage.
    pub(crate) fn select(&self, path: &str) -> Option<Self> {
        let mut current = self;
        let mut segments = path.split('.').peekable();
        while let Some(segment) = segments.next() {
            if segment.is_empty() {
                return None;
            }
            if let Some(next) = current.get_member(segment) {
                current = next;
                continue;
            }
            if segment == "count" && segments.peek().is_none() {
                return current.count();
            }
            return None;
        }
        Some(current.clone())
    }

    /// Borrow `path` when every segment is a real field. `count` is computed,
    /// so it is not borrowed.
    pub(crate) fn walk<'a>(&'a self, path: &str) -> Option<&'a Self> {
        let mut current = self;
        for segment in path.split('.') {
            if segment.is_empty() {
                return None;
            }
            current = current.get_member(segment)?;
        }
        Some(current)
    }

    fn count(&self) -> Option<Self> {
        match self {
            Self::List(items) => Some(int_len(items.len())),
            Self::Map(entries) => Some(int_len(entries.len())),
            Self::Set(items) => Some(int_len(items.len())),
            Self::Bytes(raw) => Some(int_len(raw.len())),
            Self::String(id) => Some(int_len(id.as_ref().chars().count())),
            _ => None,
        }
    }
}

fn arc(text: &str) -> Arc<str> {
    Arc::from(text)
}

fn from_number(number: &Number) -> StoreValue {
    if let Some(int) = number.as_i64() {
        StoreValue::Int(int)
    } else if let Some(uint) = number.as_u64() {
        StoreValue::UInt(uint)
    } else if let Some(float) = number.as_f64() {
        StoreValue::Float(float)
    } else {
        StoreValue::None
    }
}

fn int_len(len: usize) -> StoreValue {
    match i64::try_from(len) {
        Ok(value) => StoreValue::Int(value),
        Err(_) => StoreValue::UInt(len as u64),
    }
}

fn split_once(path: &str) -> Option<(&str, Option<&str>)> {
    if path.is_empty() {
        return None;
    }
    match path.split_once('.') {
        Some((head, rest)) if !head.is_empty() => Some((head, Some(rest))),
        Some(_) => None,
        None => Some((path, None)),
    }
}

pub(crate) fn view_type_name(value: &StoreValue) -> &'static str {
    match value {
        StoreValue::None => "None",
        StoreValue::Bool(_) => "Bool",
        StoreValue::Int(_) | StoreValue::UInt(_) | StoreValue::Float(_) => "Number",
        StoreValue::Char(_) => "Char",
        StoreValue::Bytes(_) => "Bytes",
        StoreValue::String(_) => "String",
        StoreValue::List(_) => "List",
        StoreValue::Tuple(_) => "Tuple",
        StoreValue::Map(_) => "Map",
        StoreValue::Set(_) => "Set",
        StoreValue::Variant { .. } => "Variant",
        StoreValue::Record(_) | StoreValue::Error(_) => "Object",
    }
}

fn expr_type_name(value: &StoreValue) -> &'static str {
    match value {
        StoreValue::None => "None",
        StoreValue::Bool(_) => "Bool",
        StoreValue::Float(_) => "Float",
        StoreValue::Int(_) | StoreValue::UInt(_) => "Int",
        StoreValue::Char(_) => "Char",
        StoreValue::Bytes(_) => "Bytes",
        StoreValue::String(_) => "String",
        StoreValue::List(_) => "List",
        StoreValue::Tuple(_) => "Tuple",
        StoreValue::Map(_) => "Map",
        StoreValue::Set(_) => "Set",
        StoreValue::Variant { .. } => "Variant",
        StoreValue::Record(_) | StoreValue::Error(_) => "Object",
    }
}

fn is_error(value: &StoreValue) -> bool {
    matches!(value, StoreValue::Error(_))
}

/// Evaluates a view or store-default expression (`$var`, `$symbol`, `$expr`).
///
/// `lookup` resolves a path with any `state.` prefix already removed. A missing
/// path is null.
pub(crate) fn eval_view(
    value: &JsonValue,
    lookup: &mut dyn FnMut(&str) -> StoreValue,
) -> StoreValue {
    match value {
        JsonValue::Object(map) => {
            if map.len() == 1 {
                if let Some(path) = map.get("$var").and_then(JsonValue::as_str) {
                    let path = path.strip_prefix("state.").unwrap_or(path);
                    return lookup(path);
                }
                if let Some(symbol) = map.get("$symbol").and_then(JsonValue::as_str) {
                    return StoreValue::String(arc(symbol));
                }
                if let Some(b64) = map.get("$bytes").and_then(JsonValue::as_str)
                    && let Ok(raw) = grapheme_artifact::expr::decode_bytes_base64(b64)
                {
                    return StoreValue::bytes(raw);
                }
            }
            if let Some((op, args)) = expr_parts(map) {
                return evaluate(op, args, |arg| eval_view(arg, lookup));
            }
            let mut fields = Vec::with_capacity(map.len());
            for (name, child) in map {
                fields.push((arc(name), eval_view(child, lookup)));
            }
            StoreValue::record(fields)
        }
        JsonValue::Array(items) => {
            StoreValue::list(items.iter().map(|item| eval_view(item, lookup)).collect())
        }
        JsonValue::String(text) => StoreValue::String(arc(text)),
        other => StoreValue::from_json(other),
    }
}

/// Runtime template resolution for mutation and task arguments.
///
/// This follows `resolve_current_templates`: `$var` reads locals, then
/// `$state` / `$current`, and strings interpolate `{$state.field}`.
pub(crate) struct TemplateScope<'a> {
    pub(crate) state: &'a StoreFields,
    pub(crate) current: &'a StoreValue,
    pub(crate) locals: &'a BTreeMap<String, StoreValue>,
}

pub(crate) fn resolve_template(value: &JsonValue, scope: &TemplateScope<'_>) -> StoreValue {
    match value {
        JsonValue::Object(map) => {
            if map.len() == 1
                && let Some(reference) = map.get("$var").and_then(JsonValue::as_str)
            {
                return resolve_reference(reference, scope);
            }
            if let Some((op, args)) = expr_parts(map) {
                return evaluate(op, args, |arg| resolve_template(arg, scope));
            }
            let mut fields = Vec::with_capacity(map.len());
            for (name, child) in map {
                fields.push((arc(name), resolve_template(child, scope)));
            }
            StoreValue::record(fields)
        }
        JsonValue::Array(items) => StoreValue::list(
            items
                .iter()
                .map(|item| resolve_template(item, scope))
                .collect(),
        ),
        JsonValue::String(text) => resolve_string_template(text, scope),
        other => StoreValue::from_json(other),
    }
}

fn resolve_reference(reference: &str, scope: &TemplateScope<'_>) -> StoreValue {
    if let Some(value) = resolve_local(reference, scope) {
        return value;
    }
    if reference == "state" {
        return record_of_fields(scope.state);
    }
    if reference == "current" {
        return scope.current.clone();
    }
    if let Some(path) = reference.strip_prefix("state.") {
        return scope.state.select(path).unwrap_or(StoreValue::None);
    }
    if let Some(path) = reference.strip_prefix("current.") {
        return scope.current.select(path).unwrap_or(StoreValue::None);
    }
    if reference == "item"
        || reference == "loop"
        || reference.starts_with("item.")
        || reference.starts_with("loop.")
    {
        return StoreValue::None;
    }
    StoreValue::String(arc(&format!("${reference}")))
}

fn record_of_fields(fields: &StoreFields) -> StoreValue {
    fields.to_record()
}

fn resolve_local(reference: &str, scope: &TemplateScope<'_>) -> Option<StoreValue> {
    if reference == "args" {
        return Some(locals_record(scope));
    }
    if let Some(path) = reference.strip_prefix("args.") {
        return locals_record(scope).select(path);
    }
    if let Some(value) = scope.locals.get(reference) {
        return Some(value.clone());
    }
    if let Some((name, path)) = reference.split_once('.')
        && let Some(value) = scope.locals.get(name)
    {
        return Some(value.select(path).unwrap_or(StoreValue::None));
    }
    None
}

fn locals_record(scope: &TemplateScope<'_>) -> StoreValue {
    let mut fields = Vec::with_capacity(scope.locals.len());
    for (name, value) in scope.locals {
        fields.push((arc(name), value.clone()));
    }
    StoreValue::record(fields)
}

fn resolve_string_template(template: &str, scope: &TemplateScope<'_>) -> StoreValue {
    if let Some(reference) = template.strip_prefix('$')
        && reference
            .chars()
            .all(|ch| is_selector_char(ch) || ch == '.')
        && let Some(value) = resolve_local(reference, scope)
    {
        return value;
    }
    if template == "$state" {
        return record_of_fields(scope.state);
    }
    if template == "$current" {
        return scope.current.clone();
    }
    if let Some(path) = template.strip_prefix("$state.")
        && path.chars().all(is_selector_char)
    {
        return scope.state.select(path).unwrap_or(StoreValue::None);
    }
    if let Some(path) = template.strip_prefix("$current.")
        && path.chars().all(is_selector_char)
    {
        return scope.current.select(path).unwrap_or(StoreValue::None);
    }
    if template == "$item" || template == "$loop" {
        return StoreValue::None;
    }
    if (template.starts_with("$item.") || template.starts_with("$loop."))
        && template.chars().skip(1).all(is_selector_char)
    {
        return StoreValue::None;
    }

    if !template.contains('$') {
        return StoreValue::String(arc(template));
    }

    let mut out = String::new();
    let bytes = template.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'{'
            && index + 1 < bytes.len()
            && bytes[index + 1] == b'$'
            && let Some((end, text)) = braced_at(template, index + 1, scope)
        {
            out.push_str(&text);
            index = end;
            continue;
        }
        if bytes[index] == b'$'
            && let Some((end, text)) = bare_at(template, index, scope)
        {
            out.push_str(&text);
            index = end;
            continue;
        }
        out.push(bytes[index] as char);
        index += 1;
    }
    StoreValue::String(arc(&out))
}

fn braced_at(template: &str, dollar: usize, scope: &TemplateScope<'_>) -> Option<(usize, String)> {
    let (end, value) = dollar_expr_at(template, dollar, scope)?;
    if end < template.len() && template.as_bytes()[end] == b'}' {
        Some((end + 1, value.display()))
    } else {
        None
    }
}

fn bare_at(template: &str, dollar: usize, scope: &TemplateScope<'_>) -> Option<(usize, String)> {
    let (end, value) = dollar_expr_at(template, dollar, scope)?;
    Some((end, value.display()))
}

fn dollar_expr_at(
    template: &str,
    dollar: usize,
    scope: &TemplateScope<'_>,
) -> Option<(usize, StoreValue)> {
    if !template[dollar..].starts_with('$') {
        return None;
    }
    let reserved = ["$state", "$current", "$item", "$loop", "$args"];
    let mut matched = None;
    for prefix in reserved {
        if template[dollar..].starts_with(prefix) {
            matched = Some(prefix);
            break;
        }
    }
    if let Some(prefix) = matched {
        let mut index = dollar + prefix.len();
        if index < template.len() && template.as_bytes()[index] == b'.' {
            index += 1;
            let start = index;
            while index < template.len() && is_selector_char(template.as_bytes()[index] as char) {
                index += 1;
            }
            let path = &template[start..index];
            let value = match prefix {
                "$state" => scope.state.select(path).unwrap_or(StoreValue::None),
                "$current" => scope.current.select(path).unwrap_or(StoreValue::None),
                "$args" => {
                    resolve_local(&format!("args.{path}"), scope).unwrap_or(StoreValue::None)
                }
                _ => StoreValue::None,
            };
            return Some((index, value));
        }
        let value = match prefix {
            "$state" => record_of_fields(scope.state),
            "$current" => scope.current.clone(),
            "$args" => resolve_local("args", scope).unwrap_or(StoreValue::None),
            _ => StoreValue::None,
        };
        return Some((index, value));
    }

    let mut index = dollar + 1;
    if index >= template.len() || !is_ident_start(template.as_bytes()[index] as char) {
        return None;
    }
    index += 1;
    while index < template.len() && is_selector_char(template.as_bytes()[index] as char) {
        index += 1;
    }
    let mut end = index;
    if end < template.len() && template.as_bytes()[end] == b'.' {
        end += 1;
        let start = end;
        while end < template.len() && is_selector_char(template.as_bytes()[end] as char) {
            end += 1;
        }
        if end == start {
            return None;
        }
    }
    let reference = &template[dollar + 1..end];
    let value = resolve_local(reference, scope)?;
    Some((end, value))
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_selector_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '.'
}

pub(crate) fn evaluate(
    op: &str,
    args: &[JsonValue],
    mut resolve: impl FnMut(&JsonValue) -> StoreValue,
) -> StoreValue {
    let mut arg = |index: usize| {
        args.get(index)
            .map(&mut resolve)
            .unwrap_or(StoreValue::None)
    };
    macro_rules! operand {
        ($index:expr) => {{
            let value = arg($index);
            if is_error(&value) {
                return value;
            }
            value
        }};
    }
    match op {
        "if" => {
            if truthy(&operand!(0)) {
                arg(1)
            } else {
                arg(2)
            }
        }
        "??" => {
            let left = operand!(0);
            if matches!(left, StoreValue::None) {
                arg(1)
            } else {
                left
            }
        }
        "&&" => StoreValue::Bool(truthy(&operand!(0)) && truthy(&operand!(1))),
        "||" => StoreValue::Bool(truthy(&operand!(0)) || truthy(&operand!(1))),
        "!" => StoreValue::Bool(!truthy(&operand!(0))),
        "neg" => negate(&operand!(0)),
        "map.from" => {
            let mut entries = BTreeMap::new();
            let mut i = 0;
            while i + 1 < args.len() {
                let k = operand!(i);
                let v = operand!(i + 1);
                match MapKey::from_store_value(&k) {
                    Ok(key) => {
                        entries.insert(key, v);
                    }
                    Err(msg) => return StoreValue::Error(arc(&msg)),
                }
                i += 2;
            }
            StoreValue::map(entries)
        }
        "set.from" => {
            let mut items = BTreeSet::new();
            for i in 0..args.len() {
                let item = operand!(i);
                match MapKey::from_store_value(&item) {
                    Ok(key) => {
                        items.insert(key);
                    }
                    Err(msg) => return StoreValue::Error(arc(&msg)),
                }
            }
            StoreValue::set(items)
        }
        "tuple.from" => {
            let mut items = Vec::with_capacity(args.len());
            for i in 0..args.len() {
                items.push(operand!(i));
            }
            StoreValue::tuple(items)
        }
        "tuple.get" => {
            let tup = operand!(0);
            let idx = operand!(1);
            match (&tup, idx.as_i64()) {
                (StoreValue::Tuple(items) | StoreValue::List(items), Some(i)) if i >= 0 => items
                    .get(i as usize)
                    .cloned()
                    .unwrap_or_else(|| {
                        error(format!(
                            "tuple index '.{i}' out of bounds (len {})",
                            items.len()
                        ))
                    }),
                _ => error(format!(
                    "tuple.get expects (Tuple, Int), found ({}, {})",
                    expr_type_name(&tup),
                    expr_type_name(&idx)
                )),
            }
        }
        "variant.unit" => {
            let enum_val = operand!(0);
            let tag_val = operand!(1);
            let (Some(enum_name), Some(tag)) = (enum_val.as_str(), tag_val.as_str()) else {
                return error("variant.unit expects (enum_name, tag)".to_string());
            };
            StoreValue::Variant {
                enum_name: arc(enum_name),
                tag: arc(tag),
                payload: VariantPayload::Unit,
            }
        }
        "variant.tuple" => {
            let enum_val = operand!(0);
            let tag_val = operand!(1);
            let (Some(enum_name), Some(tag)) = (enum_val.as_str(), tag_val.as_str()) else {
                return error("variant.tuple expects (enum_name, tag, ...)".to_string());
            };
            let mut elems = Vec::with_capacity(args.len().saturating_sub(2));
            for i in 2..args.len() {
                elems.push(operand!(i));
            }
            StoreValue::Variant {
                enum_name: arc(enum_name),
                tag: arc(tag),
                payload: VariantPayload::Tuple(Arc::from(elems)),
            }
        }
        "variant.record" => {
            let enum_val = operand!(0);
            let tag_val = operand!(1);
            let (Some(enum_name), Some(tag)) = (enum_val.as_str(), tag_val.as_str()) else {
                return error("variant.record expects (enum_name, tag, k, v, ...)".to_string());
            };
            let mut fields = Vec::with_capacity(args.len().saturating_sub(2) / 2);
            let mut i = 2;
            while i + 1 < args.len() {
                let k_val = operand!(i);
                let v_val = operand!(i + 1);
                let Some(k) = k_val.as_str() else {
                    return error("variant.record field name must be a string".to_string());
                };
                fields.push((arc(k), v_val));
                i += 2;
            }
            StoreValue::Variant {
                enum_name: arc(enum_name),
                tag: arc(tag),
                payload: VariantPayload::Record(Arc::new(StoreRecord { fields })),
            }
        }
        "method" => {
            let receiver = operand!(0);
            let method_val = operand!(1);
            let Some(method) = method_val.as_str() else {
                return StoreValue::Error(arc("method name must be a string"));
            };
            let mut method_args = Vec::with_capacity(args.len().saturating_sub(2));
            for i in 2..args.len() {
                method_args.push(operand!(i));
            }
            eval_store_method(receiver, method, &method_args)
        }
        op if grapheme_artifact::expr::is_slice3_builtin_op(op) => {
            let mut vals = Vec::with_capacity(args.len());
            for i in 0..args.len() {
                vals.push(operand!(i));
            }
            eval_store_builtin(op, &vals)
        }
        _ => {
            let left = operand!(0);
            let right = operand!(1);
            binary(op, &left, &right)
        }
    }
}

fn eval_store_builtin(op: &str, args: &[StoreValue]) -> StoreValue {
    match op {
        "char.lit" => match args.first().and_then(StoreValue::as_char) {
            Some(c) => StoreValue::Char(c),
            None => error("char.lit expects a 1-character string".to_string()),
        },
        "char.to_int" => match args.first().and_then(StoreValue::as_char) {
            Some(c) => StoreValue::Int(c as u32 as i64),
            None => error("char.to_int expects Char".to_string()),
        },
        "char.from_int" => match args.first().and_then(StoreValue::as_i64) {
            Some(n) if n >= 0 => u32::try_from(n)
                .ok()
                .and_then(char::from_u32)
                .map(StoreValue::Char)
                .unwrap_or(StoreValue::None),
            Some(_) => StoreValue::None,
            None => error("char.from_int expects Int".to_string()),
        },
        "char.is_ascii_digit" => match args.first().and_then(StoreValue::as_char) {
            Some(c) => StoreValue::Bool(c.is_ascii_digit()),
            None => error("char.is_ascii_digit expects Char".to_string()),
        },
        "char.is_ascii_alpha" => match args.first().and_then(StoreValue::as_char) {
            Some(c) => StoreValue::Bool(c.is_ascii_alphabetic()),
            None => error("char.is_ascii_alpha expects Char".to_string()),
        },
        "char.is_ascii_alnum" => match args.first().and_then(StoreValue::as_char) {
            Some(c) => StoreValue::Bool(c.is_ascii_alphanumeric()),
            None => error("char.is_ascii_alnum expects Char".to_string()),
        },
        "char.is_whitespace" => match args.first().and_then(StoreValue::as_char) {
            Some(c) => StoreValue::Bool(c.is_whitespace()),
            None => error("char.is_whitespace expects Char".to_string()),
        },
        "char.to_string" => match args.first().and_then(StoreValue::as_char) {
            Some(c) => {
                let mut buf = [0u8; 4];
                StoreValue::String(arc(c.encode_utf8(&mut buf)))
            }
            None => error("char.to_string expects Char".to_string()),
        },
        "bytes.empty" => StoreValue::bytes(Vec::new()),
        "bytes.from_utf8" => match args.first().and_then(StoreValue::as_str) {
            Some(s) => StoreValue::bytes(s.as_bytes().to_vec()),
            None => error("bytes.from_utf8 expects String".to_string()),
        },
        "bytes.to_utf8" => match args.first().and_then(StoreValue::as_bytes) {
            Some(raw) => match std::str::from_utf8(raw) {
                Ok(s) => StoreValue::String(arc(s)),
                Err(_) => StoreValue::None,
            },
            None => error("bytes.to_utf8 expects Bytes".to_string()),
        },
        "bytes.from_list" => match args.first().and_then(StoreValue::as_list) {
            Some(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let Some(n) = item.as_i64() else {
                        return StoreValue::None;
                    };
                    if !(0..=255).contains(&n) {
                        return StoreValue::None;
                    }
                    out.push(n as u8);
                }
                StoreValue::bytes(out)
            }
            None => error("bytes.from_list expects [Int]".to_string()),
        },
        "bytes.len" => match args.first().and_then(StoreValue::as_bytes) {
            Some(raw) => int_len(raw.len()),
            None => error("bytes.len expects Bytes".to_string()),
        },
        "bytes.is_empty" => match args.first().and_then(StoreValue::as_bytes) {
            Some(raw) => StoreValue::Bool(raw.is_empty()),
            None => error("bytes.is_empty expects Bytes".to_string()),
        },
        "bytes.get" => match (
            args.first().and_then(StoreValue::as_bytes),
            args.get(1).and_then(StoreValue::as_i64),
        ) {
            (Some(raw), Some(idx)) if idx >= 0 => raw
                .get(idx as usize)
                .map(|b| StoreValue::Int(*b as i64))
                .unwrap_or(StoreValue::None),
            (Some(_), Some(_)) => StoreValue::None,
            _ => error("bytes.get expects (Bytes, Int)".to_string()),
        },
        "bytes.slice" => match (
            args.first().and_then(StoreValue::as_bytes),
            args.get(1).and_then(StoreValue::as_i64),
            args.get(2).and_then(StoreValue::as_i64),
        ) {
            (Some(raw), Some(start), Some(end)) => {
                let len = raw.len() as i64;
                let s = start.clamp(0, len) as usize;
                let e = end.clamp(0, len) as usize;
                if s >= e {
                    StoreValue::bytes(Vec::new())
                } else {
                    StoreValue::bytes(raw[s..e].to_vec())
                }
            }
            _ => error("bytes.slice expects (Bytes, Int, Int)".to_string()),
        },
        "bytes.concat" => match (
            args.first().and_then(StoreValue::as_bytes),
            args.get(1).and_then(StoreValue::as_bytes),
        ) {
            (Some(a), Some(b)) => {
                let mut out = Vec::with_capacity(a.len() + b.len());
                out.extend_from_slice(a);
                out.extend_from_slice(b);
                StoreValue::bytes(out)
            }
            _ => error("bytes.concat expects (Bytes, Bytes)".to_string()),
        },
        "str.len_bytes" => match args.first().and_then(StoreValue::as_str) {
            Some(s) => int_len(s.len()),
            None => error("str.len_bytes expects String".to_string()),
        },
        "str.byte_at" => match (
            args.first().and_then(StoreValue::as_str),
            args.get(1).and_then(StoreValue::as_i64),
        ) {
            (Some(s), Some(offset)) if offset >= 0 => s
                .as_bytes()
                .get(offset as usize)
                .map(|b| StoreValue::Int(*b as i64))
                .unwrap_or(StoreValue::None),
            (Some(_), Some(_)) => StoreValue::None,
            _ => error("str.byte_at expects (String, Int)".to_string()),
        },
        "str.char_at_byte" => match (
            args.first().and_then(StoreValue::as_str),
            args.get(1).and_then(StoreValue::as_i64),
        ) {
            (Some(s), Some(offset)) if offset >= 0 => {
                let off = offset as usize;
                if off < s.len() && s.is_char_boundary(off) {
                    s[off..]
                        .chars()
                        .next()
                        .map(StoreValue::Char)
                        .unwrap_or(StoreValue::None)
                } else {
                    StoreValue::None
                }
            }
            (Some(_), Some(_)) => StoreValue::None,
            _ => error("str.char_at_byte expects (String, Int)".to_string()),
        },
        "str.next_char_offset" => match (
            args.first().and_then(StoreValue::as_str),
            args.get(1).and_then(StoreValue::as_i64),
        ) {
            (Some(s), Some(offset)) if offset >= 0 => {
                let off = offset as usize;
                if off < s.len() && s.is_char_boundary(off) {
                    s[off..]
                        .chars()
                        .next()
                        .map(|c| int_len(off + c.len_utf8()))
                        .unwrap_or(StoreValue::None)
                } else {
                    StoreValue::None
                }
            }
            (Some(_), Some(_)) => StoreValue::None,
            _ => error("str.next_char_offset expects (String, Int)".to_string()),
        },
        "str.slice_bytes" => match (
            args.first().and_then(StoreValue::as_str),
            args.get(1).and_then(StoreValue::as_i64),
            args.get(2).and_then(StoreValue::as_i64),
        ) {
            (Some(s), Some(start), Some(end)) if start >= 0 && end >= start => {
                let (st, en) = (start as usize, end as usize);
                if en <= s.len() && s.is_char_boundary(st) && s.is_char_boundary(en) {
                    StoreValue::String(arc(&s[st..en]))
                } else {
                    StoreValue::None
                }
            }
            (Some(_), Some(_), Some(_)) => StoreValue::None,
            _ => error("str.slice_bytes expects (String, Int, Int)".to_string()),
        },
        "str.starts_with_at" => match (
            args.first().and_then(StoreValue::as_str),
            args.get(1).and_then(StoreValue::as_i64),
            args.get(2).and_then(StoreValue::as_str),
        ) {
            (Some(s), Some(offset), Some(prefix)) if offset >= 0 => StoreValue::Bool(
                s.as_bytes()
                    .get(offset as usize..)
                    .is_some_and(|tail| tail.starts_with(prefix.as_bytes())),
            ),
            (Some(_), Some(_), Some(_)) => StoreValue::Bool(false),
            _ => error("str.starts_with_at expects (String, Int, String)".to_string()),
        },
        _ => error(format!("unknown builtin op '{op}'")),
    }
}

fn eval_store_method(receiver: StoreValue, method: &str, args: &[StoreValue]) -> StoreValue {
    match receiver {
        StoreValue::Char(_) => {
            let mut full = Vec::with_capacity(args.len() + 1);
            full.push(receiver);
            full.extend(args.iter().cloned());
            eval_store_builtin(&format!("char.{method}"), &full)
        }
        StoreValue::Bytes(_) => {
            let mut full = Vec::with_capacity(args.len() + 1);
            full.push(receiver);
            full.extend(args.iter().cloned());
            eval_store_builtin(&format!("bytes.{method}"), &full)
        }
        StoreValue::String(_) => {
            let mut full = Vec::with_capacity(args.len() + 1);
            full.push(receiver);
            full.extend(args.iter().cloned());
            if matches!(
                method,
                "len_bytes"
                    | "byte_at"
                    | "char_at_byte"
                    | "next_char_offset"
                    | "slice_bytes"
                    | "starts_with_at"
            ) {
                return eval_store_builtin(&format!("str.{method}"), &full);
            }
            if matches!(
                method,
                "to_int"
                    | "is_ascii_digit"
                    | "is_ascii_alpha"
                    | "is_ascii_alnum"
                    | "is_whitespace"
                    | "to_string"
            ) {
                return eval_store_builtin(&format!("char.{method}"), &full);
            }
            error(format!("String has no method '{method}'"))
        }
        StoreValue::Map(mut entries) => match method {
            "get" => match args.first().map(MapKey::from_store_value) {
                Some(Ok(key)) => entries.get(&key).cloned().unwrap_or(StoreValue::None),
                Some(Err(msg)) => StoreValue::Error(arc(&msg)),
                None => StoreValue::Error(arc("Map.get requires 1 argument")),
            },
            "has" => match args.first().map(MapKey::from_store_value) {
                Some(Ok(key)) => StoreValue::Bool(entries.contains_key(&key)),
                Some(Err(msg)) => StoreValue::Error(arc(&msg)),
                None => StoreValue::Error(arc("Map.has requires 1 argument")),
            },
            "set" => {
                let Some(raw_k) = args.first() else {
                    return StoreValue::Error(arc("Map.set requires 2 arguments"));
                };
                let Some(val) = args.get(1) else {
                    return StoreValue::Error(arc("Map.set requires 2 arguments"));
                };
                match MapKey::from_store_value(raw_k) {
                    Ok(key) => {
                        Arc::make_mut(&mut entries).insert(key, val.clone());
                        StoreValue::Map(entries)
                    }
                    Err(msg) => StoreValue::Error(arc(&msg)),
                }
            }
            "remove" => match args.first().map(MapKey::from_store_value) {
                Some(Ok(key)) => {
                    Arc::make_mut(&mut entries).remove(&key);
                    StoreValue::Map(entries)
                }
                Some(Err(msg)) => StoreValue::Error(arc(&msg)),
                None => StoreValue::Error(arc("Map.remove requires 1 argument")),
            },
            "keys" => StoreValue::list(entries.keys().map(MapKey::to_store_value).collect()),
            "values" => StoreValue::list(entries.values().cloned().collect()),
            "len" => int_len(entries.len()),
            "is_empty" => StoreValue::Bool(entries.is_empty()),
            _ => StoreValue::Error(arc(&format!("Map has no method '{method}'"))),
        },
        StoreValue::Set(mut items) => match method {
            "has" => match args.first().map(MapKey::from_store_value) {
                Some(Ok(key)) => StoreValue::Bool(items.contains(&key)),
                Some(Err(msg)) => StoreValue::Error(arc(&msg)),
                None => StoreValue::Error(arc("Set.has requires 1 argument")),
            },
            "insert" => match args.first().map(MapKey::from_store_value) {
                Some(Ok(key)) => {
                    Arc::make_mut(&mut items).insert(key);
                    StoreValue::Set(items)
                }
                Some(Err(msg)) => StoreValue::Error(arc(&msg)),
                None => StoreValue::Error(arc("Set.insert requires 1 argument")),
            },
            "remove" => match args.first().map(MapKey::from_store_value) {
                Some(Ok(key)) => {
                    Arc::make_mut(&mut items).remove(&key);
                    StoreValue::Set(items)
                }
                Some(Err(msg)) => StoreValue::Error(arc(&msg)),
                None => StoreValue::Error(arc("Set.remove requires 1 argument")),
            },
            "union" => match args.first() {
                Some(StoreValue::Set(other)) => {
                    let out = items.union(other).cloned().collect();
                    StoreValue::set(out)
                }
                Some(StoreValue::List(other)) => {
                    let mut out = (*items).clone();
                    for item in other.iter() {
                        match MapKey::from_store_value(item) {
                            Ok(k) => {
                                out.insert(k);
                            }
                            Err(msg) => return StoreValue::Error(arc(&msg)),
                        }
                    }
                    StoreValue::set(out)
                }
                _ => StoreValue::Error(arc("Set.union requires a Set argument")),
            },
            "intersect" => match args.first() {
                Some(StoreValue::Set(other)) => {
                    let out = items.intersection(other).cloned().collect();
                    StoreValue::set(out)
                }
                Some(StoreValue::List(other)) => {
                    let mut other_set = BTreeSet::new();
                    for item in other.iter() {
                        match MapKey::from_store_value(item) {
                            Ok(k) => {
                                other_set.insert(k);
                            }
                            Err(msg) => return StoreValue::Error(arc(&msg)),
                        }
                    }
                    let out = items.intersection(&other_set).cloned().collect();
                    StoreValue::set(out)
                }
                _ => StoreValue::Error(arc("Set.intersect requires a Set argument")),
            },
            "diff" => match args.first() {
                Some(StoreValue::Set(other)) => {
                    let out = items.difference(other).cloned().collect();
                    StoreValue::set(out)
                }
                Some(StoreValue::List(other)) => {
                    let mut other_set = BTreeSet::new();
                    for item in other.iter() {
                        match MapKey::from_store_value(item) {
                            Ok(k) => {
                                other_set.insert(k);
                            }
                            Err(msg) => return StoreValue::Error(arc(&msg)),
                        }
                    }
                    let out = items.difference(&other_set).cloned().collect();
                    StoreValue::set(out)
                }
                _ => StoreValue::Error(arc("Set.diff requires a Set argument")),
            },
            "len" => int_len(items.len()),
            "is_empty" => StoreValue::Bool(items.is_empty()),
            "to_list" => StoreValue::list(items.iter().map(MapKey::to_store_value).collect()),
            _ => StoreValue::Error(arc(&format!("Set has no method '{method}'"))),
        },
        StoreValue::List(items) => match method {
            "get" => match args.first().and_then(StoreValue::as_i64) {
                Some(idx) if idx >= 0 => items
                    .get(idx as usize)
                    .cloned()
                    .unwrap_or(StoreValue::None),
                Some(_) => StoreValue::None,
                None => StoreValue::Error(arc("List.get requires an Int index")),
            },
            "first" => items.first().cloned().unwrap_or(StoreValue::None),
            "last" => items.last().cloned().unwrap_or(StoreValue::None),
            "push" => {
                let Some(val) = args.first() else {
                    return StoreValue::Error(arc("List.push requires 1 argument"));
                };
                let mut next = Vec::with_capacity(items.len() + 1);
                next.extend(items.iter().cloned());
                next.push(val.clone());
                StoreValue::list(next)
            }
            "set" => {
                let Some(idx) = args.first().and_then(StoreValue::as_i64) else {
                    return StoreValue::Error(arc("List.set requires an Int index"));
                };
                let Some(val) = args.get(1) else {
                    return StoreValue::Error(arc("List.set requires a value"));
                };
                if idx < 0 || (idx as usize) >= items.len() {
                    return StoreValue::Error(arc(&format!(
                        "List.set index {idx} out of bounds (len {})",
                        items.len()
                    )));
                }
                let mut next = items.to_vec();
                next[idx as usize] = val.clone();
                StoreValue::list(next)
            }
            "len" => int_len(items.len()),
            "is_empty" => StoreValue::Bool(items.is_empty()),
            _ => StoreValue::Error(arc(&format!("List has no method '{method}'"))),
        },
        StoreValue::Record(record) => {
            // JSON object boundary compatibility: coerce string-keyed record into a Map when called with Map methods.
            let mut entries = BTreeMap::new();
            for (k, v) in &record.fields {
                entries.insert(MapKey::String(Arc::clone(k)), v.clone());
            }
            eval_store_method(StoreValue::map(entries), method, args)
        }
        other => StoreValue::Error(arc(&format!(
            "cannot call '.{method}(...)' on {}",
            expr_type_name(&other)
        ))),
    }
}

fn truthy(value: &StoreValue) -> bool {
    !matches!(value, StoreValue::None | StoreValue::Bool(false))
}

fn binary(op: &str, left: &StoreValue, right: &StoreValue) -> StoreValue {
    match op {
        "==" => StoreValue::Bool(values_equal(left, right)),
        "!=" => StoreValue::Bool(!values_equal(left, right)),
        "<" => relate(op, left, right, Ordering::is_lt),
        "<=" => relate(op, left, right, Ordering::is_le),
        ">" => relate(op, left, right, Ordering::is_gt),
        ">=" => relate(op, left, right, Ordering::is_ge),
        "+" => match (left, right) {
            (StoreValue::String(a), StoreValue::String(b)) => {
                let text = format!("{}{}", a.as_ref(), b.as_ref());
                StoreValue::String(arc(&text))
            }
            _ => arithmetic(op, left, right, i64::checked_add, |a, b| a + b),
        },
        "-" => arithmetic(op, left, right, i64::checked_sub, |a, b| a - b),
        "*" => arithmetic(op, left, right, i64::checked_mul, |a, b| a * b),
        "/" | "%" if left.is_number() && right.as_f64() == Some(0.0) => {
            error(format!("division by zero in '{op}'"))
        }
        "/" => arithmetic(op, left, right, i64::checked_div, |a, b| a / b),
        "%" => arithmetic(op, left, right, i64::checked_rem, |a, b| a % b),
        _ => error(format!("unknown expression operator '{op}'")),
    }
}

fn relate(
    op: &str,
    left: &StoreValue,
    right: &StoreValue,
    accept: fn(Ordering) -> bool,
) -> StoreValue {
    match cmp_order(left, right) {
        Some(ordering) => StoreValue::Bool(accept(ordering)),
        None => mismatch(op, left, right),
    }
}

fn arithmetic(
    op: &str,
    left: &StoreValue,
    right: &StoreValue,
    int_op: impl Fn(i64, i64) -> Option<i64>,
    float_op: impl Fn(f64, f64) -> f64,
) -> StoreValue {
    if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
        return match int_op(a, b) {
            Some(result) => StoreValue::Int(result),
            None => error(format!("integer overflow in '{op}'")),
        };
    }
    if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
        return float_value(float_op(a, b));
    }
    mismatch(op, left, right)
}

fn negate(value: &StoreValue) -> StoreValue {
    if let Some(int) = value.as_i64() {
        return int
            .checked_neg()
            .map(StoreValue::Int)
            .unwrap_or_else(|| error("integer overflow in '-'".to_string()));
    }
    match value.as_f64() {
        Some(float) => float_value(-float),
        None => error(format!("cannot apply '-' to {}", expr_type_name(value))),
    }
}

fn float_value(value: f64) -> StoreValue {
    if value.is_finite() {
        StoreValue::Float(value)
    } else {
        error(format!("non-finite result {value}"))
    }
}

fn mismatch(op: &str, left: &StoreValue, right: &StoreValue) -> StoreValue {
    error(format!(
        "cannot apply '{op}' to {} and {}",
        expr_type_name(left),
        expr_type_name(right)
    ))
}

fn error(message: String) -> StoreValue {
    StoreValue::Error(arc(&message))
}

fn values_equal(left: &StoreValue, right: &StoreValue) -> bool {
    if left.is_number() && right.is_number() {
        return cmp_order(left, right) == Some(Ordering::Equal);
    }
    left == right
}

/// Number order matches the JSON evaluator (`1 < 1.5`, and `1 == 1.0`).
/// String order is lexicographic.
fn cmp_order(left: &StoreValue, right: &StoreValue) -> Option<Ordering> {
    if left.is_number() && right.is_number() {
        if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
            return Some(a.cmp(&b));
        }
        return left.as_f64()?.partial_cmp(&right.as_f64()?);
    }
    match (left, right) {
        (StoreValue::String(a), StoreValue::String(b)) => Some(a.as_ref().cmp(b.as_ref())),
        (StoreValue::Char(a), StoreValue::Char(b)) => Some(a.cmp(b)),
        (StoreValue::Tuple(a), StoreValue::Tuple(b)) => {
            for (ai, bi) in a.iter().zip(b.iter()) {
                match cmp_order(ai, bi)? {
                    Ordering::Equal => continue,
                    non_eq => return Some(non_eq),
                }
            }
            Some(a.len().cmp(&b.len()))
        }
        _ => None,
    }
}
