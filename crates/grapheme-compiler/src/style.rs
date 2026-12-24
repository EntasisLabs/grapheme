//! `style { … }` on a view element (RFC-0007 C.5).
//!
//! Style is renderer-free data. A property's expected type decides what a bare
//! identifier means: `fill` is a size in `width`, and a theme role in `fill`.
//! The compiler records the choice (`"fill"`, `{ "$role": "bg" }`) and does
//! not know how a renderer paints it.
//!
//! Properties: `width`, `height` (`fill`, `hug`, or a length; `full` is
//! `fill`), `min`, `max` (`{ width, height }` lengths), `padding` (a length, or
//! `{ x, y, top, right, bottom, left }`), `gap`, `align` (`start`, `center`,
//! `end`, `stretch`), `justify` (`start`, `center`, `end`, `space_between`,
//! `space_around`, `space_evenly`), `fill` and `color` (a theme role or
//! `#rgb` / `#rrggbb` / `#rrggbbaa`), `size` (font size in px) and `weight`
//! (`regular`, `medium`, `semibold`, `bold`, or an integer from 100 to 900).
//!
//! Adopted 2026-12-17: `font` (string), `line_height` (float ratio or int px),
//! `letter_spacing` (em), `transform` (`uppercase`, `lowercase`, `capitalize`,
//! `none`), `radius` (int px), `border` (`{ width, color }`), `decoration`
//! (`none`, `underline`), `whitespace` (`normal`, `pre`, `pre_wrap`, `nowrap`),
//! `opacity` (float 0 through 1), `margin` (same shape as padding, plus
//! `x: auto`), `position` (`static`, `sticky`), `top` (a length), `wrap` (bool),
//! `visible` (bool), `columns` (list of fr shares) and `direction` (`row`,
//! `column`). `below(px) { … }` nests those keys under a max-width breakpoint.
//! `visible` is data: `true` or `false`, overridable at a breakpoint.
//!
//! A length is a bare number (px), `Npx`, or `N` plus `rem`, `em`, `vw`, `vh`,
//! or `ch`. `clamp(a, b, c)`, `min(a, b, …)` and `max(a, b, …)` combine
//! lengths. Bare numbers and `Npx` lower to a JSON number. Any other length
//! lowers to `{ "$length": … }`. `+` and `-` combine lengths (`2.6vw + 0.6rem`)
//! and lower to `{ "$length": { "op": "add"|"sub", "args" } }`. A bare
//! `4 + 4` stays a number expression.
//!
//! Theme roles: `bg`, `text`, `text_secondary`, `accent`, `separator`,
//! `selection`, `transparent`, `control_off`, `hover`, `press`, `pressed`,
//! `disabled`. Interaction states `hover`, `pressed`, `focused` and `disabled`
//! are nested blocks, not properties. A `{ "$theme", "$key" }` value is a theme
//! token; its `$light` sample is checked and then removed.

use serde_json::{Map, Value as JsonValue};

use crate::ast::{
    LengthExpr, LengthNum, LengthUnit, Value, ValueExpr, ViewStyle, ViewStyleBelow, ViewStyleItem,
    ViewStyleState,
};
use crate::error::GraphemeError;

/// A style failure. [`StyleError::Value`] is already a view error from
/// lowering an expression. [`StyleError::Style`] is a style message the
/// caller prefixes with the element.
pub(crate) enum StyleError {
    Style(String),
    Value(GraphemeError),
}

#[derive(Clone, Copy)]
enum Slot {
    Size,
    Length,
    Padding,
    Margin,
    Edges,
    Align,
    Justify,
    Color,
    Weight,
    Font,
    LineHeight,
    LetterSpacing,
    Transform,
    Radius,
    Border,
    Decoration,
    Whitespace,
    Opacity,
    Position,
    Top,
    Wrap,
    Visible,
    Columns,
    Direction,
    /// One share in `columns: [fr…]`. Not a property name.
    Fr,
}

const PROPERTIES: &[&str] = &[
    "width",
    "height",
    "min",
    "max",
    "padding",
    "gap",
    "align",
    "justify",
    "fill",
    "color",
    "size",
    "weight",
    "font",
    "line_height",
    "letter_spacing",
    "transform",
    "radius",
    "border",
    "decoration",
    "whitespace",
    "opacity",
    "margin",
    "position",
    "top",
    "wrap",
    "visible",
    "columns",
    "direction",
];

const ROLES: &[&str] = &[
    "bg",
    "text",
    "text_secondary",
    "accent",
    "separator",
    "selection",
    "transparent",
    "control_off",
    "hover",
    "press",
    "pressed",
    "disabled",
];

const ALIGN: &[&str] = &["start", "center", "end", "stretch"];
const JUSTIFY: &[&str] = &[
    "start",
    "center",
    "end",
    "space_between",
    "space_around",
    "space_evenly",
];
const WEIGHTS: &[&str] = &["regular", "medium", "semibold", "bold"];
const TRANSFORMS: &[&str] = &["uppercase", "lowercase", "capitalize", "none"];
const DECORATIONS: &[&str] = &["none", "underline"];
const WHITESPACE_VALUES: &[&str] = &["normal", "pre", "pre_wrap", "nowrap"];
const POSITIONS: &[&str] = &["static", "sticky"];
const DIRECTIONS: &[&str] = &["row", "column"];

pub(crate) fn lower_style_block(
    style: &ViewStyle,
    mut lower_value: impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    mut static_type: impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    let mut out = Map::new();
    let mut seen_props = Vec::new();
    let mut seen_states = Vec::new();
    let mut seen_below = Vec::new();
    for item in &style.items {
        match item {
            ViewStyleItem::Prop(name, value) => {
                insert_prop(
                    &mut out,
                    &mut seen_props,
                    name,
                    value,
                    false,
                    &mut lower_value,
                    &mut static_type,
                )?;
            }
            ViewStyleItem::State(state) => {
                insert_state(
                    &mut out,
                    &mut seen_states,
                    state,
                    &mut lower_value,
                    &mut static_type,
                )?;
            }
            ViewStyleItem::Below(below) => {
                insert_below(
                    &mut out,
                    &mut seen_below,
                    below,
                    &mut lower_value,
                    &mut static_type,
                )?;
            }
        }
    }
    Ok(JsonValue::Object(out))
}

/// Inline style keys replace the same keys from a named style. Interaction
/// states and `below` blocks merge: an inline key inside the same state or
/// the same breakpoint wins, and the other keys stay.
pub(crate) fn merge_style(base: &mut Map<String, JsonValue>, over: Map<String, JsonValue>) {
    for (key, value) in over {
        if key == "below" {
            let merged = merge_below(base.get("below"), &value);
            base.insert(key, merged);
            continue;
        }
        if is_state(&key)
            && let (Some(JsonValue::Object(left)), JsonValue::Object(right)) =
                (base.get(&key).cloned(), &value)
        {
            let mut left = left.clone();
            merge_style(&mut left, right.clone());
            base.insert(key, JsonValue::Object(left));
            continue;
        }
        base.insert(key, value);
    }
}

fn merge_below(base: Option<&JsonValue>, over: &JsonValue) -> JsonValue {
    let mut items = base
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    for extra in over.as_array().into_iter().flatten() {
        let Some(px) = extra.get("px").and_then(JsonValue::as_i64) else {
            items.push(extra.clone());
            continue;
        };
        if let Some(existing) = items
            .iter_mut()
            .find(|item| item.get("px").and_then(JsonValue::as_i64) == Some(px))
        {
            if let (Some(left), Some(right)) = (existing.as_object().cloned(), extra.as_object()) {
                let mut left = left;
                merge_style(&mut left, right.clone());
                *existing = JsonValue::Object(left);
            }
        } else {
            items.push(extra.clone());
        }
    }
    JsonValue::Array(items)
}

fn insert_state(
    out: &mut Map<String, JsonValue>,
    seen: &mut Vec<String>,
    state: &ViewStyleState,
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<(), StyleError> {
    if !is_state(&state.name) {
        return Err(style(format!(
            "style has no interaction state '{}'; states are hover, pressed, focused, disabled",
            state.name
        )));
    }
    if seen.iter().any(|name| name == &state.name) {
        return Err(style(format!(
            "interaction state '{}' is given more than once",
            state.name
        )));
    }
    seen.push(state.name.clone());
    let mut body = Map::new();
    let mut seen_props = Vec::new();
    for (name, value) in &state.props {
        insert_prop(
            &mut body,
            &mut seen_props,
            name,
            value,
            true,
            lower_value,
            static_type,
        )?;
    }
    if body.is_empty() {
        return Err(style(format!(
            "interaction state '{}' has no properties",
            state.name
        )));
    }
    out.insert(state.name.clone(), JsonValue::Object(body));
    Ok(())
}

fn insert_below(
    out: &mut Map<String, JsonValue>,
    seen: &mut Vec<i64>,
    below: &ViewStyleBelow,
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<(), StyleError> {
    if below.px <= 0 {
        return Err(style(format!(
            "below({}) expects a breakpoint in px greater than 0",
            below.px
        )));
    }
    if seen.contains(&below.px) {
        return Err(style(format!(
            "below({}) is given more than once",
            below.px
        )));
    }
    seen.push(below.px);
    if below.items.is_empty() {
        return Err(style(format!("below({}) has no properties", below.px)));
    }
    let mut body = Map::new();
    body.insert("px".to_string(), JsonValue::from(below.px));
    let mut seen_props = Vec::new();
    let mut seen_states = Vec::new();
    for item in &below.items {
        match item {
            ViewStyleItem::Prop(name, value) => {
                insert_prop(
                    &mut body,
                    &mut seen_props,
                    name,
                    value,
                    false,
                    lower_value,
                    static_type,
                )?;
            }
            ViewStyleItem::State(state) => {
                insert_state(&mut body, &mut seen_states, state, lower_value, static_type)?;
            }
            ViewStyleItem::Below(nested) => {
                return Err(style(format!(
                    "below({}) cannot contain below({}); name each breakpoint on the style itself",
                    below.px, nested.px
                )));
            }
        }
    }
    let entry = JsonValue::Object(body);
    match out.get_mut("below") {
        Some(JsonValue::Array(items)) => items.push(entry),
        _ => {
            out.insert("below".to_string(), JsonValue::Array(vec![entry]));
        }
    }
    Ok(())
}

fn insert_prop(
    out: &mut Map<String, JsonValue>,
    seen: &mut Vec<String>,
    name: &str,
    value: &Value,
    in_state: bool,
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<(), StyleError> {
    if in_state && is_state(name) {
        return Err(style(format!(
            "interaction state '{name}' cannot be nested; write `{name} {{ … }}` on the element's style"
        )));
    }
    let Some(slot) = slot_of(name) else {
        if is_state(name) {
            return Err(style(format!(
                "'{name}' is an interaction state; write `{name} {{ … }}`, not `{name}: …`"
            )));
        }
        return Err(style(format!(
            "style has no property '{name}'; properties are: {}",
            PROPERTIES.join(", ")
        )));
    };
    if seen.iter().any(|seen| seen == name) {
        return Err(style(format!(
            "style property '{name}' is given more than once"
        )));
    }
    seen.push(name.to_string());
    let lowered = lower_slot(name, slot, value, lower_value, static_type)?;
    out.insert(name.to_string(), lowered);
    Ok(())
}

fn slot_of(name: &str) -> Option<Slot> {
    Some(match name {
        "width" | "height" => Slot::Size,
        "gap" | "size" => Slot::Length,
        "padding" => Slot::Padding,
        "margin" => Slot::Margin,
        "min" | "max" => Slot::Edges,
        "align" => Slot::Align,
        "justify" => Slot::Justify,
        "fill" | "color" => Slot::Color,
        "weight" => Slot::Weight,
        "font" => Slot::Font,
        "line_height" => Slot::LineHeight,
        "letter_spacing" => Slot::LetterSpacing,
        "transform" => Slot::Transform,
        "radius" => Slot::Radius,
        "border" => Slot::Border,
        "decoration" => Slot::Decoration,
        "whitespace" => Slot::Whitespace,
        "opacity" => Slot::Opacity,
        "position" => Slot::Position,
        "top" => Slot::Top,
        "wrap" => Slot::Wrap,
        "visible" => Slot::Visible,
        "columns" => Slot::Columns,
        "direction" => Slot::Direction,
        _ => return None,
    })
}

fn is_builtin_word(name: &str) -> bool {
    matches!(name, "fill" | "hug" | "full" | "auto")
        || ALIGN.contains(&name)
        || JUSTIFY.contains(&name)
        || WEIGHTS.contains(&name)
        || ROLES.contains(&name)
        || TRANSFORMS.contains(&name)
        || DECORATIONS.contains(&name)
        || WHITESPACE_VALUES.contains(&name)
        || POSITIONS.contains(&name)
        || DIRECTIONS.contains(&name)
}

fn is_state(name: &str) -> bool {
    matches!(name, "hover" | "pressed" | "focused" | "disabled")
}

fn lower_slot(
    prop: &str,
    slot: Slot,
    value: &Value,
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    match value {
        Value::Symbol(name) if is_builtin_word(name) => resolve_symbol(prop, slot, name),
        Value::Symbol(name) => {
            let lowered = lower_raw(value, lower_value)?;
            if lowered
                .as_object()
                .and_then(|map| map.get("$symbol"))
                .is_some()
            {
                resolve_symbol(prop, slot, name)
            } else {
                accept_dynamic(prop, slot, &lowered, static_type)
            }
        }
        Value::Int(n) => accept_number(prop, slot, JsonValue::from(*n)),
        Value::Float(n) => accept_number(prop, slot, JsonValue::from(*n)),
        Value::Length(length) => lower_length(prop, slot, length),
        Value::Bool(flag) => accept_bool(prop, slot, *flag),
        Value::String(text) => accept_string(prop, slot, text),
        Value::List(items) => lower_list(prop, slot, items, lower_value, static_type),
        Value::Map { .. } | Value::Set { .. } => Err(StyleError::Style(format!(
            "style '{prop}' cannot use {}",
            value_kind(value)
        ))),
        Value::Object(fields) => lower_object(prop, slot, fields, lower_value, static_type),
        Value::Path(_) => accept_dynamic(prop, slot, &lower_raw(value, lower_value)?, static_type),
        Value::Expr(expr) => match expr.as_ref() {
            ValueExpr::If(cond, then_value, else_value) => lower_if(
                prop,
                slot,
                cond,
                then_value,
                else_value,
                lower_value,
                static_type,
            ),
            _ => accept_dynamic(prop, slot, &lower_raw(value, lower_value)?, static_type),
        },
        Value::Variable(_) => {
            accept_dynamic(prop, slot, &lower_raw(value, lower_value)?, static_type)
        }
        other => Err(style(format!(
            "style property '{prop}' expects {}, found {}",
            expects(slot),
            value_kind(other)
        ))),
    }
}

fn lower_if(
    prop: &str,
    slot: Slot,
    cond: &Value,
    then_value: &Value,
    else_value: &Value,
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    let cond = lower_raw(cond, lower_value)?;
    let then_value = lower_slot(prop, slot, then_value, lower_value, static_type)?;
    let else_value = lower_slot(prop, slot, else_value, lower_value, static_type)?;
    Ok(serde_json::json!({
        "$expr": { "op": "if", "args": [cond, then_value, else_value] }
    }))
}

fn lower_raw(
    value: &Value,
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
) -> Result<JsonValue, StyleError> {
    lower_value(value).map_err(StyleError::Value)
}

fn lower_object(
    prop: &str,
    slot: Slot,
    fields: &[(String, Value)],
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    match slot {
        Slot::Padding => lower_padding(prop, fields, false, lower_value, static_type),
        Slot::Margin => lower_padding(prop, fields, true, lower_value, static_type),
        Slot::Edges => lower_edges(prop, fields, lower_value, static_type),
        Slot::Border => lower_border(prop, fields, lower_value, static_type),
        _ => Err(style(format!(
            "style property '{prop}' expects {}, found an object",
            expects(slot)
        ))),
    }
}

fn lower_padding(
    prop: &str,
    fields: &[(String, Value)],
    allow_auto_x: bool,
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    if fields.is_empty() {
        return Err(style(format!(
            "style property '{prop}' needs an inset; use a length or {{ x, y, top, right, bottom, left }}"
        )));
    }
    let mut raw: Vec<(String, JsonValue)> = Vec::new();
    for (name, value) in fields {
        if !matches!(
            name.as_str(),
            "x" | "y" | "top" | "right" | "bottom" | "left"
        ) {
            return Err(style(format!(
                "style property '{prop}' has no edge '{name}'; edges are x, y, top, right, bottom, left"
            )));
        }
        if raw.iter().any(|(seen, _)| seen == name) {
            return Err(style(format!(
                "style property '{prop}.{name}' is given more than once"
            )));
        }
        let length = if allow_auto_x && name == "x" && is_auto(value) {
            JsonValue::from("auto")
        } else if is_auto(value) {
            return Err(style(format!(
                "style property '{prop}.{name}' cannot be auto; auto is only valid for margin x"
            )));
        } else {
            lower_slot(
                &format!("{prop}.{name}"),
                Slot::Length,
                value,
                lower_value,
                static_type,
            )?
        };
        raw.push((name.clone(), length));
    }
    let mut edges: Vec<(&str, JsonValue)> = Vec::new();
    let take = |raw: &[(String, JsonValue)], name: &str| {
        raw.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    if let Some(x) = take(&raw, "x") {
        edges.push(("left", x.clone()));
        edges.push(("right", x));
    }
    if let Some(y) = take(&raw, "y") {
        edges.push(("top", y.clone()));
        edges.push(("bottom", y));
    }
    for side in ["top", "right", "bottom", "left"] {
        if let Some(value) = take(&raw, side) {
            edges.retain(|(name, _)| *name != side);
            edges.push((side, value));
        }
    }
    let mut out = Map::new();
    for side in ["top", "right", "bottom", "left"] {
        if let Some((_, value)) = edges.iter().find(|(name, _)| *name == side) {
            out.insert((*side).to_string(), value.clone());
        }
    }
    Ok(JsonValue::Object(out))
}

fn lower_edges(
    prop: &str,
    fields: &[(String, Value)],
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    if fields.is_empty() {
        return Err(style(format!(
            "style property '{prop}' needs width, height, or both"
        )));
    }
    let mut out = Map::new();
    for (name, value) in fields {
        if !matches!(name.as_str(), "width" | "height") {
            return Err(style(format!(
                "style property '{prop}' has no axis '{name}'; axes are width, height"
            )));
        }
        if out.contains_key(name) {
            return Err(style(format!(
                "style property '{prop}.{name}' is given more than once"
            )));
        }
        let length = lower_slot(
            &format!("{prop}.{name}"),
            Slot::Length,
            value,
            lower_value,
            static_type,
        )?;
        out.insert(name.clone(), length);
    }
    Ok(JsonValue::Object(out))
}

fn is_auto(value: &Value) -> bool {
    matches!(value, Value::Symbol(name) if name == "auto")
}

fn is_theme_ref(value: &JsonValue) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.contains_key("$theme") && map.contains_key("$key"))
}

fn without_light(value: &JsonValue) -> JsonValue {
    let mut value = value.clone();
    if let Some(map) = value.as_object_mut() {
        map.remove("$light");
    }
    value
}

fn lower_list(
    prop: &str,
    slot: Slot,
    items: &[Value],
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    if !matches!(slot, Slot::Columns) {
        return Err(style(format!(
            "style property '{prop}' expects {}, found a list",
            expects(slot)
        )));
    }
    if items.is_empty() {
        return Err(style(format!(
            "style property '{prop}' expects a list of fr shares"
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        out.push(lower_slot(
            &format!("{prop}[{index}]"),
            Slot::Fr,
            item,
            lower_value,
            static_type,
        )?);
    }
    Ok(JsonValue::Array(out))
}

fn lower_border(
    prop: &str,
    fields: &[(String, Value)],
    lower_value: &mut impl FnMut(&Value) -> Result<JsonValue, GraphemeError>,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    if fields.is_empty() {
        return Err(style(format!(
            "style property '{prop}' needs width and color"
        )));
    }
    let mut width = None;
    let mut color = None;
    for (name, value) in fields {
        match name.as_str() {
            "width" if width.is_some() => {
                return Err(style(format!(
                    "style property '{prop}.width' is given more than once"
                )));
            }
            "color" if color.is_some() => {
                return Err(style(format!(
                    "style property '{prop}.color' is given more than once"
                )));
            }
            "width" => {
                width = Some(lower_slot(
                    &format!("{prop}.width"),
                    Slot::Radius,
                    value,
                    lower_value,
                    static_type,
                )?);
            }
            "color" => {
                color = Some(lower_slot(
                    &format!("{prop}.color"),
                    Slot::Color,
                    value,
                    lower_value,
                    static_type,
                )?);
            }
            _ => {
                return Err(style(format!(
                    "style property '{prop}' has no field '{name}'; fields are width, color"
                )));
            }
        }
    }
    let (Some(width), Some(color)) = (width, color) else {
        return Err(style(format!(
            "style property '{prop}' needs width and color"
        )));
    };
    Ok(serde_json::json!({ "width": width, "color": color }))
}

fn accept_bool(prop: &str, slot: Slot, value: bool) -> Result<JsonValue, StyleError> {
    match slot {
        Slot::Wrap | Slot::Visible => Ok(JsonValue::from(value)),
        _ => Err(style(format!(
            "style property '{prop}' expects {}, found Bool",
            expects(slot)
        ))),
    }
}

fn accept_dynamic(
    prop: &str,
    slot: Slot,
    value: &JsonValue,
    static_type: &mut impl FnMut(&JsonValue) -> Option<&'static str>,
) -> Result<JsonValue, StyleError> {
    if is_theme_ref(value) {
        let light = value
            .as_object()
            .and_then(|map| map.get("$light"))
            .cloned()
            .unwrap_or(JsonValue::Null);
        accept_dynamic(prop, slot, &light, static_type)?;
        return Ok(without_light(value));
    }
    if let Some(name) = value
        .as_object()
        .filter(|map| map.len() == 1)
        .and_then(|map| map.get("$symbol"))
        .and_then(JsonValue::as_str)
    {
        return resolve_symbol(prop, slot, name);
    }
    if let Some((op, args)) = value
        .as_object()
        .and_then(grapheme_artifact::expr::expr_parts)
    {
        if op == "if" && args.len() == 3 {
            let then_value = accept_dynamic(prop, slot, &args[1], static_type)?;
            let else_value = accept_dynamic(prop, slot, &args[2], static_type)?;
            return Ok(serde_json::json!({
                "$expr": { "op": "if", "args": [args[0].clone(), then_value, else_value] }
            }));
        }
        return accept_expr(prop, slot, value.clone());
    }
    match value {
        JsonValue::Bool(flag) => accept_bool(prop, slot, *flag),
        JsonValue::Number(_) => accept_number(prop, slot, value.clone()),
        JsonValue::String(text) => accept_string(prop, slot, text),
        JsonValue::Object(_) => match static_type(value) {
            Some("Int" | "Float")
                if matches!(
                    slot,
                    Slot::Size
                        | Slot::Length
                        | Slot::Padding
                        | Slot::Margin
                        | Slot::LineHeight
                        | Slot::LetterSpacing
                        | Slot::Opacity
                        | Slot::Fr
                ) =>
            {
                Ok(value.clone())
            }
            Some("Int") if matches!(slot, Slot::Weight | Slot::Radius | Slot::Top) => {
                Ok(value.clone())
            }
            Some("String") if matches!(slot, Slot::Color | Slot::Font) => Ok(value.clone()),
            Some("Bool") if matches!(slot, Slot::Wrap | Slot::Visible) => Ok(value.clone()),
            Some(found) => Err(style(format!(
                "style property '{prop}' expects {}, found {found}",
                expects(slot)
            ))),
            None => accept_expr(prop, slot, value.clone()),
        },
        _ => Err(style(format!(
            "style property '{prop}' expects {}, found {}",
            expects(slot),
            json_kind(value)
        ))),
    }
}

fn accept_expr(prop: &str, slot: Slot, value: JsonValue) -> Result<JsonValue, StyleError> {
    match slot {
        Slot::Size
        | Slot::Length
        | Slot::Padding
        | Slot::Margin
        | Slot::Color
        | Slot::Weight
        | Slot::Font
        | Slot::LineHeight
        | Slot::LetterSpacing
        | Slot::Radius
        | Slot::Opacity
        | Slot::Top
        | Slot::Fr => Ok(value),
        Slot::Edges
        | Slot::Align
        | Slot::Justify
        | Slot::Transform
        | Slot::Border
        | Slot::Decoration
        | Slot::Whitespace
        | Slot::Position
        | Slot::Wrap
        | Slot::Visible
        | Slot::Columns
        | Slot::Direction => Err(style(format!(
            "style property '{prop}' expects {}, found an expression",
            expects(slot)
        ))),
    }
}

fn accept_number(prop: &str, slot: Slot, value: JsonValue) -> Result<JsonValue, StyleError> {
    let Some(number) = value.as_f64() else {
        return Err(style(format!(
            "style property '{prop}' expects {}, found a number",
            expects(slot)
        )));
    };
    if !number.is_finite() {
        return Err(style(format!(
            "style property '{prop}' expects a finite length"
        )));
    }
    match slot {
        Slot::Size | Slot::Length => {
            if number < 0.0 {
                return Err(style(format!(
                    "style property '{prop}' expects a length >= 0, found {number}"
                )));
            }
            Ok(value)
        }
        Slot::Padding | Slot::Margin => {
            if number < 0.0 {
                return Err(style(format!(
                    "style property '{prop}' expects a length >= 0, found {number}"
                )));
            }
            Ok(serde_json::json!({
                "top": value,
                "right": value,
                "bottom": value,
                "left": value,
            }))
        }
        Slot::LineHeight => {
            if number <= 0.0 {
                return Err(style(format!(
                    "style property '{prop}' expects a ratio or a length in px greater than 0, found {number}"
                )));
            }
            Ok(value)
        }
        Slot::LetterSpacing => Ok(value),
        Slot::Radius => match value.as_i64() {
            Some(int) if int >= 0 => Ok(value),
            Some(int) => Err(style(format!(
                "style property '{prop}' expects an integer >= 0, found {int}"
            ))),
            None => Err(style(format!(
                "style property '{prop}' expects an integer length in px, found {number}"
            ))),
        },
        Slot::Top => match value.as_i64() {
            Some(_) => Ok(value),
            None => Err(style(format!(
                "style property '{prop}' expects an integer length in px, found {number}"
            ))),
        },
        Slot::Opacity => {
            if !(0.0..=1.0).contains(&number) {
                return Err(style(format!(
                    "style property '{prop}' expects a float from 0 to 1, found {number}"
                )));
            }
            Ok(value)
        }
        Slot::Fr => {
            if number < 0.0 {
                return Err(style(format!(
                    "style property '{prop}' expects an fr share >= 0, found {number}"
                )));
            }
            Ok(value)
        }
        Slot::Weight => match value.as_i64() {
            Some(int) if (100..=900).contains(&int) => Ok(value),
            _ => Err(style(format!(
                "style property '{prop}' expects regular, medium, semibold, bold, or an integer from 100 to 900, found {number}"
            ))),
        },
        _ => Err(style(format!(
            "style property '{prop}' expects {}, found a number",
            expects(slot)
        ))),
    }
}

fn accept_string(prop: &str, slot: Slot, text: &str) -> Result<JsonValue, StyleError> {
    match slot {
        Slot::Size => match text {
            "fill" | "hug" => Ok(JsonValue::from(text)),
            "full" => Ok(JsonValue::from("fill")),
            _ => Err(misplaced(prop, slot, text)),
        },
        Slot::Align if ALIGN.contains(&text) => Ok(JsonValue::from(text)),
        Slot::Justify if JUSTIFY.contains(&text) => Ok(JsonValue::from(text)),
        Slot::Weight if WEIGHTS.contains(&text) => Ok(JsonValue::from(text)),
        Slot::Color if is_hex(text) => Ok(JsonValue::from(text)),
        Slot::Color if ROLES.contains(&text) => role(text),
        Slot::Font => Ok(JsonValue::from(text)),
        Slot::Transform if TRANSFORMS.contains(&text) => Ok(JsonValue::from(text)),
        Slot::Decoration if DECORATIONS.contains(&text) => Ok(JsonValue::from(text)),
        Slot::Whitespace if WHITESPACE_VALUES.contains(&text) => Ok(JsonValue::from(text)),
        Slot::Position if POSITIONS.contains(&text) => Ok(JsonValue::from(text)),
        Slot::Direction if DIRECTIONS.contains(&text) => Ok(JsonValue::from(text)),
        _ => Err(misplaced(prop, slot, text)),
    }
}

fn resolve_symbol(prop: &str, slot: Slot, name: &str) -> Result<JsonValue, StyleError> {
    match slot {
        Slot::Size if matches!(name, "fill" | "hug") => Ok(JsonValue::from(name)),
        Slot::Size if name == "full" => Ok(JsonValue::from("fill")),
        Slot::Align if ALIGN.contains(&name) => Ok(JsonValue::from(name)),
        Slot::Justify if JUSTIFY.contains(&name) => Ok(JsonValue::from(name)),
        Slot::Weight if WEIGHTS.contains(&name) => Ok(JsonValue::from(name)),
        Slot::Color if ROLES.contains(&name) => role(name),
        Slot::Transform if TRANSFORMS.contains(&name) => Ok(JsonValue::from(name)),
        Slot::Decoration if DECORATIONS.contains(&name) => Ok(JsonValue::from(name)),
        Slot::Whitespace if WHITESPACE_VALUES.contains(&name) => Ok(JsonValue::from(name)),
        Slot::Position if POSITIONS.contains(&name) => Ok(JsonValue::from(name)),
        Slot::Direction if DIRECTIONS.contains(&name) => Ok(JsonValue::from(name)),
        _ => Err(misplaced(prop, slot, name)),
    }
}

fn role(name: &str) -> Result<JsonValue, StyleError> {
    Ok(serde_json::json!({ "$role": name }))
}

fn misplaced(prop: &str, slot: Slot, name: &str) -> StyleError {
    style(format!(
        "style property '{prop}' expects {}, found {}",
        expects(slot),
        found_word(name)
    ))
}

fn found_word(name: &str) -> String {
    if matches!(name, "fill" | "hug" | "full") {
        return format!("size '{name}'");
    }
    if ALIGN.contains(&name) && !JUSTIFY.contains(&name) {
        return format!("alignment '{name}'");
    }
    if JUSTIFY.contains(&name) && !ALIGN.contains(&name) {
        return format!("justification '{name}'");
    }
    if ALIGN.contains(&name) {
        return format!("alignment '{name}'");
    }
    if WEIGHTS.contains(&name) {
        return format!("font weight '{name}'");
    }
    if TRANSFORMS.contains(&name) {
        return format!("transform '{name}'");
    }
    if DECORATIONS.contains(&name) {
        return format!("decoration '{name}'");
    }
    if WHITESPACE_VALUES.contains(&name) {
        return format!("whitespace '{name}'");
    }
    if POSITIONS.contains(&name) {
        return format!("position '{name}'");
    }
    if DIRECTIONS.contains(&name) {
        return format!("direction '{name}'");
    }
    if name == "auto" {
        return "auto".to_string();
    }
    if ROLES.contains(&name) {
        return format!("theme role '{name}'");
    }
    format!("'{name}'")
}

fn expects(slot: Slot) -> &'static str {
    match slot {
        Slot::Size => "fill, hug, or a length in px, rem, em, vw, vh, or ch",
        Slot::Length => "a length in px, rem, em, vw, vh, or ch",
        Slot::Padding => "a length, or { x, y, top, right, bottom, left }",
        Slot::Edges => "{ width, height } lengths",
        Slot::Align => "start, center, end, or stretch",
        Slot::Justify => "start, center, end, space_between, space_around, or space_evenly",
        Slot::Color => "a theme role (bg, text, text_secondary, accent, …) or a #rrggbb color",
        Slot::Weight => "regular, medium, semibold, bold, or an integer from 100 to 900",
        Slot::Font => "a font name",
        Slot::LineHeight => "a float ratio or an integer length in px",
        Slot::LetterSpacing => "an em ratio",
        Slot::Transform => "uppercase, lowercase, capitalize, or none",
        Slot::Radius => "an integer px length, or a length in rem, em, vw, vh, or ch",
        Slot::Border => "{ width, color }",
        Slot::Decoration => "none or underline",
        Slot::Whitespace => "normal, pre, pre_wrap, or nowrap",
        Slot::Opacity => "a float from 0 to 1",
        Slot::Margin => "a length, or { x, y, top, right, bottom, left } (x may be auto)",
        Slot::Position => "static or sticky",
        Slot::Top => "an integer px length, or a length in rem, em, vw, vh, or ch",
        Slot::Wrap | Slot::Visible => "true or false",
        Slot::Columns => "a list of fr shares",
        Slot::Direction => "row or column",
        Slot::Fr => "an fr share >= 0",
    }
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Int(_)
        | Value::UInt(_)
        | Value::SizedInt { .. }
        | Value::Float(_)
        | Value::SizedFloat { .. } => "a number",
        Value::Bool(_) => "Bool",
        Value::None => "None",
        Value::String(_) => "a string",
        Value::Char(_) => "a character",
        Value::List(_) => "a list",
        Value::Tuple(_) => "a tuple",
        Value::Variant { .. } => "an enum variant",
        Value::Map { .. } => "a map",
        Value::Set { .. } => "a set",
        Value::Object(_) => "an object",
        Value::Variable(_) => "a variable",
        Value::Symbol(_) => "an identifier",
        Value::Path(_) => "a path",
        Value::Expr(_) => "an expression",
        Value::Length(_) => "a length",
    }
}

fn lower_length(prop: &str, slot: Slot, length: &LengthExpr) -> Result<JsonValue, StyleError> {
    if let Some(number) = plain_px(length) {
        return accept_number(prop, slot, number);
    }
    if !slot_accepts_fluid(slot) {
        return Err(style(format!(
            "style property '{prop}' expects {}, found a length",
            expects(slot)
        )));
    }
    if let Some(offender) = negative_literal(length)
        && slot_non_negative(slot)
    {
        return Err(style(format!(
            "style property '{prop}' expects a length >= 0, found {offender}"
        )));
    }
    let json = length_to_json(length);
    if matches!(slot, Slot::Padding | Slot::Margin) {
        return Ok(uniform_edges(json));
    }
    Ok(json)
}

fn slot_accepts_fluid(slot: Slot) -> bool {
    matches!(
        slot,
        Slot::Size | Slot::Length | Slot::Padding | Slot::Margin | Slot::Radius | Slot::Top
    )
}

fn slot_non_negative(slot: Slot) -> bool {
    !matches!(slot, Slot::Top)
}

fn plain_px(length: &LengthExpr) -> Option<JsonValue> {
    match length {
        LengthExpr::Unit(number, LengthUnit::Px) => Some(number_json(number)),
        _ => None,
    }
}

fn uniform_edges(value: JsonValue) -> JsonValue {
    serde_json::json!({
        "top": value,
        "right": value,
        "bottom": value,
        "left": value,
    })
}

fn negative_literal(length: &LengthExpr) -> Option<String> {
    match length {
        LengthExpr::Unit(number, unit) => {
            let magnitude = match number {
                LengthNum::Int(value) => *value as f64,
                LengthNum::Float(value) => *value,
            };
            if !magnitude.is_finite() || magnitude < 0.0 {
                Some(format!("{}{}", spell_number(number), unit.as_str()))
            } else {
                None
            }
        }
        LengthExpr::Clamp(min, preferred, max) => negative_literal(min)
            .or_else(|| negative_literal(preferred))
            .or_else(|| negative_literal(max)),
        LengthExpr::Min(args) | LengthExpr::Max(args) => args.iter().find_map(negative_literal),
        LengthExpr::Add(left, right) | LengthExpr::Sub(left, right) => {
            negative_literal(left).or_else(|| negative_literal(right))
        }
    }
}

fn spell_number(number: &LengthNum) -> String {
    match number {
        LengthNum::Int(value) => value.to_string(),
        LengthNum::Float(value) => value.to_string(),
    }
}

pub(crate) fn length_to_json(length: &LengthExpr) -> JsonValue {
    match length {
        LengthExpr::Unit(number, LengthUnit::Px) => number_json(number),
        LengthExpr::Unit(number, unit) => serde_json::json!({
            "$length": { "value": number_json(number), "unit": unit.as_str() }
        }),
        LengthExpr::Clamp(min, preferred, max) => serde_json::json!({
            "$length": {
                "op": "clamp",
                "args": [length_to_json(min), length_to_json(preferred), length_to_json(max)]
            }
        }),
        LengthExpr::Min(args) => serde_json::json!({
            "$length": { "op": "min", "args": args.iter().map(length_to_json).collect::<Vec<_>>() }
        }),
        LengthExpr::Max(args) => serde_json::json!({
            "$length": { "op": "max", "args": args.iter().map(length_to_json).collect::<Vec<_>>() }
        }),
        LengthExpr::Add(left, right) => serde_json::json!({
            "$length": { "op": "add", "args": [length_to_json(left), length_to_json(right)] }
        }),
        LengthExpr::Sub(left, right) => serde_json::json!({
            "$length": { "op": "sub", "args": [length_to_json(left), length_to_json(right)] }
        }),
    }
}

fn number_json(number: &LengthNum) -> JsonValue {
    match number {
        LengthNum::Int(value) => JsonValue::from(*value),
        LengthNum::Float(value) => JsonValue::from(*value),
    }
}

fn json_kind(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "None",
        JsonValue::Bool(_) => "Bool",
        JsonValue::Number(_) => "a number",
        JsonValue::String(_) => "a string",
        JsonValue::Array(_) => "a list",
        JsonValue::Object(_) => "an object",
    }
}

fn is_hex(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('#') else {
        return false;
    };
    matches!(rest.len(), 3 | 6 | 8) && rest.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn style(message: String) -> StyleError {
    StyleError::Style(message)
}
