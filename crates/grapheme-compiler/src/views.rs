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
    ConstDef, Definition, GlyphDef, NamedStyleDef, Program, ScalarKind, SourcePos, ThemeDef,
    ThemeToken, TypeRef, Value, ValueExpr, ViewDef, ViewElement,
};
use crate::catalog::{CatalogElement, ElementCatalog, PropType};
use crate::error::{GraphemeError, SpanGuard};
use crate::hir::{
    HirEnumDef, HirExecutable, HirExecutableKind, HirStore, HirStructDef, value_to_json,
};
use crate::stores::{find_field, rewrite_strings, split_path};
use crate::verifier::LintWarning;
use grapheme_artifact::{
    MirConst, MirNamedStyle, MirSpan, MirTheme, MirThemeToken, MirUiGlyph, MirView, MirViewBinding,
    MirViewFor, MirViewNode, MirViewParam,
};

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

pub(crate) struct UiLowering {
    pub views: Vec<MirView>,
    pub consts: Vec<MirConst>,
    pub themes: Vec<MirTheme>,
    pub named_styles: Vec<MirNamedStyle>,
}

pub(crate) fn lower_views(
    program: &Program,
    stores: &[HirStore],
    executables: &[HirExecutable],
    enums: &[HirEnumDef],
    structs: &[HirStructDef],
    catalog: &ElementCatalog,
) -> Result<UiLowering, GraphemeError> {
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
    let consts = collect_consts(program, enums)?;
    let themes = collect_themes(program, &consts)?;
    let view_defs: HashMap<&str, &ViewDef> =
        defs.iter().map(|def| (def.name.as_str(), *def)).collect();
    let style_defs = collect_styles(program, &view_defs, catalog)?;
    let named_styles = lower_named_styles(&style_defs, &consts, &themes, enums)?;
    let style_json: HashMap<&str, &JsonValue> = named_styles
        .iter()
        .map(|style| (style.name.as_str(), &style.style))
        .collect();
    let views = defs
        .iter()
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
                views: &view_defs,
                executables,
                enums,
                structs,
                consts: &consts,
                themes: &themes,
                styles: &style_json,
                catalog,
                preferred_theme: None,
            };
            ctx.check_view_decl()?;
            let params = ctx.lower_params()?;
            Ok(MirView {
                name: def.name.clone(),
                store: def.store.clone(),
                params,
                slots: def.slots.clone(),
                root: ctx.lower_element(&def.root, def.name.clone(), &[])?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(UiLowering {
        views,
        consts: consts
            .iter()
            .map(|item| MirConst {
                name: item.name.clone(),
                type_name: literal_type_name(&item.value).unwrap_or("None").to_string(),
                value: value_to_json(&item.value),
            })
            .collect(),
        themes: themes.iter().map(theme_to_mir).collect(),
        named_styles,
    })
}

fn is_bare_view_ref(element: &ViewElement, views: &HashMap<&str, &ViewDef>) -> bool {
    element.child_name.is_none()
        && element.content.is_none()
        && element.props.is_empty()
        && element.events.is_empty()
        && element.children.is_empty()
        && element.style.is_none()
        && element.style_ref.is_none()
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
    structs: &[HirStructDef],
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

    let view_defs: HashMap<&str, &ViewDef> = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::View(view) => Some((view.name.as_str(), view)),
            _ => None,
        })
        .collect();
    let consts = collect_consts(program, enums)?;
    let themes = collect_themes(program, &consts)?;
    let style_defs = collect_styles(program, &view_defs, catalog)?;
    let named_styles = lower_named_styles(&style_defs, &consts, &themes, enums)?;
    let style_json: HashMap<&str, &JsonValue> = named_styles
        .iter()
        .map(|style| (style.name.as_str(), &style.style))
        .collect();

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

        if let Some(theme) = &glyph.theme
            && !themes.iter().any(|item| &item.name == theme)
        {
            return Err(type_error(format!(
                "glyph '{}' uses theme '{theme}', which is not declared",
                glyph.name
            )));
        }

        let root_el = glyph.root.as_ref().ok_or_else(|| {
            type_error(format!(
                "glyph '{}' is missing its root element",
                glyph.name
            ))
        })?;

        let root_view = if is_bare_view_ref(root_el, &view_defs) {
            let referred = root_el.kind.as_str();
            match view_defs
                .get(referred)
                .and_then(|view| view.store.as_deref())
            {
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
                params: Vec::new(),
                slots: Vec::new(),
                root: root_el.clone(),
            };
            let ctx = Ctx {
                view: &synthetic,
                store: Some(store),
                views: &view_defs,
                executables,
                enums,
                structs,
                consts: &consts,
                themes: &themes,
                styles: &style_json,
                catalog,
                preferred_theme: glyph.theme.as_deref(),
            };
            let mir = MirView {
                name: glyph.name.clone(),
                store: Some(store_name.to_string()),
                params: Vec::new(),
                slots: Vec::new(),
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
            theme: glyph.theme.clone(),
        });
    }
    Ok(out)
}

struct Ctx<'a> {
    view: &'a ViewDef,
    store: Option<&'a HirStore>,
    views: &'a HashMap<&'a str, &'a ViewDef>,
    executables: &'a [HirExecutable],
    enums: &'a [HirEnumDef],
    structs: &'a [HirStructDef],
    consts: &'a [ConstDef],
    themes: &'a [ThemeDef],
    styles: &'a HashMap<&'a str, &'a JsonValue>,
    catalog: &'a ElementCatalog,
    /// Glyph `theme Name`, used when this view is the glyph's own tree.
    preferred_theme: Option<&'a str>,
}

#[derive(Clone)]
struct Bind {
    name: String,
    ty: Option<TypeRef>,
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
        items: &[Bind],
    ) -> Result<MirViewNode, GraphemeError> {
        let _span = element.span.map(SpanGuard::for_pos);
        if element.kind == "if" {
            return self.lower_if(element, key, items);
        }
        if element.kind == "for" {
            return self.lower_for(element, key, items);
        }
        if self.view.slots.iter().any(|slot| slot == &element.kind) {
            return self.lower_slot_hole(element, key);
        }
        let Some(prim) = self.catalog.element(&element.kind) else {
            if self.views.contains_key(element.kind.as_str()) {
                return self.lower_view_ref(element, key, items);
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
        if element.style.is_some() || element.style_ref.is_some() {
            let style = self.lower_merged_style(&key, element, items)?;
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
            slot: None,
            fills: None,
            span: node_span(element),
        })
    }

    fn lower_if(
        &self,
        element: &ViewElement,
        key: String,
        items: &[Bind],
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
            slot: None,
            fills: None,
            span: node_span(element),
        })
    }

    fn lower_for(
        &self,
        element: &ViewElement,
        key: String,
        items: &[Bind],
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
        let item_ty = self.repeat_item_type(&key, &repeat.source, items)?;
        inner.push(Bind {
            name: repeat.item.clone(),
            ty: item_ty,
        });
        if let Some(index) = &repeat.index {
            inner.push(Bind {
                name: index.clone(),
                ty: Some(TypeRef::Scalar(ScalarKind::Int)),
            });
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
            slot: None,
            fills: None,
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
        items: &[Bind],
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
        if items.iter().any(|item| item.name == name) {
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
        items: &[Bind],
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
                None if self.is_slot_hole(child) => child.kind.clone(),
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
        items: &[Bind],
    ) -> Result<MirViewNode, GraphemeError> {
        if element.content.is_some() {
            return Err(self.error(
                &key,
                format!(
                    "view '{}' takes named arguments, not positional content",
                    element.kind
                ),
            ));
        }
        if element.style.is_some() || element.style_ref.is_some() {
            return Err(self.error(
                &key,
                format!(
                    "view '{}' takes no style; put style on an element inside it",
                    element.kind
                ),
            ));
        }
        if !element.events.is_empty() {
            return Err(self.error(
                &key,
                format!("view '{}' takes no event bindings", element.kind),
            ));
        }
        let Some(callee) = self.views.get(element.kind.as_str()).copied() else {
            return Err(self.error(&key, format!("view '{}' is not declared", element.kind)));
        };
        if let Some(other) = callee.store.as_deref()
            && self.view.store.as_deref() != Some(other)
        {
            return Err(self.error(
                &key,
                format!(
                    "view '{}' is on state '{other}'; it can only be used from a view on the same state",
                    element.kind
                ),
            ));
        }
        let mut props = Map::new();
        let mut seen = HashSet::new();
        for (name, value) in &element.props {
            if !seen.insert(name.as_str()) {
                return Err(self.error(&key, format!("argument '{name}' is given more than once")));
            }
            let Some(param) = callee.params.iter().find(|param| &param.name == name) else {
                let names = callee
                    .params
                    .iter()
                    .map(|param| param.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(self.error(
                    &key,
                    format!(
                        "view '{}' has no parameter '{name}'; its parameters are: {names}",
                        element.kind
                    ),
                ));
            };
            self.ensure_type(&key, &param.type_ref, value, items, &param.name)?;
            props.insert(name.clone(), self.lower_value(&key, value, items)?);
        }
        for param in &callee.params {
            if props.contains_key(&param.name) {
                continue;
            }
            let Some(default) = &param.default else {
                return Err(self.error(
                    &key,
                    format!("view '{}' needs argument '{}'", element.kind, param.name),
                ));
            };
            props.insert(param.name.clone(), self.lower_value(&key, default, &[])?);
        }
        let mut filled = HashSet::new();
        let mut children = Vec::new();
        for child in &element.children {
            let Some(slot) = child.child_name.as_deref() else {
                return Err(self.error(
                    &key,
                    format!(
                        "view '{}' children fill slots by name; write `slotName: Element`",
                        element.kind
                    ),
                ));
            };
            if !callee.slots.iter().any(|declared| declared == slot) {
                return Err(self.error(
                    &key,
                    format!("view '{}' has no slot '{slot}'", element.kind),
                ));
            }
            if !filled.insert(slot) {
                return Err(self.error(&key, format!("slot '{slot}' is filled more than once")));
            }
            let mut node = self.lower_element(child, format!("{key}/{slot}"), items)?;
            node.fills = Some(slot.to_string());
            children.push(node);
        }
        for slot in &callee.slots {
            if !filled.contains(slot.as_str()) {
                return Err(self.error(
                    &key,
                    format!("view '{}' slot '{slot}' is not filled", element.kind),
                ));
            }
        }
        Ok(MirViewNode {
            prim: None,
            view: Some(element.kind.clone()),
            when: None,
            else_children: Vec::new(),
            repeat: None,
            key,
            role: None,
            props,
            events: BTreeMap::new(),
            children,
            slot: None,
            fills: None,
            span: node_span(element),
        })
    }

    fn lower_style(
        &self,
        key: &str,
        style: &crate::ast::ViewStyle,
        items: &[Bind],
    ) -> Result<JsonValue, GraphemeError> {
        crate::style::lower_style_block(
            style,
            |value| self.lower_value_raw(key, value, items),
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
        items: &[Bind],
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
        items: &[Bind],
    ) -> Result<(), GraphemeError> {
        match ty {
            PropType::Text => {
                if let Some(actual) = self.value_type(value, items)?
                    && matches!(
                        actual,
                        TypeRef::Optional(_) | TypeRef::Scalar(ScalarKind::None)
                    )
                {
                    return Err(self.error(
                        key,
                        format!(
                            "prop '{name}' expects String, found {}",
                            type_ref_label(&actual)
                        ),
                    ));
                }
                Ok(())
            }
            PropType::String | PropType::Int | PropType::Float | PropType::Bool => {
                if let Some(actual) = self.value_type(value, items)?
                    && matches!(
                        actual,
                        TypeRef::Optional(_) | TypeRef::Scalar(ScalarKind::None)
                    )
                {
                    return Err(self.prop_mismatch(key, name, ty, &type_ref_label(&actual)));
                }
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
        items: &[Bind],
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
        items: &[Bind],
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
    fn field_type<'b>(&'b self, path: &str, items: &[Bind]) -> FieldType<'b> {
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
        items: &[Bind],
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
        items: &[Bind],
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
        items: &[Bind],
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

    /// Lowers a prop or argument. `$field` still reads the store. Bare names read
    /// params, consts, theme keys and store fields. Theme refs keep `$light`
    /// until [`Self::lower_value`] strips it; style checking uses the raw form.
    fn lower_value(
        &self,
        key: &str,
        value: &Value,
        items: &[Bind],
    ) -> Result<JsonValue, GraphemeError> {
        let mut json = self.lower_value_raw(key, value, items)?;
        strip_light(&mut json);
        Ok(json)
    }

    fn lower_value_raw(
        &self,
        key: &str,
        value: &Value,
        items: &[Bind],
    ) -> Result<JsonValue, GraphemeError> {
        let mut json = match value {
            Value::Int(_)
            | Value::UInt(_)
            | Value::SizedInt { .. }
            | Value::Float(_)
            | Value::SizedFloat { .. }
            | Value::Bool(_)
            | Value::None
            | Value::String(_)
            | Value::Char(_) => value_to_json(value),
            Value::List(entries) => JsonValue::Array(
                entries
                    .iter()
                    .map(|entry| self.lower_value_raw(key, entry, items))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Tuple(entries) => {
                let mut args = Vec::with_capacity(entries.len());
                for entry in entries {
                    args.push(self.lower_value_raw(key, entry, items)?);
                }
                serde_json::json!({ "$expr": { "op": "tuple.from", "args": args } })
            }
            Value::Variant {
                enum_name,
                variant,
                payload,
            } => match payload {
                crate::ast::ValueVariantPayload::Unit => {
                    if self
                        .enums
                        .iter()
                        .any(|e| e.name == *enum_name && e.is_unit_only())
                    {
                        JsonValue::from(variant.clone())
                    } else {
                        serde_json::json!({
                            "$expr": { "op": "variant.unit", "args": [enum_name, variant] }
                        })
                    }
                }
                crate::ast::ValueVariantPayload::Tuple(elems) => {
                    let mut args = Vec::with_capacity(elems.len() + 2);
                    args.push(JsonValue::from(enum_name.clone()));
                    args.push(JsonValue::from(variant.clone()));
                    for elem in elems {
                        args.push(self.lower_value_raw(key, elem, items)?);
                    }
                    serde_json::json!({
                        "$expr": { "op": "variant.tuple", "args": args }
                    })
                }
                crate::ast::ValueVariantPayload::Record(fields) => {
                    let mut args = Vec::with_capacity(fields.len() * 2 + 2);
                    args.push(JsonValue::from(enum_name.clone()));
                    args.push(JsonValue::from(variant.clone()));
                    for (k, v) in fields {
                        args.push(JsonValue::from(k.clone()));
                        args.push(self.lower_value_raw(key, v, items)?);
                    }
                    serde_json::json!({
                        "$expr": { "op": "variant.record", "args": args }
                    })
                }
            },
            Value::Map { entries, .. } => {
                let mut args = Vec::with_capacity(entries.len() * 2);
                for (k, v) in entries {
                    args.push(self.lower_value_raw(key, k, items)?);
                    args.push(self.lower_value_raw(key, v, items)?);
                }
                serde_json::json!({ "$expr": { "op": "map.from", "args": args } })
            }
            Value::Set {
                items: set_items, ..
            } => {
                let mut args = Vec::with_capacity(set_items.len());
                for item in set_items {
                    args.push(self.lower_value_raw(key, item, items)?);
                }
                serde_json::json!({ "$expr": { "op": "set.from", "args": args } })
            }
            Value::Object(fields) => {
                let mut object = Map::new();
                for (name, entry) in fields {
                    object.insert(name.clone(), self.lower_value_raw(key, entry, items)?);
                }
                JsonValue::Object(object)
            }
            Value::Variable(path) => self.lower_dollar(key, path, items)?,
            Value::Symbol(name) => self.lower_bare(key, name, items)?,
            Value::Path(path) => self.lower_path(key, path, items)?,
            Value::Expr(expr) => self.lower_expr(key, expr, items)?,
            Value::Length(_) => {
                return Err(self.error(key, "a length is only valid in style".to_string()));
            }
        };
        rewrite_strings(&mut json, &mut |text| {
            self.rewrite_interpolation(text, items)
                .map_err(|message| self.error(key, message))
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

    fn rewrite_interpolation(&self, s: &str, items: &[Bind]) -> Result<String, String> {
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
            JsonValue::Object(map) if map.contains_key("$theme") => self.theme_static_type(map),
            JsonValue::Object(map) if map.len() == 1 => {
                let path = map.get("$var")?.as_str()?;
                if let Some(path) = path.strip_prefix("state.") {
                    if path.contains('.') {
                        return None;
                    }
                    return scalar_name(&find_field(self.store?, path)?.type_ref);
                }
                if path.contains('.') {
                    return None;
                }
                self.view
                    .params
                    .iter()
                    .find(|param| param.name == path)
                    .and_then(|param| scalar_name(&param.type_ref))
            }
            _ => None,
        }
    }

    fn theme_static_type(&self, map: &Map<String, JsonValue>) -> Option<&'static str> {
        if let Some(light) = map.get("$light") {
            return self.static_type(light);
        }
        let theme = map.get("$theme")?.as_str()?;
        let key = map.get("$key")?.as_str()?;
        let token = self
            .themes
            .iter()
            .find(|item| item.name == theme)?
            .tokens
            .iter()
            .find(|token| token.name == key)?;
        literal_type_name(&token.value)
    }

    fn check_view_decl(&self) -> Result<(), GraphemeError> {
        let mut slots = HashSet::new();
        for slot in &self.view.slots {
            if !slots.insert(slot.as_str()) {
                return Err(self.decl(format!("slot '{slot}' is declared more than once")));
            }
            if self.view.params.iter().any(|param| &param.name == slot) {
                return Err(self.decl(format!("slot '{slot}' has the same name as a parameter")));
            }
            if self.catalog.element(slot).is_some() || self.views.contains_key(slot.as_str()) {
                return Err(self.decl(format!(
                    "slot '{slot}' has the same name as an element or view"
                )));
            }
        }
        for param in &self.view.params {
            self.require_known_type(&param.type_ref, &param.name)?;
            if self
                .store
                .is_some_and(|store| find_field(store, &param.name).is_some())
            {
                return Err(self.decl(format!(
                    "parameter '{}' has the same name as a field of the store",
                    param.name
                )));
            }
            if self.consts.iter().any(|item| item.name == param.name)
                || self.theme_key_owners(&param.name).len() == 1 && self.preferred_theme.is_none()
                || self
                    .preferred_theme
                    .is_some_and(|theme| self.theme_has(theme, &param.name))
            {
                return Err(self.decl(format!(
                    "parameter '{}' has the same name as a const or theme key",
                    param.name
                )));
            }
            if let Some(default) = &param.default {
                self.ensure_type(&self.view.name, &param.type_ref, default, &[], &param.name)?;
            }
        }
        let mut placed = HashSet::new();
        self.walk_placements(&self.view.root, &mut placed)?;
        for slot in &self.view.slots {
            if !placed.contains(slot) {
                return Err(self.decl(format!("declares slot '{slot}' but never places it")));
            }
        }
        Ok(())
    }

    fn walk_placements(
        &self,
        element: &ViewElement,
        placed: &mut HashSet<String>,
    ) -> Result<(), GraphemeError> {
        if self.view.slots.iter().any(|slot| slot == &element.kind) {
            if !is_bare_hole(element) {
                return Err(self.decl(format!(
                    "slot '{}' is placed by its bare name",
                    element.kind
                )));
            }
            if !placed.insert(element.kind.clone()) {
                return Err(self.decl(format!("places slot '{}' more than once", element.kind)));
            }
        }
        for child in element.children.iter().chain(element.else_children.iter()) {
            self.walk_placements(child, placed)?;
        }
        Ok(())
    }

    fn lower_params(&self) -> Result<Vec<MirViewParam>, GraphemeError> {
        self.view
            .params
            .iter()
            .map(|param| {
                let default = param
                    .default
                    .as_ref()
                    .map(|value| self.lower_value(&self.view.name, value, &[]))
                    .transpose()?;
                Ok(MirViewParam {
                    name: param.name.clone(),
                    type_name: type_ref_label(&param.type_ref),
                    default,
                })
            })
            .collect()
    }

    fn lower_merged_style(
        &self,
        key: &str,
        element: &ViewElement,
        items: &[Bind],
    ) -> Result<JsonValue, GraphemeError> {
        let mut base = Map::new();
        if let Some(name) = &element.style_ref {
            let Some(style) = self.styles.get(name.as_str()) else {
                return Err(self.error(key, format!("style '{name}' is not declared")));
            };
            if let Some(object) = style.as_object() {
                base = object.clone();
            }
        }
        if let Some(style) = &element.style {
            let inline = self.lower_style(key, style, items)?;
            if let Some(object) = inline.as_object() {
                crate::style::merge_style(&mut base, object.clone());
            }
        }
        Ok(JsonValue::Object(base))
    }

    fn is_slot_hole(&self, element: &ViewElement) -> bool {
        self.view.slots.iter().any(|slot| slot == &element.kind) && is_bare_hole(element)
    }

    fn lower_slot_hole(
        &self,
        element: &ViewElement,
        key: String,
    ) -> Result<MirViewNode, GraphemeError> {
        if !is_bare_hole(element) {
            return Err(self.error(
                &key,
                format!("slot '{}' is placed by its bare name", element.kind),
            ));
        }
        Ok(MirViewNode {
            prim: None,
            view: None,
            when: None,
            else_children: Vec::new(),
            repeat: None,
            key,
            role: None,
            props: Map::new(),
            events: BTreeMap::new(),
            children: Vec::new(),
            slot: Some(element.kind.clone()),
            fills: None,
            span: node_span(element),
        })
    }

    fn repeat_item_type(
        &self,
        key: &str,
        source: &Value,
        items: &[Bind],
    ) -> Result<Option<TypeRef>, GraphemeError> {
        match self.value_type(source, items)? {
            Some(TypeRef::List(inner)) => Ok(Some(*inner)),
            Some(ty) if is_unchecked_type(&ty) => Ok(None),
            Some(ty) => Err(self.error(
                key,
                format!("for source must be a list, found {}", type_ref_label(&ty)),
            )),
            None => Ok(None),
        }
    }

    fn ensure_type(
        &self,
        key: &str,
        expected: &TypeRef,
        value: &Value,
        items: &[Bind],
        what: &str,
    ) -> Result<(), GraphemeError> {
        match self.value_type(value, items)? {
            Some(actual) if !types_compatible(expected, &actual) => Err(self.error(
                key,
                format!(
                    "'{what}' expects {}, found {}",
                    type_ref_label(expected),
                    type_ref_label(&actual)
                ),
            )),
            Some(_) => Ok(()),
            None => match value {
                Value::Symbol(name) if symbol_fits(self.enums, name, expected) => Ok(()),
                Value::Symbol(name)
                    if !matches!(expected, TypeRef::Named(_) | TypeRef::Optional(_)) =>
                {
                    Err(self.error(
                        key,
                        format!(
                            "'{what}' expects {}, found '{name}'",
                            type_ref_label(expected)
                        ),
                    ))
                }
                Value::Expr(_) => Ok(()),
                _ => Ok(()),
            },
        }
    }

    fn value_type(&self, value: &Value, items: &[Bind]) -> Result<Option<TypeRef>, GraphemeError> {
        match value {
            Value::Int(_) => Ok(Some(TypeRef::Scalar(ScalarKind::Int))),
            Value::UInt(_) => Ok(Some(TypeRef::Scalar(ScalarKind::U64))),
            Value::SizedInt { kind, .. } => Ok(Some(TypeRef::Scalar(*kind))),
            Value::Float(_) => Ok(Some(TypeRef::Scalar(ScalarKind::Float))),
            Value::SizedFloat { kind, .. } => Ok(Some(TypeRef::Scalar(*kind))),
            Value::Bool(_) => Ok(Some(TypeRef::Scalar(ScalarKind::Bool))),
            Value::String(_) => Ok(Some(TypeRef::Scalar(ScalarKind::String))),
            Value::Char(_) => Ok(Some(TypeRef::Scalar(ScalarKind::Char))),
            Value::None => Ok(Some(TypeRef::Scalar(ScalarKind::None))),
            Value::Symbol(name) => self.bare_type(name, items),
            Value::Path(path) => self.path_type(path, items),
            Value::Variable(path) => self.dollar_type(path, items),
            Value::List(entries) => {
                let mut element = None;
                for entry in entries {
                    if let Some(ty) = self.value_type(entry, items)? {
                        element = Some(match element {
                            None => ty,
                            Some(current) if types_compatible(&current, &ty) => current,
                            Some(_) => TypeRef::Scalar(ScalarKind::Any),
                        });
                    }
                }
                Ok(Some(TypeRef::List(Box::new(
                    element.unwrap_or(TypeRef::Scalar(ScalarKind::Any)),
                ))))
            }
            Value::Tuple(entries) => {
                let mut elem_tys = Vec::with_capacity(entries.len());
                for entry in entries {
                    elem_tys.push(
                        self.value_type(entry, items)?
                            .unwrap_or(TypeRef::Scalar(ScalarKind::Any)),
                    );
                }
                Ok(Some(TypeRef::Tuple(elem_tys)))
            }
            Value::Variant { enum_name, .. } => Ok(Some(TypeRef::Named(enum_name.clone()))),
            Value::Map { .. }
            | Value::Set { .. }
            | Value::Object(_)
            | Value::Expr(_)
            | Value::Length(_) => Ok(None),
        }
    }

    fn bare_type(&self, name: &str, items: &[Bind]) -> Result<Option<TypeRef>, GraphemeError> {
        if let Some(bind) = items.iter().find(|bind| bind.name == name) {
            return Ok(bind.ty.clone());
        }
        if let Some(param) = self.view.params.iter().find(|param| param.name == name) {
            return Ok(Some(param.type_ref.clone()));
        }
        let as_const = self.consts.iter().find(|item| item.name == name);
        let as_field = self
            .store
            .and_then(|store| find_field(store, name))
            .map(|field| &field.type_ref);
        let themes = self.theme_key_owners(name);
        let as_enum = self.is_enum_member(name);
        if as_enum && as_const.is_none() && as_field.is_none() && themes.is_empty() {
            return Ok(None);
        }
        let hits = [
            as_const.is_some(),
            as_field.is_some(),
            !themes.is_empty(),
            as_enum,
        ]
        .into_iter()
        .filter(|hit| *hit)
        .count();
        if hits > 1 {
            return Err(self.error(
                name,
                format!("'{name}' is ambiguous; qualify a theme key as 'Theme.{name}'"),
            ));
        }
        if let Some(item) = as_const {
            return Ok(literal_type(&item.value));
        }
        if let Some(ty) = as_field {
            return Ok(Some(ty.clone()));
        }
        if let Some(token) = self.unique_token(name) {
            return Ok(literal_type(&token.value));
        }
        Ok(None)
    }

    fn path_type(&self, path: &str, items: &[Bind]) -> Result<Option<TypeRef>, GraphemeError> {
        let (head, rest) = split_path(path);
        let Some(rest) = rest else {
            return self.bare_type(head, items);
        };
        if self.themes.iter().any(|theme| theme.name == head) {
            let token = self.theme_token(head, rest)?;
            return Ok(literal_type(&token.value));
        }
        let Some(base) = self.bare_type(head, items)? else {
            return Ok(None);
        };
        Ok(Some(self.project(path, &base, rest)?))
    }

    fn dollar_type(&self, path: &str, items: &[Bind]) -> Result<Option<TypeRef>, GraphemeError> {
        let (head, rest) = split_path(path);
        if item_in_scope(items, head) {
            let Some(base) = items
                .iter()
                .find(|bind| bind.name == head)
                .and_then(|b| b.ty.clone())
            else {
                return Ok(None);
            };
            return match rest {
                Some(rest) => Ok(Some(self.project(path, &base, rest)?)),
                None => Ok(Some(base)),
            };
        }
        let Some(store) = self.store else {
            return Ok(None);
        };
        let Some(field) = find_field(store, head) else {
            return Ok(None);
        };
        match rest {
            Some(rest) => Ok(Some(self.project(path, &field.type_ref, rest)?)),
            None => Ok(Some(field.type_ref.clone())),
        }
    }

    fn project(&self, path: &str, ty: &TypeRef, rest: &str) -> Result<TypeRef, GraphemeError> {
        if is_unchecked_type(ty) {
            return Ok(ty.clone());
        }
        let (field, more) = split_path(rest);
        let next = match ty {
            TypeRef::Named(name) => {
                let Some(record) = self.structs.iter().find(|item| &item.name == name) else {
                    return Err(self.error(
                        path,
                        format!("cannot read '{field}' on {}", type_ref_label(ty)),
                    ));
                };
                let Some(found) = record.fields.iter().find(|item| item.name == field) else {
                    return Err(self.error(path, format!("'{name}' has no field '{field}'")));
                };
                if found.optional {
                    match &found.type_ref {
                        TypeRef::Optional(_) | TypeRef::Scalar(ScalarKind::None) => {
                            found.type_ref.clone()
                        }
                        other => TypeRef::Optional(Box::new(other.clone())),
                    }
                } else {
                    found.type_ref.clone()
                }
            }
            _ => {
                return Err(self.error(
                    path,
                    format!("cannot read '{field}' on {}", type_ref_label(ty)),
                ));
            }
        };
        match more {
            Some(more) => self.project(path, &next, more),
            None => Ok(next),
        }
    }

    fn lower_dollar(
        &self,
        key: &str,
        path: &str,
        items: &[Bind],
    ) -> Result<JsonValue, GraphemeError> {
        let (head, _) = split_path(path);
        if self.themes.iter().any(|theme| theme.name == head) {
            return Err(self.error(
                key,
                format!("'${path}' uses '$' for a theme; write '{path}'"),
            ));
        }
        if self.consts.iter().any(|item| item.name == head) && !path.contains('.') {
            return Err(self.error(
                key,
                format!("'${path}' uses '$' for a const; write '{path}'"),
            ));
        }
        if !path.contains('.')
            && !self.theme_key_owners(head).is_empty()
            && self
                .store
                .and_then(|store| find_field(store, head))
                .is_none()
            && !item_in_scope(items, head)
        {
            return Err(self.error(
                key,
                format!("'${path}' uses '$' for a theme key; write '{path}' or 'Theme.{path}'"),
            ));
        }
        if item_in_scope(items, path) {
            return Ok(plain_var(path));
        }
        self.field_path(path)
            .map(|path| state_var(&path))
            .map_err(|message| self.error(key, message))
    }

    fn lower_bare(
        &self,
        key: &str,
        name: &str,
        items: &[Bind],
    ) -> Result<JsonValue, GraphemeError> {
        if item_in_scope(items, name) {
            return Ok(plain_var(name));
        }
        if self.view.params.iter().any(|param| param.name == name) {
            return Ok(plain_var(name));
        }
        let as_const = self.consts.iter().find(|item| item.name == name);
        let as_field = self.store.and_then(|store| find_field(store, name));
        let themes = self.theme_key_owners(name);
        let as_enum = self.is_enum_member(name);
        if as_enum && as_const.is_none() && as_field.is_none() && themes.is_empty() {
            return Ok(symbol_json(name));
        }
        let mut kinds = Vec::new();
        if as_const.is_some() {
            kinds.push("const");
        }
        if as_field.is_some() {
            kinds.push("store field");
        }
        if !themes.is_empty() {
            kinds.push("theme key");
        }
        if as_enum {
            kinds.push("enum member");
        }
        if kinds.len() > 1 {
            return Err(self.error(
                key,
                format!(
                    "'{name}' is ambiguous ({}); qualify a theme key as 'Theme.{name}'",
                    kinds.join(", ")
                ),
            ));
        }
        if let Some(item) = as_const {
            return Ok(value_to_json(&item.value));
        }
        if themes.len() > 1 {
            let names = themes
                .iter()
                .map(|theme| format!("{}.{}", theme.name, name))
                .collect::<Vec<_>>()
                .join(" or ");
            return Err(self.error(
                key,
                format!("theme key '{name}' is ambiguous; write {names}"),
            ));
        }
        if let Some(theme) = themes.first() {
            let token = theme
                .tokens
                .iter()
                .find(|token| token.name == name)
                .expect("owner has key");
            return Ok(theme_ref_json(theme, token));
        }
        if as_field.is_some() {
            return Ok(state_var(name));
        }
        Ok(symbol_json(name))
    }

    fn lower_path(
        &self,
        key: &str,
        path: &str,
        items: &[Bind],
    ) -> Result<JsonValue, GraphemeError> {
        let (head, rest) = split_path(path);
        let Some(rest) = rest else {
            return self.lower_bare(key, head, items);
        };
        if let Some(theme) = self.themes.iter().find(|theme| theme.name == head) {
            if rest.contains('.') {
                return Err(self.error(key, format!("theme '{head}' has no nested key '{rest}'")));
            }
            let token = self
                .theme_token(head, rest)
                .map_err(|err| self.error(key, err.to_string()))?;
            return Ok(theme_ref_json(theme, token));
        }
        if item_in_scope(items, head) || self.view.params.iter().any(|param| param.name == head) {
            if let Some(ty) = self.bare_type(head, items)? {
                self.project(path, &ty, rest)?;
            }
            return Ok(plain_var(path));
        }
        if self
            .store
            .and_then(|store| find_field(store, head))
            .is_some()
        {
            if let Some(ty) = self.bare_type(head, items)? {
                self.project(path, &ty, rest)?;
            }
            return Ok(state_var(path));
        }
        Err(self.error(key, format!("'{path}' is not in scope")))
    }

    fn lower_expr(
        &self,
        key: &str,
        expr: &ValueExpr,
        items: &[Bind],
    ) -> Result<JsonValue, GraphemeError> {
        let operand = |value: &Value| -> Result<JsonValue, GraphemeError> {
            match value {
                Value::Symbol(name)
                    if self.bare_type(name, items)?.is_none()
                        && !item_in_scope(items, name)
                        && self.view.params.iter().all(|param| param.name != *name) =>
                {
                    Ok(JsonValue::from(name.clone()))
                }
                other => self.lower_value_raw(key, other, items),
            }
        };
        let (op, args) = match expr {
            ValueExpr::Unary(op, value) => (op.as_str(), vec![operand(value)?]),
            ValueExpr::Binary(op, left, right) => {
                (op.as_str(), vec![operand(left)?, operand(right)?])
            }
            ValueExpr::Cast { expr, target_ty } => (
                "cast",
                vec![
                    operand(expr)?,
                    JsonValue::from(crate::types::type_ref_label(target_ty)),
                ],
            ),
            ValueExpr::If(cond, then_value, else_value) => (
                "if",
                vec![operand(cond)?, operand(then_value)?, operand(else_value)?],
            ),
            ValueExpr::TupleIndex { tuple, index } => {
                ("tuple.get", vec![operand(tuple)?, JsonValue::from(*index)])
            }
            ValueExpr::MethodCall {
                receiver,
                method,
                args,
            } => {
                if let Value::Symbol(ns) = receiver.as_ref()
                    && matches!(ns.as_str(), "char" | "bytes" | "str")
                    && self.bare_type(ns, items)?.is_none()
                    && !item_in_scope(items, ns)
                    && self.view.params.iter().all(|param| param.name != *ns)
                {
                    let mut lowered = Vec::with_capacity(args.len());
                    for arg in args {
                        lowered.push(operand(arg)?);
                    }
                    return Ok(serde_json::json!({
                        "$expr": { "op": format!("{ns}.{method}"), "args": lowered }
                    }));
                }
                let mut lowered = Vec::with_capacity(args.len() + 2);
                lowered.push(operand(receiver)?);
                lowered.push(JsonValue::from(method.clone()));
                for arg in args {
                    lowered.push(operand(arg)?);
                }
                ("method", lowered)
            }
        };
        Ok(serde_json::json!({ "$expr": { "op": op, "args": args } }))
    }

    fn require_known_type(&self, ty: &TypeRef, what: &str) -> Result<(), GraphemeError> {
        match ty {
            TypeRef::Scalar(_) => Ok(()),
            TypeRef::List(inner)
            | TypeRef::Optional(inner)
            | TypeRef::Id(inner)
            | TypeRef::Ref(inner) => self.require_known_type(inner, what),
            TypeRef::Generic { args, .. } => {
                for arg in args {
                    self.require_known_type(arg, what)?;
                }
                Ok(())
            }
            TypeRef::Tuple(elems) => {
                for elem in elems {
                    self.require_known_type(elem, what)?;
                }
                Ok(())
            }
            TypeRef::Map(k, v) => {
                self.require_known_type(k, what)?;
                self.require_known_type(v, what)?;
                crate::types::validate_type_ref_keyability(ty, &|name| {
                    self.enums
                        .iter()
                        .any(|e| e.name == name && e.is_unit_only())
                })
                .map_err(|msg| self.decl(msg))
            }
            TypeRef::Set(elem) => {
                self.require_known_type(elem, what)?;
                crate::types::validate_type_ref_keyability(ty, &|name| {
                    self.enums
                        .iter()
                        .any(|e| e.name == name && e.is_unit_only())
                })
                .map_err(|msg| self.decl(msg))
            }
            TypeRef::Named(name) => {
                if self.structs.iter().any(|item| &item.name == name)
                    || self.enums.iter().any(|item| &item.name == name)
                    || matches!(
                        name.as_str(),
                        "String" | "Int" | "Float" | "Bool" | "None" | "Any" | "Json"
                    )
                {
                    Ok(())
                } else {
                    Err(self.decl(format!("parameter '{what}' has unknown type '{name}'")))
                }
            }
        }
    }

    fn theme_key_owners(&self, key: &str) -> Vec<&ThemeDef> {
        if let Some(name) = self.preferred_theme
            && self.theme_has(name, key)
        {
            return self
                .themes
                .iter()
                .filter(|theme| theme.name == name)
                .collect();
        }
        self.themes
            .iter()
            .filter(|theme| self.theme_has(&theme.name, key))
            .collect()
    }

    fn theme_has(&self, theme: &str, key: &str) -> bool {
        self.themes
            .iter()
            .any(|item| item.name == theme && item.tokens.iter().any(|token| token.name == key))
    }

    fn unique_token(&self, key: &str) -> Option<&ThemeToken> {
        let owners = self.theme_key_owners(key);
        if owners.len() != 1 {
            return None;
        }
        owners[0].tokens.iter().find(|token| token.name == key)
    }

    fn theme_token(&self, theme: &str, key: &str) -> Result<&ThemeToken, GraphemeError> {
        let Some(found) = self.themes.iter().find(|item| item.name == theme) else {
            return Err(type_error(format!("theme '{theme}' is not declared")));
        };
        found
            .tokens
            .iter()
            .find(|token| token.name == key)
            .ok_or_else(|| type_error(format!("theme '{theme}' has no key '{key}'")))
    }

    fn is_enum_member(&self, name: &str) -> bool {
        self.enums
            .iter()
            .any(|item| item.members.iter().any(|member| member == name))
    }

    fn decl(&self, message: String) -> GraphemeError {
        type_error(format!("view '{}': {message}", self.view.name))
    }
}

fn is_bare_hole(element: &ViewElement) -> bool {
    element.content.is_none()
        && element.props.is_empty()
        && element.events.is_empty()
        && element.children.is_empty()
        && element.else_children.is_empty()
        && element.style.is_none()
        && element.style_ref.is_none()
        && element.condition.is_none()
        && element.repeat.is_none()
}

fn symbol_json(name: &str) -> JsonValue {
    let mut object = Map::new();
    object.insert("$symbol".to_string(), JsonValue::from(name));
    JsonValue::Object(object)
}

fn theme_ref_json(theme: &ThemeDef, token: &ThemeToken) -> JsonValue {
    serde_json::json!({
        "$theme": theme.name,
        "$key": token.name,
        "$light": value_to_json(&token.value),
    })
}

fn strip_light(value: &mut JsonValue) {
    match value {
        JsonValue::Array(items) => items.iter_mut().for_each(strip_light),
        JsonValue::Object(map) => {
            if map.contains_key("$theme") {
                map.remove("$light");
            }
            for nested in map.values_mut() {
                strip_light(nested);
            }
        }
        _ => {}
    }
}

fn literal_type(value: &Value) -> Option<TypeRef> {
    match value {
        Value::Int(_) => Some(TypeRef::Scalar(ScalarKind::Int)),
        Value::Float(_) => Some(TypeRef::Scalar(ScalarKind::Float)),
        Value::String(_) => Some(TypeRef::Scalar(ScalarKind::String)),
        Value::Char(_) => Some(TypeRef::Scalar(ScalarKind::Char)),
        Value::Bool(_) => Some(TypeRef::Scalar(ScalarKind::Bool)),
        Value::None => Some(TypeRef::Scalar(ScalarKind::None)),
        _ => None,
    }
}

fn literal_type_name(value: &Value) -> Option<&'static str> {
    match value {
        Value::Int(_) => Some("Int"),
        Value::Float(_) => Some("Float"),
        Value::String(_) => Some("String"),
        Value::Char(_) => Some("Char"),
        Value::Bool(_) => Some("Bool"),
        Value::None => Some("None"),
        _ => None,
    }
}

fn types_compatible(expected: &TypeRef, actual: &TypeRef) -> bool {
    crate::types::is_assignable(
        &crate::types::Type::from_type_ref(actual),
        &crate::types::Type::from_type_ref(expected),
    )
}

fn symbol_fits(enums: &[HirEnumDef], name: &str, expected: &TypeRef) -> bool {
    let type_name = match expected {
        TypeRef::Named(name) => name,
        TypeRef::Optional(inner) => match inner.as_ref() {
            TypeRef::Named(name) => name,
            _ => return false,
        },
        _ => return false,
    };
    enums
        .iter()
        .any(|item| &item.name == type_name && item.members.iter().any(|member| member == name))
}

fn collect_consts(program: &Program, enums: &[HirEnumDef]) -> Result<Vec<ConstDef>, GraphemeError> {
    let mut consts = Vec::new();
    for def in &program.definitions {
        let Definition::Const(item) = def else {
            continue;
        };
        if consts.iter().any(|seen: &ConstDef| seen.name == item.name) {
            return Err(type_error(format!(
                "const '{}' is declared more than once",
                item.name
            )));
        }
        if literal_type(&item.value).is_none() {
            return Err(type_error(format!(
                "const '{}' must be a literal",
                item.name
            )));
        }
        if enums
            .iter()
            .any(|enum_def| enum_def.members.iter().any(|member| member == &item.name))
        {
            return Err(type_error(format!(
                "const '{}' has the same name as an enum member",
                item.name
            )));
        }
        consts.push(item.clone());
    }
    Ok(consts)
}

fn collect_themes(program: &Program, consts: &[ConstDef]) -> Result<Vec<ThemeDef>, GraphemeError> {
    let mut themes = Vec::new();
    for def in &program.definitions {
        let Definition::Theme(theme) = def else {
            continue;
        };
        if themes.iter().any(|seen: &ThemeDef| seen.name == theme.name) {
            return Err(type_error(format!(
                "theme '{}' is declared more than once",
                theme.name
            )));
        }
        if consts.iter().any(|item| item.name == theme.name) {
            return Err(type_error(format!(
                "theme '{}' has the same name as const '{}'",
                theme.name, theme.name
            )));
        }
        if theme.tokens.is_empty() {
            return Err(type_error(format!("theme '{}' has no tokens", theme.name)));
        }
        for token in &theme.tokens {
            let Some(base) = literal_type(&token.value) else {
                return Err(type_error(format!(
                    "theme '{}' token '{}' must be a literal",
                    theme.name, token.name
                )));
            };
            if let Some(dark) = &token.dark {
                let Some(dark_ty) = literal_type(dark) else {
                    return Err(type_error(format!(
                        "theme '{}' dark token '{}' must be a literal",
                        theme.name, token.name
                    )));
                };
                if !types_compatible(&base, &dark_ty) {
                    return Err(type_error(format!(
                        "theme '{}' dark token '{}' expects {}, found {}",
                        theme.name,
                        token.name,
                        type_ref_label(&base),
                        type_ref_label(&dark_ty)
                    )));
                }
            }
        }
        themes.push(theme.clone());
    }
    Ok(themes)
}

fn collect_styles<'a>(
    program: &'a Program,
    views: &HashMap<&str, &ViewDef>,
    catalog: &ElementCatalog,
) -> Result<Vec<&'a NamedStyleDef>, GraphemeError> {
    let mut styles = Vec::new();
    for def in &program.definitions {
        let Definition::NamedStyle(style) = def else {
            continue;
        };
        if styles
            .iter()
            .any(|seen: &&NamedStyleDef| seen.name == style.name)
        {
            return Err(type_error(format!(
                "style '{}' is declared more than once",
                style.name
            )));
        }
        if views.contains_key(style.name.as_str()) || catalog.element(&style.name).is_some() {
            return Err(type_error(format!(
                "style '{}' has the same name as a view or element",
                style.name
            )));
        }
        styles.push(style);
    }
    Ok(styles)
}

fn lower_named_styles(
    styles: &[&NamedStyleDef],
    consts: &[ConstDef],
    themes: &[ThemeDef],
    enums: &[HirEnumDef],
) -> Result<Vec<MirNamedStyle>, GraphemeError> {
    let _ = enums;
    styles
        .iter()
        .map(|style| {
            let lowered = crate::style::lower_style_block(
                &style.style,
                |value| closed_value(value, consts, themes),
                |_| None,
            )
            .map_err(|err| match err {
                crate::style::StyleError::Style(message) => {
                    type_error(format!("style '{}': {message}", style.name))
                }
                crate::style::StyleError::Value(err) => err,
            })?;
            Ok(MirNamedStyle {
                name: style.name.clone(),
                style: lowered,
            })
        })
        .collect()
}

fn closed_value(
    value: &Value,
    consts: &[ConstDef],
    themes: &[ThemeDef],
) -> Result<JsonValue, GraphemeError> {
    match value {
        Value::Int(_)
        | Value::UInt(_)
        | Value::SizedInt { .. }
        | Value::Float(_)
        | Value::SizedFloat { .. }
        | Value::Bool(_)
        | Value::None
        | Value::String(_)
        | Value::Char(_) => Ok(value_to_json(value)),
        Value::List(entries) => Ok(JsonValue::Array(
            entries
                .iter()
                .map(|entry| closed_value(entry, consts, themes))
                .collect::<Result<_, _>>()?,
        )),
        Value::Tuple(entries) => {
            let mut args = Vec::with_capacity(entries.len());
            for entry in entries {
                args.push(closed_value(entry, consts, themes)?);
            }
            Ok(serde_json::json!({ "$expr": { "op": "tuple.from", "args": args } }))
        }
        Value::Variant {
            enum_name,
            variant,
            payload,
        } => match payload {
            crate::ast::ValueVariantPayload::Unit => Ok(serde_json::json!({
                "$expr": { "op": "variant.unit", "args": [enum_name, variant] }
            })),
            crate::ast::ValueVariantPayload::Tuple(elems) => {
                let mut args = Vec::with_capacity(elems.len() + 2);
                args.push(JsonValue::from(enum_name.clone()));
                args.push(JsonValue::from(variant.clone()));
                for elem in elems {
                    args.push(closed_value(elem, consts, themes)?);
                }
                Ok(serde_json::json!({ "$expr": { "op": "variant.tuple", "args": args } }))
            }
            crate::ast::ValueVariantPayload::Record(fields) => {
                let mut args = Vec::with_capacity(fields.len() * 2 + 2);
                args.push(JsonValue::from(enum_name.clone()));
                args.push(JsonValue::from(variant.clone()));
                for (k, v) in fields {
                    args.push(JsonValue::from(k.clone()));
                    args.push(closed_value(v, consts, themes)?);
                }
                Ok(serde_json::json!({ "$expr": { "op": "variant.record", "args": args } }))
            }
        },
        Value::Map { entries, .. } => {
            let mut args = Vec::with_capacity(entries.len() * 2);
            for (k, v) in entries {
                args.push(closed_value(k, consts, themes)?);
                args.push(closed_value(v, consts, themes)?);
            }
            Ok(serde_json::json!({ "$expr": { "op": "map.from", "args": args } }))
        }
        Value::Set { items, .. } => {
            let mut args = Vec::with_capacity(items.len());
            for item in items {
                args.push(closed_value(item, consts, themes)?);
            }
            Ok(serde_json::json!({ "$expr": { "op": "set.from", "args": args } }))
        }
        Value::Object(fields) => {
            let mut object = Map::new();
            for (name, entry) in fields {
                object.insert(name.clone(), closed_value(entry, consts, themes)?);
            }
            Ok(JsonValue::Object(object))
        }
        Value::Symbol(name) => {
            if let Some(item) = consts.iter().find(|item| &item.name == name) {
                return Ok(value_to_json(&item.value));
            }
            let owners: Vec<&ThemeDef> = themes
                .iter()
                .filter(|theme| theme.tokens.iter().any(|token| &token.name == name))
                .collect();
            if owners.len() > 1 {
                return Err(type_error(format!(
                    "theme key '{name}' is ambiguous; write Theme.{name}"
                )));
            }
            if let Some(theme) = owners.first() {
                let token = theme
                    .tokens
                    .iter()
                    .find(|token| &token.name == name)
                    .expect("owner has key");
                return Ok(theme_ref_json(theme, token));
            }
            Ok(symbol_json(name))
        }
        Value::Path(path) => {
            let (head, rest) = split_path(path);
            let Some(rest) = rest else {
                return closed_value(&Value::Symbol(head.to_string()), consts, themes);
            };
            let Some(theme) = themes.iter().find(|theme| theme.name == head) else {
                return Err(type_error(format!("'{path}' is not a theme key")));
            };
            let Some(token) = theme.tokens.iter().find(|token| token.name == rest) else {
                return Err(type_error(format!("theme '{head}' has no key '{rest}'")));
            };
            Ok(theme_ref_json(theme, token))
        }
        Value::Variable(path) => {
            let (head, _) = split_path(path);
            if themes.iter().any(|theme| theme.name == head)
                || themes
                    .iter()
                    .any(|theme| theme.tokens.iter().any(|token| token.name == head))
            {
                return Err(type_error(format!(
                    "'${path}' uses '$' for a theme; write '{path}'"
                )));
            }
            if consts.iter().any(|item| item.name == head) {
                return Err(type_error(format!(
                    "'${path}' uses '$' for a const; write '{path}'"
                )));
            }
            Err(type_error(format!(
                "'${path}' is not in scope in a named style"
            )))
        }
        Value::Length(length) => Ok(crate::style::length_to_json(length)),
        Value::Expr(expr) => {
            let operand = |entry: &Value| closed_value(entry, consts, themes);
            let (op, args) = match expr.as_ref() {
                ValueExpr::Unary(op, entry) => (op.as_str(), vec![operand(entry)?]),
                ValueExpr::Binary(op, left, right) => {
                    (op.as_str(), vec![operand(left)?, operand(right)?])
                }
                ValueExpr::Cast { expr, target_ty } => (
                    "cast",
                    vec![
                        operand(expr)?,
                        JsonValue::from(crate::types::type_ref_label(target_ty)),
                    ],
                ),
                ValueExpr::If(cond, then_value, else_value) => (
                    "if",
                    vec![operand(cond)?, operand(then_value)?, operand(else_value)?],
                ),
                ValueExpr::TupleIndex { tuple, index } => {
                    ("tuple.get", vec![operand(tuple)?, JsonValue::from(*index)])
                }
                ValueExpr::MethodCall {
                    receiver,
                    method,
                    args,
                } => {
                    let mut lowered = Vec::with_capacity(args.len() + 2);
                    lowered.push(operand(receiver)?);
                    lowered.push(JsonValue::from(method.clone()));
                    for arg in args {
                        lowered.push(operand(arg)?);
                    }
                    ("method", lowered)
                }
            };
            Ok(serde_json::json!({ "$expr": { "op": op, "args": args } }))
        }
    }
}

fn theme_to_mir(theme: &ThemeDef) -> MirTheme {
    MirTheme {
        name: theme.name.clone(),
        tokens: theme
            .tokens
            .iter()
            .map(|token| MirThemeToken {
                name: token.name.clone(),
                value: value_to_json(&token.value),
                dark: token.dark.as_ref().map(value_to_json),
            })
            .collect(),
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
        Value::UInt(_) => "u64".to_string(),
        Value::SizedInt { kind, .. } => kind.as_str().to_string(),
        Value::Float(_) => "Float".to_string(),
        Value::SizedFloat { kind, .. } => kind.as_str().to_string(),
        Value::Bool(_) => "Bool".to_string(),
        Value::None => "None".to_string(),
        Value::String(_) => "String".to_string(),
        Value::Char(_) => "Char".to_string(),
        Value::Variable(path) => format!("a field '${path}'"),
        Value::Symbol(name) => format!("'{name}'"),
        Value::Path(path) => format!("'{path}'"),
        Value::List(_) => "List".to_string(),
        Value::Tuple(_) => "Tuple".to_string(),
        Value::Variant { enum_name, .. } => enum_name.clone(),
        Value::Map { .. } => "Map".to_string(),
        Value::Set { .. } => "Set".to_string(),
        Value::Object(_) => "an object".to_string(),
        Value::Expr(_) => "an expression".to_string(),
        Value::Length(_) => "a length".to_string(),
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
    if is_unchecked_type(type_ref) && !matches!(type_ref, TypeRef::List(_)) {
        return None;
    }
    match type_ref {
        TypeRef::List(inner) => match item_compatible(item, inner, enums) {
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
            TypeRef::List(nested) => match item_compatible(item, nested, enums) {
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
    let TypeRef::Named(name) = type_ref else {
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
        TypeRef::Scalar(ScalarKind::Any | ScalarKind::Json) => true,
        TypeRef::Named(name) => matches!(name.as_str(), "Any" | "Json"),
        _ => false,
    }
}

fn type_ref_label(type_ref: &TypeRef) -> String {
    crate::types::type_ref_label(type_ref)
}

fn scalar_name(type_ref: &TypeRef) -> Option<&'static str> {
    match type_ref {
        TypeRef::Scalar(ScalarKind::String) => Some("String"),
        TypeRef::Scalar(ScalarKind::Int) => Some("Int"),
        TypeRef::Scalar(ScalarKind::Float) => Some("Float"),
        TypeRef::Scalar(ScalarKind::Bool) => Some("Bool"),
        TypeRef::Scalar(ScalarKind::None) => Some("None"),
        TypeRef::Named(name) => match name.as_str() {
            "String" => Some("String"),
            "Int" => Some("Int"),
            "Float" => Some("Float"),
            "Bool" => Some("Bool"),
            "None" => Some("None"),
            _ => None,
        },
        _ => None,
    }
}

fn item_in_scope(items: &[Bind], path: &str) -> bool {
    items
        .iter()
        .any(|item| path == item.name || path.starts_with(&format!("{}.", item.name)))
}

fn state_var(path: &str) -> JsonValue {
    plain_var(&format!("state.{path}"))
}

fn plain_var(path: &str) -> JsonValue {
    let mut object = Map::new();
    object.insert("$var".to_string(), JsonValue::from(path));
    JsonValue::Object(object)
}
