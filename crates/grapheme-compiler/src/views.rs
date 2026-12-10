//! Lowers `view` declarations (RFC-0007 Parts C, D) to View IR nodes.
//!
//! A view is data: elements, props and event bindings, never steps. Inside
//! `view V on Store`, `$field` reads the store's current revision (derives
//! included) and lowers to `$state.field`. Every event binding is checked
//! against its target mutation's parameters. Which elements exist comes from
//! the loaded [`ElementCatalog`](crate::ElementCatalog), not from a renderer.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value as JsonValue};

use crate::ast::{
    Definition, GlyphDef, Program, ScalarKind, SourcePos, TypeRef, Value, ValueExpr, ViewDef,
    ViewElement,
};
use crate::catalog::{CatalogElement, ElementCatalog, PropType};
use crate::error::{GraphemeError, SpanGuard};
use crate::hir::{HirEnumDef, HirExecutable, HirExecutableKind, HirStore, value_to_json};
use crate::stores::{find_field, rewrite_strings, rewrite_vars, split_path};
use crate::verifier::LintWarning;
use grapheme_artifact::{MirSpan, MirUiGlyph, MirView, MirViewBinding, MirViewFor, MirViewNode};

fn node_span(element: &ViewElement) -> Option<MirSpan> {
    element.span.map(|pos| MirSpan {
        line: pos.line,
        column: pos.column,
    })
}

/// Warns for every interactive node with no accessible name: no `label`
/// prop and no `Text` content beneath it (RFC-0007 I.1 rule 4).
pub(crate) fn accessibility_lints(
    view: &MirView,
    catalog: &ElementCatalog,
    out: &mut Vec<LintWarning>,
) {
    fn has_text(node: &MirViewNode) -> bool {
        (node.prim.as_deref() == Some("Text") && node.props.contains_key("content"))
            || node.children.iter().any(has_text)
    }
    fn walk(view: &str, catalog: &ElementCatalog, node: &MirViewNode, out: &mut Vec<LintWarning>) {
        let interactive = node
            .prim
            .as_deref()
            .and_then(|name| catalog.element(name))
            .is_some_and(CatalogElement::interactive);
        if interactive && !node.props.contains_key("label") && !has_text(node) {
            out.push(LintWarning {
                code: "view-accessibility".to_string(),
                message: format!(
                    "view '{view}', element '{}': interactive '{}' has no accessible name; give it a label or Text content",
                    node.key,
                    node.prim.as_deref().unwrap_or_default()
                ),
                definition: view.to_string(),
                pipeline: 0,
                step: 0,
            });
        }
        for child in &node.children {
            walk(view, catalog, child, out);
        }
    }
    walk(&view.name, catalog, &view.root, out);
}

/// `message` already names the element. The catalog name and, when `at` is
/// set, `--> line:column` are appended so hosts can point at the source.
fn catalog_located(message: String, catalog: &str, at: Option<SourcePos>) -> String {
    match at {
        Some(at) => format!(
            "{message} in catalog '{catalog}' --> {}:{}",
            at.line, at.column
        ),
        None => format!("{message} in catalog '{catalog}'"),
    }
}

fn type_error(message: String) -> GraphemeError {
    GraphemeError::type_error(message)
}

pub(crate) fn lower_views(
    program: &Program,
    stores: &[HirStore],
    executables: &[HirExecutable],
    enums: &[HirEnumDef],
    catalog: &ElementCatalog,
) -> Result<Vec<MirView>, GraphemeError> {
    let defs: Vec<&ViewDef> = program
        .definitions
        .iter()
        .filter_map(|d| match d {
            Definition::View(v) => Some(v),
            _ => None,
        })
        .collect();
    let mut names = HashMap::new();
    for def in &defs {
        if names
            .insert(def.name.as_str(), def.store.as_deref())
            .is_some()
        {
            return Err(type_error(format!(
                "view '{}' is declared more than once",
                def.name
            )));
        }
        if catalog.element(&def.name).is_some() {
            return Err(type_error(format!(
                "view '{}' has the name of a built-in primitive in catalog '{}'",
                def.name,
                catalog.name()
            )));
        }
        if executables.iter().any(|e| e.name == def.name)
            || stores.iter().any(|s| s.name == def.name)
        {
            return Err(type_error(format!(
                "view '{}' has the same name as another definition",
                def.name
            )));
        }
    }
    defs.iter()
        .map(|def| {
            let store = match &def.store {
                Some(name) => Some(stores.iter().find(|s| &s.name == name).ok_or_else(|| {
                    type_error(format!(
                        "view '{}' is on '{name}', which is not a declared state",
                        def.name
                    ))
                })?),
                None => None,
            };
            let ctx = Ctx {
                view: def,
                store,
                views: &names,
                executables,
                enums,
                catalog,
            };
            Ok(MirView {
                name: def.name.clone(),
                store: def.store.clone(),
                root: ctx.lower_element(&def.root, def.name.clone(), &[])?,
            })
        })
        .collect()
}

fn is_bare_view_ref(element: &ViewElement, views: &HashMap<&str, Option<&str>>) -> bool {
    element.child_name.is_none()
        && element.content.is_none()
        && element.props.is_empty()
        && element.events.is_empty()
        && element.children.is_empty()
        && element.style.is_none()
        && views.contains_key(element.kind.as_str())
}

/// Lowers `glyph Name on Store { expose …; Element }` (RFC-0007 Part H).
///
/// A bare view reference reuses that view as the root. Any other element is
/// lowered as a synthetic view named after the glyph. `expose` names must be
/// mutations or queries on the glyph's store, or views on that store.
pub(crate) fn lower_ui_glyphs(
    program: &Program,
    stores: &[HirStore],
    executables: &[HirExecutable],
    enums: &[HirEnumDef],
    views: &mut Vec<MirView>,
    catalog: &ElementCatalog,
) -> Result<Vec<MirUiGlyph>, GraphemeError> {
    let glyphs: Vec<&GlyphDef> = program
        .definitions
        .iter()
        .filter_map(|d| match d {
            Definition::Glyph(g) if g.store.is_some() => Some(g),
            _ => None,
        })
        .collect();
    if glyphs.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for glyph in glyphs {
        let store_name = glyph.store.as_deref().expect("UI glyph has store");
        let store = stores
            .iter()
            .find(|s| s.name == store_name)
            .ok_or_else(|| {
                type_error(format!(
                    "glyph '{}' is on '{store_name}', which is not a declared state",
                    glyph.name
                ))
            })?;

        let view_stores: HashMap<&str, Option<&str>> = views
            .iter()
            .map(|v| (v.name.as_str(), v.store.as_deref()))
            .collect();

        let root_el = glyph.root.as_ref().ok_or_else(|| {
            type_error(format!(
                "glyph '{}' is missing its root element",
                glyph.name
            ))
        })?;

        let root_view = if is_bare_view_ref(root_el, &view_stores) {
            let referred = root_el.kind.as_str();
            match view_stores.get(referred).copied().flatten() {
                Some(other) if other != store_name => {
                    return Err(type_error(format!(
                        "glyph '{}' on {store_name} roots '{referred}', which is on {other}",
                        glyph.name
                    )));
                }
                _ => {}
            }
            referred.to_string()
        } else {
            if views.iter().any(|v| v.name == glyph.name)
                || executables.iter().any(|e| e.name == glyph.name)
                || stores.iter().any(|s| s.name == glyph.name)
                || catalog.element(&glyph.name).is_some()
            {
                return Err(type_error(format!(
                    "glyph '{}' has the same name as another definition",
                    glyph.name
                )));
            }
            let synthetic = ViewDef {
                name: glyph.name.clone(),
                store: Some(store_name.to_string()),
                root: root_el.clone(),
            };
            let ctx = Ctx {
                view: &synthetic,
                store: Some(store),
                views: &view_stores,
                executables,
                enums,
                catalog,
            };
            let mir = MirView {
                name: glyph.name.clone(),
                store: Some(store_name.to_string()),
                root: ctx.lower_element(&synthetic.root, glyph.name.clone(), &[])?,
            };
            let name = mir.name.clone();
            views.push(mir);
            name
        };

        let view_stores: HashMap<&str, Option<&str>> = views
            .iter()
            .map(|v| (v.name.as_str(), v.store.as_deref()))
            .collect();

        let mut expose = Vec::new();
        let mut seen = HashSet::new();
        for name in &glyph.expose {
            if !seen.insert(name.as_str()) {
                return Err(type_error(format!(
                    "glyph '{}': '{name}' is exposed more than once",
                    glyph.name
                )));
            }
            if let Some(exec) = executables.iter().find(|e| &e.name == name) {
                match &exec.store {
                    Some(s) if s == store_name => {}
                    Some(other) => {
                        return Err(type_error(format!(
                            "glyph '{}' exposes '{name}' on {other}, not on {store_name}",
                            glyph.name
                        )));
                    }
                    None => {
                        return Err(type_error(format!(
                            "glyph '{}' exposes '{name}', which is not on a state store",
                            glyph.name
                        )));
                    }
                }
                if !matches!(
                    exec.kind,
                    HirExecutableKind::Mutation
                        | HirExecutableKind::Task
                        | HirExecutableKind::Query
                ) {
                    return Err(type_error(format!(
                        "glyph '{}' exposes '{name}', which is not a mutation, task or query",
                        glyph.name
                    )));
                }
            } else if let Some(store_of) = view_stores.get(name.as_str()) {
                if let Some(other) = *store_of
                    && other != store_name
                {
                    return Err(type_error(format!(
                        "glyph '{}' exposes view '{name}' on {other}, not on {store_name}",
                        glyph.name
                    )));
                }
            } else {
                return Err(type_error(format!(
                    "glyph '{}' exposes '{name}', which is not a mutation, task, query or view on {store_name}",
                    glyph.name
                )));
            }
            expose.push(name.clone());
        }

        out.push(MirUiGlyph {
            name: glyph.name.clone(),
            store: store_name.to_string(),
            root: root_view,
            expose,
        });
    }
    Ok(out)
}

struct Ctx<'a> {
    view: &'a ViewDef,
    store: Option<&'a HirStore>,
    views: &'a HashMap<&'a str, Option<&'a str>>,
    executables: &'a [HirExecutable],
    enums: &'a [HirEnumDef],
    catalog: &'a ElementCatalog,
}

impl Ctx<'_> {
    fn error(&self, key: &str, message: String) -> GraphemeError {
        type_error(format!(
            "view '{}', element '{key}': {message}",
            self.view.name
        ))
    }

    fn lower_element(
        &self,
        element: &ViewElement,
        key: String,
        items: &[String],
    ) -> Result<MirViewNode, GraphemeError> {
        let _span = element.span.map(SpanGuard::for_pos);
        if element.kind == "if" {
            return self.lower_if(element, key, items);
        }
        if element.kind == "for" {
            return self.lower_for(element, key, items);
        }
        let Some(prim) = self.catalog.element(&element.kind) else {
            if self.views.contains_key(element.kind.as_str()) {
                return self.lower_view_ref(element, key);
            }
            return Err(self.error(
                &key,
                catalog_located(
                    format!(
                        "unknown element '{}'; expected a view, if/for, or one of: {}",
                        element.kind,
                        self.catalog.element_names()
                    ),
                    self.catalog.name(),
                    element.span,
                ),
            ));
        };

        let mut props = Map::new();
        if let Some(content) = &element.content {
            if !prim.content {
                return Err(self.error(
                    &key,
                    format!(
                        "'{}' takes no positional content; use named props",
                        prim.name
                    ),
                ));
            }
            let content_ty = prim
                .prop("content")
                .map(|prop| prop.ty.clone())
                .unwrap_or(PropType::Text);
            props.insert(
                "content".to_string(),
                self.lower_prop(&key, "content", &content_ty, content, items)?,
            );
        }
        for (index, (name, value)) in element.props.iter().enumerate() {
            let Some(declared) = prim.prop(name) else {
                let at = element.prop_spans.get(index).copied();
                return Err(self.error(
                    &key,
                    catalog_located(
                        format!(
                            "'{}' has no prop '{name}'; its props are: {}",
                            prim.name,
                            prim.props
                                .iter()
                                .map(|prop| prop.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        self.catalog.name(),
                        at,
                    ),
                ));
            };
            if props.contains_key(name) {
                return Err(self.error(&key, format!("prop '{name}' is given more than once")));
            }
            props.insert(
                name.clone(),
                self.lower_prop(&key, name, &declared.ty, value, items)?,
            );
        }
        for declared in &prim.props {
            if declared.required && !props.contains_key(&declared.name) {
                return Err(self.error(&key, format!("prop '{}' is required", declared.name)));
            }
        }
        if let Some(style) = &element.style {
            let style = self.lower_style(&key, style, items)?;
            if style.as_object().is_some_and(|map| !map.is_empty()) {
                props.insert("style".to_string(), style);
            }
        }

        let mut events = BTreeMap::new();
        for event in &element.events {
            let Some(catalog_event) = prim.event(&event.event) else {
                return Err(self.error(
                    &key,
                    format!("'{}' has no event '{}'", prim.name, event.event),
                ));
            };
            if events.contains_key(&event.event) {
                return Err(self.error(
                    &key,
                    format!("event '{}' is bound more than once", event.event),
                ));
            }
            let payload: Vec<(&str, &str)> = catalog_event
                .payload
                .iter()
                .map(|param| (param.name.as_str(), param.ty.as_str()))
                .collect();
            let _event_span = event.span.map(SpanGuard::for_pos);
            let binding = self.lower_binding(&key, &event.target, &event.args, &payload, items)?;
            events.insert(event.event.clone(), binding);
        }

        if !prim.children && !element.children.is_empty() {
            return Err(self.error(&key, format!("'{}' cannot have children", prim.name)));
        }
        let children = self.lower_children(&element.children, &key, items)?;

        Ok(MirViewNode {
            prim: Some(prim.name.to_string()),
            view: None,
            when: None,
            else_children: Vec::new(),
            repeat: None,
            key,
            role: Some(prim.role.to_string()),
            props,
            events,
            children,
            span: node_span(element),
        })
    }

    fn lower_if(
        &self,
        element: &ViewElement,
        key: String,
        items: &[String],
    ) -> Result<MirViewNode, GraphemeError> {
        let Some(cond) = &element.condition else {
            return Err(self.error(&key, "if is missing a condition".to_string()));
        };
        if !element.events.is_empty()
            || !element.props.is_empty()
            || element.content.is_some()
            || element.style.is_some()
        {
            return Err(self.error(
                &key,
                "if cannot have props, content, a style block or event bindings".to_string(),
            ));
        }
        let when = self.lower_value(&key, cond, items)?;
        if let Some(actual) = self.condition_type(&when)
            && actual != "Bool"
        {
            return Err(self.error(&key, format!("if condition must be Bool, found {actual}")));
        }
        let children = self.lower_children(&element.children, &key, items)?;
        let else_children = self.lower_children(&element.else_children, &key, items)?;
        Ok(MirViewNode {
            prim: None,
            view: None,
            when: Some(when),
            else_children,
            repeat: None,
            key,
            role: None,
            props: Map::new(),
            events: BTreeMap::new(),
            children,
            span: node_span(element),
        })
    }

    fn lower_for(
        &self,
        element: &ViewElement,
        key: String,
        items: &[String],
    ) -> Result<MirViewNode, GraphemeError> {
        let Some(repeat) = &element.repeat else {
            return Err(self.error(&key, "for is missing its bindings".to_string()));
        };
        if !element.events.is_empty()
            || !element.props.is_empty()
            || element.content.is_some()
            || element.style.is_some()
        {
            return Err(self.error(
                &key,
                "for cannot have props, content, a style block or event bindings".to_string(),
            ));
        }
        self.reject_for_name(&key, &repeat.item, items, "item")?;
        if let Some(index) = &repeat.index {
            if index == &repeat.item {
                return Err(self.error(
                    &key,
                    format!("for index '${index}' has the same name as the item"),
                ));
            }
            self.reject_for_name(&key, index, items, "index")?;
        }
        let source = self.lower_value(&key, &repeat.source, items)?;
        let mut inner = items.to_vec();
        inner.push(repeat.item.clone());
        if let Some(index) = &repeat.index {
            inner.push(index.clone());
        }
        let key_expr = self.lower_value(&key, &repeat.key, &inner)?;
        let children = self.lower_children(&element.children, &key, &inner)?;
        Ok(MirViewNode {
            prim: None,
            view: None,
            when: None,
            else_children: Vec::new(),
            repeat: Some(MirViewFor {
                item: repeat.item.clone(),
                index: repeat.index.clone(),
                source,
                key: key_expr,
            }),
            key,
            role: None,
            props: Map::new(),
            events: BTreeMap::new(),
            children,
            span: node_span(element),
        })
    }

    /// `$if` / `$for` cannot be written as a child name (`$` is not an ident),
    /// so an unnamed conditional never collides with `if: Button` or `for: Text`.
    fn control_segment(kind: &str, count: usize) -> String {
        if count == 0 {
            format!("${kind}")
        } else {
            format!("${kind}{count}")
        }
    }

    fn reject_for_name(
        &self,
        key: &str,
        name: &str,
        items: &[String],
        role: &str,
    ) -> Result<(), GraphemeError> {
        if self
            .store
            .is_some_and(|s| s.fields.iter().any(|f| f.name == name))
        {
            return Err(self.error(
                key,
                format!("for {role} '${name}' has the same name as a field of the store"),
            ));
        }
        if items.iter().any(|item| item == name) {
            return Err(self.error(
                key,
                format!("for {role} '${name}' shadows an outer for binding"),
            ));
        }
        Ok(())
    }

    fn lower_children(
        &self,
        elements: &[ViewElement],
        key: &str,
        items: &[String],
    ) -> Result<Vec<MirViewNode>, GraphemeError> {
        let mut children = Vec::new();
        let mut named = HashSet::new();
        let mut ordinal = 0usize;
        let mut if_count = 0usize;
        let mut for_count = 0usize;
        for child in elements {
            let segment = match &child.child_name {
                Some(name) => {
                    if !named.insert(name.as_str()) {
                        return Err(self.error(key, format!("two children are named '{name}'")));
                    }
                    name.clone()
                }
                None if child.kind == "if" => {
                    let segment = Self::control_segment("if", if_count);
                    if_count += 1;
                    segment
                }
                None if child.kind == "for" => {
                    let segment = Self::control_segment("for", for_count);
                    for_count += 1;
                    segment
                }
                None => {
                    let segment = ordinal.to_string();
                    ordinal += 1;
                    segment
                }
            };
            children.push(self.lower_element(child, format!("{key}/{segment}"), items)?);
        }
        Ok(children)
    }

    fn lower_view_ref(
        &self,
        element: &ViewElement,
        key: String,
    ) -> Result<MirViewNode, GraphemeError> {
        if element.content.is_some() || !element.props.is_empty() {
            return Err(self.error(
                &key,
                format!(
                    "view '{}' takes no arguments yet (view params are not supported)",
                    element.kind
                ),
            ));
        }
        if element.style.is_some() {
            return Err(self.error(
                &key,
                format!(
                    "view '{}' takes no style yet (style on a view reference is not supported)",
                    element.kind
                ),
            ));
        }
        if !element.events.is_empty() || !element.children.is_empty() {
            return Err(self.error(
                &key,
                format!(
                    "view '{}' takes no body yet (slots and event params are not supported)",
                    element.kind
                ),
            ));
        }
        if let Some(Some(other)) = self.views.get(element.kind.as_str())
            && self.view.store.as_deref() != Some(*other)
        {
            return Err(self.error(
                &key,
                format!(
                    "view '{}' is on state '{other}'; it can only be used from a view on the same state",
                    element.kind
                ),
            ));
        }
        Ok(MirViewNode {
            prim: None,
            view: Some(element.kind.clone()),
            when: None,
            else_children: Vec::new(),
            repeat: None,
            key,
            role: None,
            props: Map::new(),
            events: BTreeMap::new(),
            children: Vec::new(),
            span: node_span(element),
        })
    }

    fn lower_style(
        &self,
        key: &str,
        style: &crate::ast::ViewStyle,
        items: &[String],
    ) -> Result<JsonValue, GraphemeError> {
        crate::style::lower_style_block(
            style,
            |value| self.lower_value(key, value, items),
            |value| self.static_type(value),
        )
        .map_err(|err| match err {
            crate::style::StyleError::Style(message) => self.error(key, message),
            crate::style::StyleError::Value(err) => err,
        })
    }

    fn lower_prop(
        &self,
        key: &str,
        name: &str,
        ty: &PropType,
        value: &Value,
        items: &[String],
    ) -> Result<JsonValue, GraphemeError> {
        self.ensure_prop(key, name, ty, value, items)?;
        self.lower_value(key, value, items)
    }

    /// Checks `value` against `ty`. Scalar props keep the previous rule: a
    /// known static type must match, and an `Int` is accepted for `Float`.
    /// An enum accepts a bare variant name (`Glass`), including each branch
    /// of an `if`, and a value whose source enum's members are all catalog
    /// variants. A list accepts a list literal, checked element by element,
    /// or a field whose declared type is a compatible list.
    fn ensure_prop(
        &self,
        key: &str,
        name: &str,
        ty: &PropType,
        value: &Value,
        items: &[String],
    ) -> Result<(), GraphemeError> {
        match ty {
            PropType::Text => Ok(()),
            PropType::String | PropType::Int | PropType::Float | PropType::Bool => {
                let lowered = self.lower_value(key, value, items)?;
                if let Some(actual) = self.static_type(&lowered)
                    && !scalar_fits(ty, actual)
                {
                    return Err(self.prop_mismatch(key, name, ty, actual));
                }
                Ok(())
            }
            PropType::Enum { variants } => self.ensure_enum(key, name, ty, variants, value, items),
            PropType::List(item) => self.ensure_list(key, name, ty, item, value, items),
        }
    }

    fn ensure_enum(
        &self,
        key: &str,
        name: &str,
        ty: &PropType,
        variants: &[String],
        value: &Value,
        items: &[String],
    ) -> Result<(), GraphemeError> {
        match value {
            Value::Symbol(variant) => {
                if variants.iter().any(|declared| declared == variant) {
                    Ok(())
                } else {
                    Err(self.prop_mismatch(key, name, ty, &format!("'{variant}'")))
                }
            }
            Value::Expr(expr) => match expr.as_ref() {
                ValueExpr::If(_, then_value, else_value) => {
                    self.ensure_enum(key, name, ty, variants, then_value, items)?;
                    self.ensure_enum(key, name, ty, variants, else_value, items)
                }
                _ => Err(self.prop_mismatch(key, name, ty, "an expression")),
            },
            Value::Variable(path) => {
                self.ensure_enum_variable(key, name, ty, variants, path, items)
            }
            other => Err(self.prop_mismatch(key, name, ty, &describe_value(other))),
        }
    }

    /// A store field whose type is a source enum is accepted when every
    /// member of that enum is a catalog variant. A subset is enough. Any
    /// member the catalog does not list is named in the error. A field that
    /// is not a source enum cannot be checked, so it is rejected. A `for`
    /// binding or a dotted path has no source enum type here, so it is
    /// rejected too. A missing field is left for [`Self::lower_value`].
    fn ensure_enum_variable(
        &self,
        key: &str,
        name: &str,
        ty: &PropType,
        variants: &[String],
        path: &str,
        items: &[String],
    ) -> Result<(), GraphemeError> {
        match self.field_type(path, items) {
            FieldType::Known(type_ref) => match source_enum(self.enums, type_ref) {
                Some(def) => match members_outside(variants, &def.members) {
                    None => Ok(()),
                    Some(outside) => Err(self.prop_mismatch(
                        key,
                        name,
                        ty,
                        &enum_member_message(&def.name, &outside),
                    )),
                },
                None => Err(self.prop_mismatch(key, name, ty, &type_ref_label(type_ref))),
            },
            FieldType::Defer => Ok(()),
            FieldType::Unchecked => {
                Err(self.prop_mismatch(key, name, ty, &format!("a field '${path}'")))
            }
        }
    }

    /// The type of a direct store field. `state.` is the same prefix view
    /// lowering strips. A `for` binding or any remaining dotted path is
    /// [`FieldType::Unchecked`]. A name that is not a field is
    /// [`FieldType::Defer`].
    fn field_type<'b>(&'b self, path: &str, items: &[String]) -> FieldType<'b> {
        if item_in_scope(items, path) {
            return FieldType::Unchecked;
        }
        let path = path.strip_prefix("state.").unwrap_or(path);
        if path.contains('.') || item_in_scope(items, path) {
            return FieldType::Unchecked;
        }
        let Some(store) = self.store else {
            return FieldType::Defer;
        };
        match find_field(store, path) {
            Some(field) => FieldType::Known(&field.type_ref),
            None => FieldType::Defer,
        }
    }

    fn ensure_list(
        &self,
        key: &str,
        name: &str,
        ty: &PropType,
        item: &PropType,
        value: &Value,
        items: &[String],
    ) -> Result<(), GraphemeError> {
        match value {
            Value::List(elements) => {
                for (index, element) in elements.iter().enumerate() {
                    self.ensure_prop(key, &format!("{name}[{index}]"), item, element, items)?;
                }
                Ok(())
            }
            Value::Expr(expr) => match expr.as_ref() {
                ValueExpr::If(_, then_value, else_value) => {
                    self.ensure_list(key, name, ty, item, then_value, items)?;
                    self.ensure_list(key, name, ty, item, else_value, items)
                }
                _ => Err(self.prop_mismatch(key, name, ty, "an expression")),
            },
            Value::Variable(path) => self.ensure_list_field(key, name, ty, item, path, items),
            other => Err(self.prop_mismatch(key, name, ty, &describe_value(other))),
        }
    }

    /// A direct store field whose type is a list is checked against `item`.
    /// `Any` / `Json`, a `for` binding, and a dotted path stay unchecked, the
    /// same way a scalar prop skips a value with no static type. A missing
    /// field is reported by [`Self::lower_value`].
    fn ensure_list_field(
        &self,
        key: &str,
        name: &str,
        ty: &PropType,
        item: &PropType,
        path: &str,
        items: &[String],
    ) -> Result<(), GraphemeError> {
        if item_in_scope(items, path) || path.contains('.') {
            return Ok(());
        }
        let Some(store) = self.store else {
            return Ok(());
        };
        let Some(field) = find_field(store, path) else {
            return Ok(());
        };
        if let Some(found) = list_prop_mismatch(item, &field.type_ref, self.enums) {
            return Err(self.prop_mismatch(key, name, ty, &found));
        }
        Ok(())
    }

    fn prop_mismatch(
        &self,
        key: &str,
        name: &str,
        expected: &PropType,
        found: &str,
    ) -> GraphemeError {
        self.error(
            key,
            format!("prop '{name}' expects {}, found {found}", expected.label()),
        )
    }

    fn lower_binding(
        &self,
        key: &str,
        target: &str,
        args: &[(String, Value)],
        event_payload: &[(&str, &str)],
        items: &[String],
    ) -> Result<MirViewBinding, GraphemeError> {
        let Some(exec) = self.executables.iter().find(|e| e.name == target) else {
            return Err(self.error(key, format!("binding target '{target}' is not declared")));
        };
        if !matches!(
            exec.kind,
            HirExecutableKind::Mutation | HirExecutableKind::Task
        ) {
            return Err(self.error(
                key,
                format!(
                    "binding target '{target}' is not a mutation or task; events can only invoke mutations and tasks"
                ),
            ));
        }
        match (&self.store, &exec.store) {
            (Some(store), Some(target_store)) if &store.name == target_store => {}
            (Some(store), _) => {
                return Err(self.error(
                    key,
                    format!(
                        "'{target}' is not a mutation or task on state '{}'",
                        store.name
                    ),
                ));
            }
            (None, _) => {
                return Err(self.error(
                    key,
                    format!(
                        "'{target}' cannot be bound here: view '{}' has no `on` state",
                        self.view.name
                    ),
                ));
            }
        }

        let mut bound = Map::new();
        for (name, value) in args {
            let Some(param) = exec.params.iter().find(|p| &p.name == name) else {
                return Err(self.error(key, format!("'{target}' has no parameter '{name}'")));
            };
            if bound.contains_key(name) {
                return Err(self.error(key, format!("argument '{name}' is given more than once")));
            }
            if event_payload
                .iter()
                .any(|(payload_name, _)| payload_name == name)
            {
                return Err(self.error(
                    key,
                    format!(
                        "argument '{name}' of '{target}' is supplied by the binding and by the event payload"
                    ),
                ));
            }
            let lowered = self.lower_value(key, value, items)?;
            if let (Some(actual), Some(expected)) =
                (self.static_type(&lowered), scalar_name(&param.type_ref))
                && !(actual == expected || (expected == "Float" && actual == "Int"))
            {
                return Err(self.error(
                    key,
                    format!("argument '{name}' of '{target}' expects {expected}, found {actual}"),
                ));
            }
            bound.insert(name.clone(), lowered);
        }

        let mut payload_params = Vec::new();
        for param in &exec.params {
            if !param.required || param.default.is_some() || bound.contains_key(&param.name) {
                continue;
            }
            if let Some((_, payload_ty)) = event_payload
                .iter()
                .find(|(payload_name, _)| *payload_name == param.name)
            {
                let expected = scalar_name(&param.type_ref).unwrap_or("a non-scalar type");
                if !payload_type_compatible(expected, payload_ty) {
                    return Err(self.error(
                        key,
                        format!(
                            "parameter '{}' of '{target}' has type {expected}, but the event payload supplies {payload_ty}",
                            param.name
                        ),
                    ));
                }
                payload_params.push(param.name.clone());
                continue;
            }
            return Err(self.error(
                key,
                format!(
                    "'{target}' needs argument '{}', which the binding does not supply",
                    param.name
                ),
            ));
        }
        Ok(MirViewBinding {
            target: target.to_string(),
            args: bound,
            payload_params,
        })
    }

    /// Lowers a prop or argument, resolving `$field` and `{$field}` against the view's store.
    /// Inside a `for $item`, `$item` / `$item.x` stay as `$var` paths for runtime.
    fn lower_value(
        &self,
        key: &str,
        value: &Value,
        items: &[String],
    ) -> Result<JsonValue, GraphemeError> {
        let mut json = value_to_json(value);
        let mut error = None;
        rewrite_vars(&mut json, &mut |path| {
            let path = path.strip_prefix("state.").unwrap_or(path);
            if item_in_scope(items, path) {
                return Some(plain_var(path));
            }
            match self.field_path(path) {
                Ok(path) => Some(state_var(&path)),
                Err(message) => {
                    error.get_or_insert(message);
                    None
                }
            }
        });
        if let Some(message) = error {
            return Err(self.error(key, message));
        }
        rewrite_strings(&mut json, &mut |s| {
            self.rewrite_interpolation(s, items)
                .map_err(|m| self.error(key, m))
        })?;
        Ok(json)
    }

    fn field_path(&self, path: &str) -> Result<String, String> {
        let (head, _) = split_path(path);
        match self.store {
            Some(store) if find_field(store, head).is_some() => Ok(path.to_string()),
            Some(store) => Err(format!(
                "'${path}' is not a field of state '{}'",
                store.name
            )),
            None => Err(format!(
                "'${path}' cannot be read: view '{}' has no `on` state",
                self.view.name
            )),
        }
    }

    fn rewrite_interpolation(&self, s: &str, items: &[String]) -> Result<String, String> {
        if !s.contains("{$") {
            return Ok(s.to_string());
        }
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(pos) = rest.find("{$") {
            out.push_str(&rest[..pos + 2]);
            rest = &rest[pos + 2..];
            let end = rest.find('}').unwrap_or(rest.len());
            let path = rest[..end].strip_prefix("state.").unwrap_or(&rest[..end]);
            if item_in_scope(items, path) {
                out.push_str(path);
            } else {
                out.push_str("state.");
                out.push_str(&self.field_path(path)?);
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// Bool for a view `if`, when the condition's type is known.
    fn condition_type(&self, value: &JsonValue) -> Option<&'static str> {
        if let Some(ty) = self.static_type(value) {
            return Some(ty);
        }
        let (op, _) = value
            .as_object()
            .and_then(grapheme_artifact::expr::expr_parts)?;
        match op {
            "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||" | "!" => Some("Bool"),
            _ => None,
        }
    }

    /// The type of a literal or a direct field read, when it is known statically.
    fn static_type(&self, value: &JsonValue) -> Option<&'static str> {
        match value {
            JsonValue::String(_) => Some("String"),
            JsonValue::Bool(_) => Some("Bool"),
            JsonValue::Number(n) if n.is_i64() || n.is_u64() => Some("Int"),
            JsonValue::Number(_) => Some("Float"),
            JsonValue::Object(map) if map.len() == 1 => {
                let path = map.get("$var")?.as_str()?.strip_prefix("state.")?;
                if path.contains('.') {
                    return None;
                }
                scalar_name(&find_field(self.store?, path)?.type_ref)
            }
            _ => None,
        }
    }
}

fn payload_type_compatible(expected: &str, payload_ty: &str) -> bool {
    expected == payload_ty || (expected == "Float" && payload_ty == "Int")
}

/// `Int` satisfies `Float`. Other scalars must match by name.
fn scalar_fits(expected: &PropType, actual: &str) -> bool {
    match expected {
        PropType::Text => true,
        PropType::Float => actual == "Float" || actual == "Int",
        PropType::String => actual == "String",
        PropType::Int => actual == "Int",
        PropType::Bool => actual == "Bool",
        PropType::Enum { .. } | PropType::List(_) => false,
    }
}

fn describe_value(value: &Value) -> String {
    match value {
        Value::Int(_) => "Int".to_string(),
        Value::Float(_) => "Float".to_string(),
        Value::Bool(_) => "Bool".to_string(),
        Value::Null => "null".to_string(),
        Value::String(_) => "String".to_string(),
        Value::Variable(path) => format!("a field '${path}'"),
        Value::Symbol(name) => format!("'{name}'"),
        Value::List(_) => "List".to_string(),
        Value::Object(_) => "an object".to_string(),
        Value::Expr(_) => "an expression".to_string(),
    }
}

enum FieldType<'a> {
    /// A direct store field.
    Known(&'a TypeRef),
    /// Not a field this checker can type. [`Ctx::lower_value`] reports it.
    Defer,
    /// A `for` binding or a dotted path, which has no source enum type here.
    Unchecked,
}

enum ItemCompat {
    Yes,
    /// The field's element type is `Any` or `Json`, so it is not rejected.
    Unknown,
    /// A type name. The caller wraps it in `[]` when the value was a list.
    No(String),
    /// An enum member the catalog does not list. Already a full phrase.
    Member(String),
}

/// `None` when the field is a compatible list, or its type is unchecked.
/// `Some` is the type to print after `found`.
fn list_prop_mismatch(item: &PropType, type_ref: &TypeRef, enums: &[HirEnumDef]) -> Option<String> {
    if is_unchecked_type(type_ref) && !matches!(type_ref, TypeRef::List(_, _)) {
        return None;
    }
    match type_ref {
        TypeRef::List(inner, _) => match item_compatible(item, inner, enums) {
            ItemCompat::Yes | ItemCompat::Unknown => None,
            ItemCompat::No(found) => Some(format!("[{found}]")),
            ItemCompat::Member(message) => Some(message),
        },
        other => Some(type_ref_label(other)),
    }
}

fn item_compatible(expected: &PropType, inner: &TypeRef, enums: &[HirEnumDef]) -> ItemCompat {
    if matches!(expected, PropType::Text) {
        return ItemCompat::Yes;
    }
    if is_unchecked_type(inner) {
        return ItemCompat::Unknown;
    }
    match expected {
        PropType::List(item) => match inner {
            TypeRef::List(nested, _) => match item_compatible(item, nested, enums) {
                ItemCompat::No(found) => ItemCompat::No(format!("[{found}]")),
                other => other,
            },
            _ => ItemCompat::No(type_ref_label(inner)),
        },
        PropType::Enum { variants } => match source_enum(enums, inner) {
            Some(def) => match members_outside(variants, &def.members) {
                None => ItemCompat::Yes,
                Some(outside) => ItemCompat::Member(enum_member_message(&def.name, &outside)),
            },
            None => ItemCompat::No(type_ref_label(inner)),
        },
        scalar => match scalar_name(inner) {
            Some(actual) if scalar_fits(scalar, actual) => ItemCompat::Yes,
            Some(actual) => ItemCompat::No(actual.to_string()),
            None => ItemCompat::No(type_ref_label(inner)),
        },
    }
}

fn source_enum<'a>(enums: &'a [HirEnumDef], type_ref: &TypeRef) -> Option<&'a HirEnumDef> {
    let TypeRef::Named(name, _) = type_ref else {
        return None;
    };
    enums.iter().find(|def| &def.name == name)
}

/// Members of the source enum that the catalog variants do not include, in
/// the source enum's declaration order. `None` when every member fits.
fn members_outside<'a>(variants: &[String], members: &'a [String]) -> Option<Vec<&'a str>> {
    let outside: Vec<&str> = members
        .iter()
        .filter(|member| !variants.iter().any(|variant| variant == *member))
        .map(String::as_str)
        .collect();
    if outside.is_empty() {
        None
    } else {
        Some(outside)
    }
}

fn enum_member_message(enum_name: &str, outside: &[&str]) -> String {
    match outside {
        [member] => format!("enum '{enum_name}' member '{member}'"),
        _ => {
            let names: Vec<String> = outside.iter().map(|member| format!("'{member}'")).collect();
            format!("enum '{enum_name}' members {}", english_and(&names))
        }
    }
}

fn english_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        _ => {
            let (last, rest) = items.split_last().unwrap();
            format!("{} and {last}", rest.join(", "))
        }
    }
}

fn is_unchecked_type(type_ref: &TypeRef) -> bool {
    match type_ref {
        TypeRef::Scalar(ScalarKind::Any | ScalarKind::Json, _) => true,
        TypeRef::Named(name, _) => matches!(name.as_str(), "Any" | "Json"),
        _ => false,
    }
}

fn type_ref_label(type_ref: &TypeRef) -> String {
    match type_ref {
        TypeRef::List(inner, _) => format!("[{}]", type_ref_label(inner)),
        TypeRef::Scalar(kind, _) => match kind {
            ScalarKind::String => "String",
            ScalarKind::Int => "Int",
            ScalarKind::Float => "Float",
            ScalarKind::Bool => "Bool",
            ScalarKind::Any => "Any",
            ScalarKind::Json => "Json",
        }
        .to_string(),
        TypeRef::Named(name, _) => name.clone(),
    }
}

fn scalar_name(type_ref: &TypeRef) -> Option<&'static str> {
    match type_ref {
        TypeRef::Scalar(ScalarKind::String, _) => Some("String"),
        TypeRef::Scalar(ScalarKind::Int, _) => Some("Int"),
        TypeRef::Scalar(ScalarKind::Float, _) => Some("Float"),
        TypeRef::Scalar(ScalarKind::Bool, _) => Some("Bool"),
        TypeRef::Named(name, _) => match name.as_str() {
            "String" => Some("String"),
            "Int" => Some("Int"),
            "Float" => Some("Float"),
            "Bool" => Some("Bool"),
            _ => None,
        },
        _ => None,
    }
}

fn item_in_scope(items: &[String], path: &str) -> bool {
    items
        .iter()
        .any(|item| path == item || path.starts_with(&format!("{item}.")))
}

fn state_var(path: &str) -> JsonValue {
    plain_var(&format!("state.{path}"))
}

fn plain_var(path: &str) -> JsonValue {
    let mut object = Map::new();
    object.insert("$var".to_string(), JsonValue::from(path));
    JsonValue::Object(object)
}
