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
use std::collections::BTreeMap;
use std::sync::Arc;

use grapheme_artifact::expr::{EXPR_ERROR_KEY, expr_parts};
use serde_json::{Map, Number, Value as JsonValue};

use crate::eval_tree::{Interned, PropValue, StringInterner, classify_value};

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
    pub(crate) fn to_json(&self, intern: &StringInterner) -> Map<String, JsonValue> {
        let mut out = Map::new();
        for (name, value) in self.map.iter() {
            out.insert(name.clone(), value.to_json(intern));
        }
        out
    }

    pub(crate) fn from_json(map: &Map<String, JsonValue>, intern: &mut StringInterner) -> Self {
        let mut fields = BTreeMap::new();
        for (name, value) in map {
            fields.insert(name.clone(), StoreValue::from_json(value, intern));
        }
        Self {
            map: Arc::new(fields),
        }
    }

    /// The lane as one record, sharing each field value.
    pub(crate) fn to_record(&self, intern: &mut StringInterner) -> StoreValue {
        let mut fields = Vec::with_capacity(self.map.len());
        for (name, value) in self.map.iter() {
            fields.push((intern.intern(name), value.clone()));
        }
        StoreValue::record(fields)
    }

    /// `path` against this object, including a final `count`.
    pub(crate) fn select(&self, intern: &StringInterner, path: &str) -> Option<StoreValue> {
        let (first, rest) = split_once(path)?;
        let value = self.map.get(first)?;
        match rest {
            None => Some(value.clone()),
            Some(rest) => value.select(intern, rest),
        }
    }
}

/// One store or expression value.
///
/// Strings are indexes into the session [`StringInterner`]. Lists and records
/// are shared: [`Clone`] bumps a refcount.
#[derive(Debug, Clone)]
pub(crate) enum StoreValue {
    Null,
    Bool(bool),
    Int(i64),
    /// JSON integer that does not fit in `i64`.
    UInt(u64),
    Float(f64),
    String(Interned),
    List(Arc<[StoreValue]>),
    Record(Arc<StoreRecord>),
    /// `{"$expr_error": message}`.
    Error(Interned),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoreRecord {
    pub(crate) fields: Vec<(Interned, StoreValue)>,
}

impl PartialEq for StoreValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::UInt(a), Self::UInt(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::List(a), Self::List(b)) => a.as_ref() == b.as_ref(),
            (Self::Record(a), Self::Record(b)) => a.fields == b.fields,
            (Self::Error(a), Self::Error(b)) => a == b,
            _ => false,
        }
    }
}

impl StoreValue {
    pub(crate) fn record(fields: Vec<(Interned, StoreValue)>) -> Self {
        Self::Record(Arc::new(StoreRecord { fields }))
    }

    pub(crate) fn list(items: Vec<StoreValue>) -> Self {
        Self::List(Arc::from(items))
    }

    /// Same bits as `serde_json` equality, with a pointer check so an unchanged
    /// row list compares in constant time.
    pub(crate) fn json_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::List(a), Self::List(b)) if Arc::ptr_eq(a, b) => true,
            (Self::Record(a), Self::Record(b)) if Arc::ptr_eq(a, b) => true,
            _ => self == other,
        }
    }

    pub(crate) fn from_json(value: &JsonValue, intern: &mut StringInterner) -> Self {
        match value {
            JsonValue::Null => Self::Null,
            JsonValue::Bool(value) => Self::Bool(*value),
            JsonValue::Number(number) => from_number(number),
            JsonValue::String(text) => Self::String(intern.intern(text)),
            JsonValue::Array(items) => Self::list(
                items
                    .iter()
                    .map(|item| Self::from_json(item, intern))
                    .collect(),
            ),
            JsonValue::Object(map) => {
                let mut fields = Vec::with_capacity(map.len());
                for (name, value) in map {
                    fields.push((intern.intern(name), Self::from_json(value, intern)));
                }
                Self::record(fields)
            }
        }
    }

    pub(crate) fn to_json(&self, intern: &StringInterner) -> JsonValue {
        match self {
            Self::Null => JsonValue::Null,
            Self::Bool(value) => JsonValue::from(*value),
            Self::Int(value) => JsonValue::from(*value),
            Self::UInt(value) => JsonValue::from(*value),
            Self::Float(value) => JsonValue::from(*value),
            Self::String(id) => JsonValue::from(intern.resolve(*id)),
            Self::List(items) => {
                JsonValue::Array(items.iter().map(|item| item.to_json(intern)).collect())
            }
            Self::Record(record) => {
                let mut map = Map::new();
                for (name, value) in &record.fields {
                    map.insert(intern.resolve(*name).to_string(), value.to_json(intern));
                }
                JsonValue::Object(map)
            }
            Self::Error(message) => {
                let mut map = Map::new();
                map.insert(
                    EXPR_ERROR_KEY.to_string(),
                    JsonValue::from(intern.resolve(*message)),
                );
                JsonValue::Object(map)
            }
        }
    }

    /// View-prop form. Scalars reuse interned strings. Records go through the
    /// same style and colour classification as a JSON prop, so `ir` stays
    /// byte-identical. Row text and ids never hit that path.
    pub(crate) fn to_prop(&self, intern: &mut StringInterner) -> PropValue {
        match self {
            Self::Null => PropValue::Unit,
            Self::Bool(value) => PropValue::Bool(*value),
            Self::Int(value) => PropValue::Int(*value),
            Self::UInt(value) => match i64::try_from(*value) {
                Ok(int) => PropValue::Int(int),
                Err(_) => PropValue::Float(*value as f64),
            },
            Self::Float(value) => PropValue::Float(*value),
            Self::String(id) => PropValue::String(*id),
            Self::List(items) => {
                PropValue::List(items.iter().map(|item| item.to_prop(intern)).collect())
            }
            Self::Error(message) => PropValue::Enum(intern.intern(EXPR_ERROR_KEY), *message),
            Self::Record(_) => classify_value(&self.to_json(intern), intern),
        }
    }

    pub(crate) fn as_list(&self) -> Option<&[StoreValue]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }

    pub(crate) fn as_str<'a>(&self, intern: &'a StringInterner) -> Option<&'a str> {
        match self {
            Self::String(id) => Some(intern.resolve(*id)),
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
    pub(crate) fn display(&self, intern: &StringInterner) -> String {
        match self {
            Self::String(id) => intern.resolve(*id).to_string(),
            other => other.to_json(intern).to_string(),
        }
    }

    /// Text used as a `for` row key. Matches `serde_json` number spelling.
    pub(crate) fn row_key(&self, intern: &StringInterner) -> Result<String, String> {
        let raw = match self {
            Self::String(id) => {
                let text = intern.resolve(*id);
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

    pub(crate) fn first_error<'a>(&'a self, intern: &'a StringInterner) -> Option<&'a str> {
        match self {
            Self::Error(message) => Some(intern.resolve(*message)),
            Self::List(items) => items.iter().find_map(|item| item.first_error(intern)),
            Self::Record(record) => {
                if record.fields.len() == 1 {
                    let (name, value) = &record.fields[0];
                    if intern.resolve(*name) == EXPR_ERROR_KEY
                        && let Some(message) = value.as_str(intern)
                    {
                        return Some(message);
                    }
                }
                record
                    .fields
                    .iter()
                    .find_map(|(_, value)| value.first_error(intern))
            }
            _ => None,
        }
    }

    fn get_member<'a>(&'a self, intern: &StringInterner, name: &str) -> Option<&'a StoreValue> {
        let Self::Record(record) = self else {
            return None;
        };
        let id = intern.lookup(name)?;
        record
            .fields
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, value)| value)
    }

    /// Dotted path. A final `count` that is not a field is the length of a
    /// list or string. The result shares list and record storage.
    pub(crate) fn select(&self, intern: &StringInterner, path: &str) -> Option<Self> {
        let mut current = self;
        let mut segments = path.split('.').peekable();
        while let Some(segment) = segments.next() {
            if segment.is_empty() {
                return None;
            }
            if let Some(next) = current.get_member(intern, segment) {
                current = next;
                continue;
            }
            if segment == "count" && segments.peek().is_none() {
                return current.count(intern);
            }
            return None;
        }
        Some(current.clone())
    }

    /// Borrow `path` when every segment is a real field. `count` is computed,
    /// so it is not borrowed.
    pub(crate) fn walk<'a>(&'a self, intern: &StringInterner, path: &str) -> Option<&'a Self> {
        let mut current = self;
        for segment in path.split('.') {
            if segment.is_empty() {
                return None;
            }
            current = current.get_member(intern, segment)?;
        }
        Some(current)
    }

    fn count(&self, intern: &StringInterner) -> Option<Self> {
        match self {
            Self::List(items) => Some(int_len(items.len())),
            Self::String(id) => Some(int_len(intern.resolve(*id).chars().count())),
            _ => None,
        }
    }
}

fn from_number(number: &Number) -> StoreValue {
    if let Some(int) = number.as_i64() {
        StoreValue::Int(int)
    } else if let Some(uint) = number.as_u64() {
        StoreValue::UInt(uint)
    } else if let Some(float) = number.as_f64() {
        StoreValue::Float(float)
    } else {
        StoreValue::Null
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
        StoreValue::Null => "null",
        StoreValue::Bool(_) => "Bool",
        StoreValue::Int(_) | StoreValue::UInt(_) | StoreValue::Float(_) => "Number",
        StoreValue::String(_) => "String",
        StoreValue::List(_) => "List",
        StoreValue::Record(_) | StoreValue::Error(_) => "Object",
    }
}

fn expr_type_name(value: &StoreValue) -> &'static str {
    match value {
        StoreValue::Null => "Null",
        StoreValue::Bool(_) => "Bool",
        StoreValue::Float(_) => "Float",
        StoreValue::Int(_) | StoreValue::UInt(_) => "Int",
        StoreValue::String(_) => "String",
        StoreValue::List(_) => "List",
        StoreValue::Record(_) | StoreValue::Error(_) => "Object",
    }
}

fn is_error(value: &StoreValue) -> bool {
    matches!(value, StoreValue::Error(_))
}

/// Evaluates a view or store-default expression (`$var`, `$symbol`, `$expr`).
///
/// `lookup` resolves a path with any `state.` prefix already removed. A missing
/// path is null. The interner is passed into `lookup` so a path read does not
/// need its own mutable borrow.
pub(crate) fn eval_view(
    value: &JsonValue,
    lookup: &mut dyn FnMut(&str, &StringInterner) -> StoreValue,
    intern: &mut StringInterner,
) -> StoreValue {
    match value {
        JsonValue::Object(map) => {
            if map.len() == 1 {
                if let Some(path) = map.get("$var").and_then(JsonValue::as_str) {
                    let path = path.strip_prefix("state.").unwrap_or(path);
                    return lookup(path, intern);
                }
                if let Some(symbol) = map.get("$symbol").and_then(JsonValue::as_str) {
                    return StoreValue::String(intern.intern(symbol));
                }
            }
            if let Some((op, args)) = expr_parts(map) {
                return evaluate(op, args, intern, |arg, intern| {
                    eval_view(arg, lookup, intern)
                });
            }
            let mut fields = Vec::with_capacity(map.len());
            for (name, child) in map {
                fields.push((intern.intern(name), eval_view(child, lookup, intern)));
            }
            StoreValue::record(fields)
        }
        JsonValue::Array(items) => StoreValue::list(
            items
                .iter()
                .map(|item| eval_view(item, lookup, intern))
                .collect(),
        ),
        JsonValue::String(text) => StoreValue::String(intern.intern(text)),
        other => StoreValue::from_json(other, intern),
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

pub(crate) fn resolve_template(
    value: &JsonValue,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
) -> StoreValue {
    match value {
        JsonValue::Object(map) => {
            if map.len() == 1
                && let Some(reference) = map.get("$var").and_then(JsonValue::as_str)
            {
                return resolve_reference(reference, scope, intern);
            }
            if let Some((op, args)) = expr_parts(map) {
                return evaluate(op, args, intern, |arg, intern| {
                    resolve_template(arg, scope, intern)
                });
            }
            let mut fields = Vec::with_capacity(map.len());
            for (name, child) in map {
                fields.push((intern.intern(name), resolve_template(child, scope, intern)));
            }
            StoreValue::record(fields)
        }
        JsonValue::Array(items) => StoreValue::list(
            items
                .iter()
                .map(|item| resolve_template(item, scope, intern))
                .collect(),
        ),
        JsonValue::String(text) => resolve_string_template(text, scope, intern),
        other => StoreValue::from_json(other, intern),
    }
}

fn resolve_reference(
    reference: &str,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
) -> StoreValue {
    if let Some(value) = resolve_local(reference, scope, intern) {
        return value;
    }
    if reference == "state" {
        // `to_record` interns field names. The caller passes a mutable interner.
        // Rebuild from the map without a second intern pass when names are known.
        return record_of_fields(scope.state, intern);
    }
    if reference == "current" {
        return scope.current.clone();
    }
    if let Some(path) = reference.strip_prefix("state.") {
        return scope.state.select(intern, path).unwrap_or(StoreValue::Null);
    }
    if let Some(path) = reference.strip_prefix("current.") {
        return scope
            .current
            .select(intern, path)
            .unwrap_or(StoreValue::Null);
    }
    if reference == "item"
        || reference == "loop"
        || reference.starts_with("item.")
        || reference.starts_with("loop.")
    {
        return StoreValue::Null;
    }
    StoreValue::String(intern.intern(&format!("${reference}")))
}

fn record_of_fields(fields: &StoreFields, intern: &mut StringInterner) -> StoreValue {
    fields.to_record(intern)
}

fn resolve_local(
    reference: &str,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
) -> Option<StoreValue> {
    if reference == "args" {
        return Some(locals_record(scope, intern));
    }
    if let Some(path) = reference.strip_prefix("args.") {
        return locals_record(scope, intern).select(intern, path);
    }
    if let Some(value) = scope.locals.get(reference) {
        return Some(value.clone());
    }
    if let Some((name, path)) = reference.split_once('.')
        && let Some(value) = scope.locals.get(name)
    {
        return Some(value.select(intern, path).unwrap_or(StoreValue::Null));
    }
    None
}

fn locals_record(scope: &TemplateScope<'_>, intern: &mut StringInterner) -> StoreValue {
    let mut fields = Vec::with_capacity(scope.locals.len());
    for (name, value) in scope.locals {
        fields.push((intern.intern(name), value.clone()));
    }
    StoreValue::record(fields)
}

fn resolve_string_template(
    template: &str,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
) -> StoreValue {
    if let Some(reference) = template.strip_prefix('$')
        && reference
            .chars()
            .all(|ch| is_selector_char(ch) || ch == '.')
        && let Some(value) = resolve_local(reference, scope, intern)
    {
        return value;
    }
    if template == "$state" {
        return record_of_fields(scope.state, intern);
    }
    if template == "$current" {
        return scope.current.clone();
    }
    if let Some(path) = template.strip_prefix("$state.")
        && path.chars().all(is_selector_char)
    {
        return scope.state.select(intern, path).unwrap_or(StoreValue::Null);
    }
    if let Some(path) = template.strip_prefix("$current.")
        && path.chars().all(is_selector_char)
    {
        return scope
            .current
            .select(intern, path)
            .unwrap_or(StoreValue::Null);
    }
    if template == "$item" || template == "$loop" {
        return StoreValue::Null;
    }
    if (template.starts_with("$item.") || template.starts_with("$loop."))
        && template.chars().skip(1).all(is_selector_char)
    {
        return StoreValue::Null;
    }

    if !template.contains('$') {
        return StoreValue::String(intern.intern(template));
    }

    let mut out = String::new();
    let bytes = template.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'{'
            && index + 1 < bytes.len()
            && bytes[index + 1] == b'$'
            && let Some((end, text)) = braced_at(template, index + 1, scope, intern)
        {
            out.push_str(&text);
            index = end;
            continue;
        }
        if bytes[index] == b'$'
            && let Some((end, text)) = bare_at(template, index, scope, intern)
        {
            out.push_str(&text);
            index = end;
            continue;
        }
        out.push(bytes[index] as char);
        index += 1;
    }
    StoreValue::String(intern.intern(&out))
}

fn braced_at(
    template: &str,
    dollar: usize,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
) -> Option<(usize, String)> {
    let (end, value) = dollar_expr_at(template, dollar, scope, intern)?;
    if end < template.len() && template.as_bytes()[end] == b'}' {
        Some((end + 1, value.display(intern)))
    } else {
        None
    }
}

fn bare_at(
    template: &str,
    dollar: usize,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
) -> Option<(usize, String)> {
    let (end, value) = dollar_expr_at(template, dollar, scope, intern)?;
    Some((end, value.display(intern)))
}

fn dollar_expr_at(
    template: &str,
    dollar: usize,
    scope: &TemplateScope<'_>,
    intern: &mut StringInterner,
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
                "$state" => scope.state.select(intern, path).unwrap_or(StoreValue::Null),
                "$current" => scope
                    .current
                    .select(intern, path)
                    .unwrap_or(StoreValue::Null),
                "$args" => resolve_local(&format!("args.{path}"), scope, intern)
                    .unwrap_or(StoreValue::Null),
                _ => StoreValue::Null,
            };
            return Some((index, value));
        }
        let value = match prefix {
            "$state" => record_of_fields(scope.state, intern),
            "$current" => scope.current.clone(),
            "$args" => resolve_local("args", scope, intern).unwrap_or(StoreValue::Null),
            _ => StoreValue::Null,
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
    let value = resolve_local(reference, scope, intern)?;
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
    intern: &mut StringInterner,
    mut resolve: impl FnMut(&JsonValue, &mut StringInterner) -> StoreValue,
) -> StoreValue {
    let mut arg = |index: usize, intern: &mut StringInterner| {
        args.get(index)
            .map(|arg| resolve(arg, intern))
            .unwrap_or(StoreValue::Null)
    };
    macro_rules! operand {
        ($index:expr) => {{
            let value = arg($index, intern);
            if is_error(&value) {
                return value;
            }
            value
        }};
    }
    match op {
        "if" => {
            if truthy(&operand!(0)) {
                arg(1, intern)
            } else {
                arg(2, intern)
            }
        }
        "&&" => StoreValue::Bool(truthy(&operand!(0)) && truthy(&operand!(1))),
        "||" => StoreValue::Bool(truthy(&operand!(0)) || truthy(&operand!(1))),
        "!" => StoreValue::Bool(!truthy(&operand!(0))),
        "neg" => negate(&operand!(0), intern),
        _ => {
            let left = operand!(0);
            let right = operand!(1);
            binary(op, &left, &right, intern)
        }
    }
}

fn truthy(value: &StoreValue) -> bool {
    !matches!(value, StoreValue::Null | StoreValue::Bool(false))
}

fn binary(
    op: &str,
    left: &StoreValue,
    right: &StoreValue,
    intern: &mut StringInterner,
) -> StoreValue {
    match op {
        "==" => StoreValue::Bool(values_equal(left, right, intern)),
        "!=" => StoreValue::Bool(!values_equal(left, right, intern)),
        "<" => relate(op, left, right, intern, Ordering::is_lt),
        "<=" => relate(op, left, right, intern, Ordering::is_le),
        ">" => relate(op, left, right, intern, Ordering::is_gt),
        ">=" => relate(op, left, right, intern, Ordering::is_ge),
        "+" => match (left, right) {
            (StoreValue::String(a), StoreValue::String(b)) => {
                let text = format!("{}{}", intern.resolve(*a), intern.resolve(*b));
                StoreValue::String(intern.intern(&text))
            }
            _ => arithmetic(op, left, right, i64::checked_add, |a, b| a + b, intern),
        },
        "-" => arithmetic(op, left, right, i64::checked_sub, |a, b| a - b, intern),
        "*" => arithmetic(op, left, right, i64::checked_mul, |a, b| a * b, intern),
        "/" | "%" if left.is_number() && right.as_f64() == Some(0.0) => {
            error(intern, format!("division by zero in '{op}'"))
        }
        "/" => arithmetic(op, left, right, i64::checked_div, |a, b| a / b, intern),
        "%" => arithmetic(op, left, right, i64::checked_rem, |a, b| a % b, intern),
        _ => error(intern, format!("unknown expression operator '{op}'")),
    }
}

fn relate(
    op: &str,
    left: &StoreValue,
    right: &StoreValue,
    intern: &mut StringInterner,
    accept: fn(Ordering) -> bool,
) -> StoreValue {
    match cmp_order(left, right, intern) {
        Some(ordering) => StoreValue::Bool(accept(ordering)),
        None => mismatch(op, left, right, intern),
    }
}

fn arithmetic(
    op: &str,
    left: &StoreValue,
    right: &StoreValue,
    int_op: impl Fn(i64, i64) -> Option<i64>,
    float_op: impl Fn(f64, f64) -> f64,
    intern: &mut StringInterner,
) -> StoreValue {
    if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
        return match int_op(a, b) {
            Some(result) => StoreValue::Int(result),
            None => error(intern, format!("integer overflow in '{op}'")),
        };
    }
    if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
        return float_value(float_op(a, b), intern);
    }
    mismatch(op, left, right, intern)
}

fn negate(value: &StoreValue, intern: &mut StringInterner) -> StoreValue {
    if let Some(int) = value.as_i64() {
        return int
            .checked_neg()
            .map(StoreValue::Int)
            .unwrap_or_else(|| error(intern, "integer overflow in '-'".to_string()));
    }
    match value.as_f64() {
        Some(float) => float_value(-float, intern),
        None => error(
            intern,
            format!("cannot apply '-' to {}", expr_type_name(value)),
        ),
    }
}

fn float_value(value: f64, intern: &mut StringInterner) -> StoreValue {
    if value.is_finite() {
        StoreValue::Float(value)
    } else {
        error(intern, format!("non-finite result {value}"))
    }
}

fn mismatch(
    op: &str,
    left: &StoreValue,
    right: &StoreValue,
    intern: &mut StringInterner,
) -> StoreValue {
    error(
        intern,
        format!(
            "cannot apply '{op}' to {} and {}",
            expr_type_name(left),
            expr_type_name(right)
        ),
    )
}

fn error(intern: &mut StringInterner, message: String) -> StoreValue {
    StoreValue::Error(intern.intern(&message))
}

fn values_equal(left: &StoreValue, right: &StoreValue, intern: &StringInterner) -> bool {
    if left.is_number() && right.is_number() {
        return cmp_order(left, right, intern) == Some(Ordering::Equal);
    }
    left == right
}

/// Number order matches the JSON evaluator (`1 < 1.5`, and `1 == 1.0`).
/// String order is lexicographic on the interned text.
fn cmp_order(left: &StoreValue, right: &StoreValue, intern: &StringInterner) -> Option<Ordering> {
    if left.is_number() && right.is_number() {
        if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
            return Some(a.cmp(&b));
        }
        return left.as_f64()?.partial_cmp(&right.as_f64()?);
    }
    match (left, right) {
        (StoreValue::String(a), StoreValue::String(b)) => {
            Some(intern.resolve(*a).cmp(intern.resolve(*b)))
        }
        _ => None,
    }
}
