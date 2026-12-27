use pest::Parser;
/// ─────────────────────────────────────────────────────────────
///  Grapheme  —  Parser
///  Walks the pest.rs parse tree and emits typed AST nodes.
///  All error types are collected; parsing is fail-fast per rule.
/// ─────────────────────────────────────────────────────────────
use pest::iterators::Pair;
use pest_derive::Parser;

use crate::ast::*;
use crate::error::GraphemeError;

#[derive(Default)]
struct ParseState {
    synthetic_counter: usize,
    synthetic_iterators: Vec<IteratorDef>,
}

impl ParseState {
    fn push_inline_target_iterator(&mut self, steps: Vec<PipelineStep>) -> String {
        let name = format!("__inline_target_{}", self.synthetic_counter);
        self.synthetic_counter += 1;

        self.synthetic_iterators.push(IteratorDef {
            name: name.clone(),
            type_params: vec![],
            variables: vec![],
            signature: Some(ExecutableSignature {
                input: TypeRef::Scalar(ScalarKind::Any),
                input_mut: false,
                output: Some(TypeRef::Scalar(ScalarKind::Any)),
                return_on: vec![],
            }),
            throws: vec![],
            directives: vec![],
            pipelines: vec![Pipeline { steps }],
            statements: vec![],
            span: None,
        });

        name
    }
}

// ── Pest plumbing ─────────────────────────────────────────────

#[derive(Parser)]
#[grammar = "grapheme.pest"]
pub struct GraphemeParser;

// ── Entry Point ───────────────────────────────────────────────

pub fn parse(source: &str) -> Result<Program, GraphemeError> {
    let normalized_source = normalize_intent_attributes(source);
    let pairs = GraphemeParser::parse(Rule::program, &normalized_source).map_err(parse_failure)?;

    let program_pair = pairs
        .into_iter()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("empty program"))?;

    let mut state = ParseState::default();
    parse_program(program_pair, &mut state)
}

fn normalize_intent_attributes(source: &str) -> String {
    let mut out = String::new();
    let mut pending_intent: Option<String> = None;

    for line in source.lines() {
        let trimmed = line.trim();

        if trimmed.starts_with("#[intent(") && trimmed.ends_with(")]") {
            let args_raw = &trimmed["#[intent(".len()..trimmed.len() - 2];
            let args = args_raw.replace('=', ":");
            pending_intent = Some(format!("@intent({args})"));
            continue;
        }

        if let Some(intent) = pending_intent.as_ref()
            && is_executable_definition_line(trimmed)
        {
            if let Some(brace_idx) = line.find('{') {
                out.push_str(&line[..brace_idx]);
                out.push(' ');
                out.push_str(intent);
                out.push(' ');
                out.push_str(&line[brace_idx..]);
                out.push('\n');
                pending_intent = None;
                continue;
            }

            out.push_str(line);
            out.push(' ');
            out.push_str(intent);
            out.push('\n');
            pending_intent = None;
            continue;
        }

        out.push_str(line);
        out.push('\n');
    }

    if let Some(intent) = pending_intent {
        out.push_str(&intent);
        out.push('\n');
    }

    out
}

fn is_executable_definition_line(trimmed: &str) -> bool {
    trimmed.starts_with("query ")
        || trimmed.starts_with("mutation ")
        || trimmed.starts_with("action ")
        || trimmed.starts_with("iterator ")
        || trimmed.starts_with("node ")
        || trimmed.starts_with("fragment ")
}

// ── Program ───────────────────────────────────────────────────

fn parse_program(pair: Pair<Rule>, state: &mut ParseState) -> Result<Program, GraphemeError> {
    let mut imports = vec![];
    let mut definitions = vec![];
    let mut workflow_glyphs = Vec::new();

    for inner in pair.into_inner() {
        match inner.as_rule() {
            Rule::import_decl => imports.push(parse_import(inner)?),
            Rule::definition => {
                // Unwrap the definition wrapper to get the actual variant
                let def = inner.into_inner().next().unwrap();
                match def.as_rule() {
                    Rule::glyph_def => {
                        let glyph = parse_glyph(def, state)?;
                        // UI glyphs (`glyph Name on Store`) may share a file so
                        // `grapheme run --glyph` can choose one. A workflow
                        // glyph is the file's entrypoint, so there is still
                        // only one of those.
                        if glyph.store.is_none() {
                            workflow_glyphs.push(glyph.name.clone());
                        }
                        definitions.push(Definition::Glyph(glyph));
                    }
                    Rule::query_def => {
                        definitions.push(Definition::Query(parse_query(def, state)?))
                    }
                    Rule::mutation_def => {
                        definitions.push(Definition::Mutation(parse_mutation(def, state)?))
                    }
                    Rule::task_def => definitions.push(Definition::Task(parse_task(def, state)?)),
                    Rule::iterator_def => {
                        definitions.push(Definition::Iterator(parse_iterator(def, state)?))
                    }
                    Rule::node_def => {
                        definitions.push(Definition::Iterator(parse_iterator(def, state)?))
                    }
                    Rule::fragment_def => {
                        definitions.push(Definition::Fragment(parse_fragment(def, state)?))
                    }
                    Rule::subscription_def => {
                        definitions.push(Definition::Subscription(parse_subscription(def, state)?))
                    }
                    Rule::test_def => definitions.push(Definition::Test(parse_test_def(def)?)),
                    Rule::proof_def => definitions.push(Definition::Proof(parse_proof_def(def)?)),
                    Rule::contract_def => {
                        definitions.push(Definition::Contract(parse_contract_def(def)?))
                    }
                    Rule::sign_def => definitions.push(Definition::Sign(parse_sign_def(def)?)),
                    Rule::on_def => definitions.push(Definition::Sign(parse_on_def(def)?)),
                    Rule::struct_def => {
                        definitions.push(Definition::Struct(parse_struct_def(def)?))
                    }
                    Rule::error_def => definitions.push(Definition::Error(parse_error_def(def)?)),
                    Rule::enum_def => definitions.push(Definition::Enum(parse_enum_def(def)?)),
                    Rule::state_machine_def => {
                        definitions.push(Definition::StateMachine(parse_state_machine_def(def)?))
                    }
                    Rule::store_def => definitions.push(Definition::Store(parse_store_def(def)?)),
                    Rule::database_def => {
                        definitions.push(Definition::Database(parse_database_def(def)?))
                    }
                    Rule::const_def => definitions.push(Definition::Const(parse_const_def(def)?)),
                    Rule::theme_def => definitions.push(Definition::Theme(parse_theme_def(def)?)),
                    Rule::style_def => {
                        definitions.push(Definition::NamedStyle(parse_named_style(def)?))
                    }
                    Rule::view_def => definitions.push(Definition::View(parse_view_def(def)?)),
                    Rule::tag_def => definitions.push(Definition::Tag(parse_tag_def(def)?)),
                    Rule::using_decl => definitions.push(Definition::Using(parse_using_decl(def)?)),
                    Rule::schema_def => definitions.push(Definition::Schema(parse_schema(def)?)),
                    Rule::module_proposal => {
                        definitions.push(Definition::ModuleProposal(parse_module_proposal(def)?))
                    }
                    Rule::ext_def => {
                        definitions.push(Definition::Extension(parse_extension_def(def)?))
                    }
                    r => return Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
                }
            }
            Rule::EOI => {}
            r => return Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
        }
    }

    if workflow_glyphs.len() > 1 {
        return Err(GraphemeError::parse_error(format!(
            "only one workflow glyph is allowed per file, found: {}",
            workflow_glyphs.join(", ")
        )));
    }

    for iterator in state.synthetic_iterators.drain(..) {
        definitions.push(Definition::Iterator(iterator));
    }

    Ok(Program {
        imports,
        definitions,
    })
}

fn parse_glyph(pair: Pair<Rule>, state: &mut ParseState) -> Result<GlyphDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("glyph missing name".to_string()))?
        .as_str()
        .to_string();

    let first = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error(format!("glyph '{name}' is empty")))?;

    // UI glyph: `glyph Name on Store { … }` — after the name comes `on`, then the store.
    if first.as_rule() == Rule::kw_on {
        let store = inner
            .next()
            .ok_or_else(|| GraphemeError::parse_error(format!("glyph '{name}' missing store")))?
            .as_str()
            .to_string();
        let next = inner.next().ok_or_else(|| {
            GraphemeError::parse_error(format!("glyph '{name}' on {store} missing body"))
        })?;
        let (theme, body) = if next.as_rule() == Rule::kw_theme {
            let theme = inner
                .next()
                .ok_or_else(|| {
                    GraphemeError::parse_error(format!("glyph '{name}' is missing its theme name"))
                })?
                .as_str()
                .to_string();
            let body = inner.next().ok_or_else(|| {
                GraphemeError::parse_error(format!(
                    "glyph '{name}' on {store} theme {theme} missing body"
                ))
            })?;
            (Some(theme), body)
        } else {
            (None, next)
        };
        return parse_ui_glyph(name, store, theme, body);
    }

    // Workflow glyph: the first inner after the name is already a pipeline (or more follow).
    let mut pipelines = vec![parse_pipeline(first, state)?];
    for p in inner {
        if p.as_rule() == Rule::pipeline {
            pipelines.push(parse_pipeline(p, state)?);
        }
    }
    if pipelines.is_empty() {
        return Err(GraphemeError::parse_error(format!(
            "glyph '{name}' must contain at least one pipeline"
        )));
    }
    Ok(GlyphDef {
        name,
        store: None,
        theme: None,
        expose: Vec::new(),
        root: None,
        pipelines,
    })
}

fn parse_ui_glyph(
    glyph: String,
    store: String,
    theme: Option<String>,
    body: Pair<Rule>,
) -> Result<GlyphDef, GraphemeError> {
    let mut expose = Vec::new();
    let mut root = None;
    for part in body.into_inner() {
        match part.as_rule() {
            Rule::expose_clause => {
                for ident in part.into_inner() {
                    let exposed = ident.as_str().to_string();
                    if expose.iter().any(|e| e == &exposed) {
                        return Err(GraphemeError::parse_error(format!(
                            "glyph '{glyph}': '{exposed}' is exposed more than once"
                        )));
                    }
                    expose.push(exposed);
                }
            }
            Rule::view_element => {
                if root.is_some() {
                    return Err(GraphemeError::parse_error(format!(
                        "glyph '{glyph}' on {store} must have exactly one root element"
                    )));
                }
                root = Some(parse_view_element(part)?);
            }
            r => {
                return Err(GraphemeError::UnexpectedRule(format!(
                    "ui glyph body: {r:?}"
                )));
            }
        }
    }
    let root = root.ok_or_else(|| {
        GraphemeError::parse_error(format!(
            "glyph '{glyph}' on {store} must contain a root element"
        ))
    })?;
    Ok(GlyphDef {
        name: glyph,
        store: Some(store),
        theme,
        expose,
        root: Some(root),
        pipelines: Vec::new(),
    })
}

fn parse_const_def(pair: Pair<Rule>) -> Result<crate::ast::ConstDef, GraphemeError> {
    let mut name = None;
    let mut value = None;
    for part in pair.into_inner() {
        match part.as_rule() {
            Rule::ident => name = Some(part.as_str().to_string()),
            Rule::const_literal => value = Some(parse_const_literal(part)?),
            _ => {}
        }
    }
    let name = name.unwrap_or_default();
    let value = value.ok_or_else(|| {
        GraphemeError::parse_error(format!("const '{name}' is missing a literal"))
    })?;
    Ok(crate::ast::ConstDef { name, value })
}

fn parse_const_literal(pair: Pair<Rule>) -> Result<Value, GraphemeError> {
    let inner = pair.into_inner().next().ok_or_else(|| {
        GraphemeError::parse_error("const value is missing a literal".to_string())
    })?;
    parse_value_atom(inner)
}

fn parse_theme_def(pair: Pair<Rule>) -> Result<crate::ast::ThemeDef, GraphemeError> {
    let mut name = None;
    let mut tokens: Vec<crate::ast::ThemeToken> = Vec::new();
    let mut saw_dark = false;
    for part in pair.into_inner() {
        match part.as_rule() {
            Rule::ident if name.is_none() => name = Some(part.as_str().to_string()),
            Rule::theme_item => {
                for inner in part.into_inner() {
                    match inner.as_rule() {
                        Rule::theme_dark => {
                            if saw_dark {
                                return Err(GraphemeError::parse_error(
                                    "theme dark override is given more than once".to_string(),
                                ));
                            }
                            saw_dark = true;
                            parse_theme_dark(inner, &mut tokens)?;
                        }
                        Rule::theme_token => {
                            let (token_name, value) = parse_theme_token(inner)?;
                            if tokens.iter().any(|token| token.name == token_name) {
                                return Err(GraphemeError::parse_error(format!(
                                    "theme token '{token_name}' is given more than once"
                                )));
                            }
                            tokens.push(crate::ast::ThemeToken {
                                name: token_name,
                                value,
                                dark: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(crate::ast::ThemeDef {
        name: name.unwrap_or_default(),
        tokens,
    })
}

fn parse_theme_dark(
    pair: Pair<Rule>,
    tokens: &mut [crate::ast::ThemeToken],
) -> Result<(), GraphemeError> {
    for part in pair.into_inner() {
        if part.as_rule() != Rule::theme_token {
            continue;
        }
        let (name, value) = parse_theme_token(part)?;
        let Some(token) = tokens.iter_mut().find(|token| token.name == name) else {
            return Err(GraphemeError::parse_error(format!(
                "theme dark override '{name}' is not a token of this theme"
            )));
        };
        if token.dark.is_some() {
            return Err(GraphemeError::parse_error(format!(
                "theme dark override '{name}' is given more than once"
            )));
        }
        token.dark = Some(value);
    }
    Ok(())
}

fn parse_theme_token(pair: Pair<Rule>) -> Result<(String, Value), GraphemeError> {
    let mut name = None;
    let mut value = None;
    for part in pair.into_inner() {
        match part.as_rule() {
            Rule::ident => name = Some(part.as_str().to_string()),
            Rule::const_literal => value = Some(parse_const_literal(part)?),
            _ => {}
        }
    }
    match (name, value) {
        (Some(name), Some(value)) => Ok((name, value)),
        _ => Err(GraphemeError::parse_error(
            "theme token is missing a name or a literal".to_string(),
        )),
    }
}

fn parse_named_style(pair: Pair<Rule>) -> Result<crate::ast::NamedStyleDef, GraphemeError> {
    let mut name = None;
    let mut items = Vec::new();
    for part in pair.into_inner() {
        match part.as_rule() {
            Rule::ident if name.is_none() => name = Some(part.as_str().to_string()),
            Rule::style_item => {
                for inner in part.into_inner() {
                    push_style_item(&mut items, inner)?;
                }
            }
            _ => {}
        }
    }
    Ok(crate::ast::NamedStyleDef {
        name: name.unwrap_or_default(),
        style: crate::ast::ViewStyle { items },
    })
}

// ── Imports ───────────────────────────────────────────────────

fn parse_import(pair: Pair<Rule>) -> Result<ImportDecl, GraphemeError> {
    let mut inner = pair.into_inner();
    let first = inner.next().unwrap();
    if first.as_rule() == Rule::import_list {
        let mut items = Vec::new();
        for item_pair in first.into_inner() {
            if item_pair.as_rule() != Rule::import_item {
                continue;
            }
            let mut parts = item_pair
                .into_inner()
                .filter(|p| p.as_rule() == Rule::ident);
            let name = parts
                .next()
                .ok_or_else(|| GraphemeError::parse_error("import item missing name"))?
                .as_str()
                .to_string();
            let alias = parts.next().map(|p| p.as_str().to_string());
            items.push(crate::ast::ImportItem { name, alias });
        }
        if items.is_empty() {
            return Err(GraphemeError::parse_error(
                "named import list cannot be empty",
            ));
        }
        let path = parse_string_lit(inner.next().unwrap());
        return Ok(ImportDecl {
            kind: ImportKind::Named,
            alias: String::new(),
            path,
            items,
        });
    }

    let (kind, alias_pair) = if first.as_rule() == Rule::import_kind {
        (ImportKind::Types, inner.next().unwrap())
    } else {
        (ImportKind::Module, first)
    };
    let alias = alias_pair.as_str().to_string();
    let path = parse_string_lit(inner.next().unwrap());
    Ok(ImportDecl {
        kind,
        alias,
        path,
        items: Vec::new(),
    })
}

// ── Schema ────────────────────────────────────────────────────

fn parse_schema(pair: Pair<Rule>) -> Result<SchemaDef, GraphemeError> {
    let types = pair
        .into_inner()
        .map(parse_type_def)
        .collect::<Result<_, _>>()?;
    Ok(SchemaDef { types })
}

fn parse_struct_def(pair: Pair<Rule>) -> Result<StructDef, GraphemeError> {
    let mut inner = pair.into_inner().peekable();
    let mut sign_attrs = Vec::new();
    while inner.peek().is_some_and(|p| p.as_rule() == Rule::sign_attr) {
        sign_attrs.extend(parse_sign_attr(inner.next().unwrap())?);
    }
    let is_ref = if inner.peek().is_some_and(|p| p.as_rule() == Rule::kw_ref) {
        inner.next();
        true
    } else {
        false
    };
    let name = inner.next().unwrap().as_str().to_string();
    let type_params = if inner
        .peek()
        .is_some_and(|p| p.as_rule() == Rule::type_params)
    {
        parse_type_params(inner.next().unwrap())?
    } else {
        Vec::new()
    };
    let mut fields = Vec::new();

    for p in inner {
        if p.as_rule() != Rule::struct_field_def {
            continue;
        }

        let field_source = p.as_str();
        let optional = field_source.contains("?:");
        let mut fi = p.into_inner();
        let field_name = fi.next().unwrap().as_str().to_string();
        let type_ref = parse_type_ref(fi.next().unwrap())?;
        fields.push(StructFieldDef {
            name: field_name,
            type_ref,
            optional,
        });
    }

    Ok(StructDef {
        name,
        type_params,
        sign_attrs,
        fields,
        is_ref,
    })
}

fn parse_view_def(pair: Pair<Rule>) -> Result<ViewDef, GraphemeError> {
    let mut name = None;
    let mut store = None;
    let mut params = Vec::new();
    let mut slots = Vec::new();
    let mut roots = Vec::new();
    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::ident if name.is_none() => name = Some(p.as_str().to_string()),
            Rule::ident | Rule::qualified_ident => store = Some(p.as_str().to_string()),
            Rule::view_params => params = parse_view_params(p)?,
            Rule::slot_decl => slots.push(parse_slot_decl(p)?),
            Rule::view_element => roots.push(parse_view_element(p)?),
            _ => {}
        }
    }
    let name = name.unwrap_or_default();
    if roots.len() != 1 {
        return Err(GraphemeError::parse_error(format!(
            "view '{name}' must have exactly one root element; wrap its elements in a Column or Row"
        )));
    }
    Ok(ViewDef {
        name,
        store,
        params,
        slots,
        root: roots.remove(0),
    })
}

fn parse_view_params(pair: Pair<Rule>) -> Result<Vec<crate::ast::ViewParam>, GraphemeError> {
    let mut params: Vec<crate::ast::ViewParam> = Vec::new();
    for param in pair.into_inner() {
        if param.as_rule() != Rule::view_param {
            continue;
        }
        let mut name = None;
        let mut type_ref = None;
        let mut default = None;
        for part in param.into_inner() {
            match part.as_rule() {
                Rule::ident => name = Some(part.as_str().to_string()),
                Rule::type_ref => type_ref = Some(parse_type_ref(part)?),
                Rule::value => default = Some(parse_value(part)?),
                _ => {}
            }
        }
        let name = name.ok_or_else(|| {
            GraphemeError::parse_error("view parameter is missing a name".to_string())
        })?;
        if params.iter().any(|param| param.name == name) {
            return Err(GraphemeError::parse_error(format!(
                "view parameter '{name}' is declared more than once"
            )));
        }
        params.push(crate::ast::ViewParam {
            name,
            type_ref: type_ref.ok_or_else(|| {
                GraphemeError::parse_error("view parameter is missing a type".to_string())
            })?,
            default,
        });
    }
    Ok(params)
}

fn parse_slot_decl(pair: Pair<Rule>) -> Result<String, GraphemeError> {
    pair.into_inner()
        .find(|part| part.as_rule() == Rule::ident)
        .map(|part| part.as_str().to_string())
        .ok_or_else(|| GraphemeError::parse_error("slot is missing a name".to_string()))
}

fn parse_view_element(pair: Pair<Rule>) -> Result<ViewElement, GraphemeError> {
    match pair.as_rule() {
        Rule::view_if => parse_view_if(pair),
        Rule::view_for => parse_view_for(pair),
        Rule::view_element => parse_view_prim(pair),
        other => Err(GraphemeError::parse_error(format!(
            "expected a view element, found {other:?}"
        ))),
    }
}

fn source_pos(pair: &Pair<Rule>) -> SourcePos {
    let (line, column) = pair.as_span().start_pos().line_col();
    SourcePos {
        line: line as u32,
        column: column as u32,
    }
}

fn empty_view_element() -> ViewElement {
    ViewElement {
        child_name: None,
        kind: String::new(),
        span: None,
        content: None,
        props: Vec::new(),
        prop_spans: Vec::new(),
        events: Vec::new(),
        children: Vec::new(),
        style: None,
        style_ref: None,
        condition: None,
        else_children: Vec::new(),
        repeat: None,
    }
}

fn parse_view_body_children(
    body: Pair<Rule>,
    events: &mut Vec<crate::ast::ViewEvent>,
    children: &mut Vec<ViewElement>,
    style: &mut Option<crate::ast::ViewStyle>,
    style_ref: &mut Option<String>,
) -> Result<(), GraphemeError> {
    for item in body.into_inner() {
        take_view_body_item(item, events, children, style, style_ref)?;
    }
    Ok(())
}

fn take_view_body_item(
    item: Pair<Rule>,
    events: &mut Vec<crate::ast::ViewEvent>,
    children: &mut Vec<ViewElement>,
    style: &mut Option<crate::ast::ViewStyle>,
    style_ref: &mut Option<String>,
) -> Result<(), GraphemeError> {
    match item.as_rule() {
        Rule::view_event => events.push(parse_view_event(item)?),
        Rule::view_if | Rule::view_for | Rule::view_element => {
            children.push(parse_view_element(item)?)
        }
        Rule::style_block => {
            if style.is_some() {
                return Err(GraphemeError::parse_error(
                    "style is given more than once".to_string(),
                ));
            }
            *style = Some(parse_style_block(item)?);
        }
        Rule::style_ref => {
            if style_ref.is_some() {
                return Err(GraphemeError::parse_error(
                    "named style is given more than once".to_string(),
                ));
            }
            *style_ref = Some(parse_style_ref(item)?);
        }
        Rule::slot_decl => {
            return Err(GraphemeError::parse_error(
                "slot declarations belong on the view; place a slot by writing its bare name"
                    .to_string(),
            ));
        }
        Rule::view_step => {
            return Err(GraphemeError::parse_error(format!(
                "a view contains elements only; '{}' is a pipeline step or module call",
                item.as_str().trim()
            )));
        }
        Rule::view_child => {
            for inner in item.into_inner() {
                take_view_body_item(inner, events, children, style, style_ref)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_style_block(pair: Pair<Rule>) -> Result<crate::ast::ViewStyle, GraphemeError> {
    let mut items = Vec::new();
    for item in pair.into_inner() {
        match item.as_rule() {
            Rule::kw_style => {}
            Rule::style_item => {
                for inner in item.into_inner() {
                    push_style_item(&mut items, inner)?;
                }
            }
            Rule::style_state | Rule::style_prop => push_style_item(&mut items, item)?,
            _ => {}
        }
    }
    Ok(crate::ast::ViewStyle { items })
}

fn push_style_item(
    items: &mut Vec<crate::ast::ViewStyleItem>,
    pair: Pair<Rule>,
) -> Result<(), GraphemeError> {
    match pair.as_rule() {
        Rule::style_state => items.push(crate::ast::ViewStyleItem::State(parse_style_state(pair)?)),
        Rule::style_prop => {
            let (name, value) = parse_style_prop(pair)?;
            items.push(crate::ast::ViewStyleItem::Prop(name, value));
        }
        Rule::style_below => items.push(crate::ast::ViewStyleItem::Below(parse_style_below(pair)?)),
        _ => {}
    }
    Ok(())
}

fn parse_style_ref(pair: Pair<Rule>) -> Result<String, GraphemeError> {
    pair.into_inner()
        .find(|part| matches!(part.as_rule(), Rule::ident | Rule::qualified_ident))
        .map(|part| part.as_str().to_string())
        .ok_or_else(|| GraphemeError::parse_error("named style is missing its name".to_string()))
}

fn parse_style_below(pair: Pair<Rule>) -> Result<crate::ast::ViewStyleBelow, GraphemeError> {
    let mut px = None;
    let mut items = Vec::new();
    for part in pair.into_inner() {
        match part.as_rule() {
            Rule::int_lit => {
                px = Some(part.as_str().parse::<i64>().map_err(|_| {
                    GraphemeError::parse_error(format!(
                        "below({}) is not an integer breakpoint",
                        part.as_str()
                    ))
                })?);
            }
            Rule::style_below_item => {
                for inner in part.into_inner() {
                    push_style_item(&mut items, inner)?;
                }
            }
            _ => {}
        }
    }
    let px = px.ok_or_else(|| {
        GraphemeError::parse_error("below() is missing its breakpoint".to_string())
    })?;
    Ok(crate::ast::ViewStyleBelow { px, items })
}

fn parse_style_state(pair: Pair<Rule>) -> Result<crate::ast::ViewStyleState, GraphemeError> {
    let mut name = String::new();
    let mut props = Vec::new();
    for item in pair.into_inner() {
        match item.as_rule() {
            Rule::style_state_name => name = item.as_str().to_string(),
            Rule::style_prop => props.push(parse_style_prop(item)?),
            _ => {}
        }
    }
    if name.is_empty() {
        return Err(GraphemeError::parse_error(
            "interaction state is missing its name".to_string(),
        ));
    }
    Ok(crate::ast::ViewStyleState { name, props })
}

fn parse_style_prop(pair: Pair<Rule>) -> Result<(String, Value), GraphemeError> {
    let mut name = None;
    let mut value = None;
    for item in pair.into_inner() {
        match item.as_rule() {
            Rule::ident => name = Some(item.as_str().to_string()),
            Rule::style_value => value = Some(parse_style_value(item)?),
            _ => {}
        }
    }
    match (name, value) {
        (Some(name), Some(value)) => Ok((name, value)),
        _ => Err(GraphemeError::parse_error(
            "style property is missing a name or a value".to_string(),
        )),
    }
}

fn parse_style_value(pair: Pair<Rule>) -> Result<Value, GraphemeError> {
    let inner = match pair.as_rule() {
        Rule::style_value | Rule::style_paren => pair.into_inner().next().unwrap(),
        _ => pair,
    };
    match inner.as_rule() {
        Rule::style_value | Rule::style_paren => parse_style_value(inner),
        Rule::style_if => {
            let mut operands = inner
                .into_inner()
                .filter(|part| part.as_rule() == Rule::style_value)
                .map(parse_style_value);
            let cond = operands.next().unwrap()?;
            let then_value = operands.next().unwrap()?;
            let else_value = operands.next().unwrap()?;
            Ok(Value::Expr(Box::new(ValueExpr::If(
                cond, then_value, else_value,
            ))))
        }
        Rule::length_call => Ok(Value::Length(parse_length_call(inner)?)),
        Rule::style_length_sum => Ok(Value::Length(parse_length_binop(inner)?)),
        Rule::length_lit => Ok(Value::Length(parse_length_lit(inner)?)),
        Rule::style_object => {
            let fields = inner
                .into_inner()
                .map(|field| {
                    let mut parts = field.into_inner();
                    let key = parts.next().unwrap().as_str().to_string();
                    let val = parse_style_value(parts.next().unwrap())?;
                    Ok((key, val))
                })
                .collect::<Result<_, GraphemeError>>()?;
            Ok(Value::Object(fields))
        }
        Rule::style_list => {
            let items = inner
                .into_inner()
                .map(parse_style_value)
                .collect::<Result<_, _>>()?;
            Ok(Value::List(items))
        }
        Rule::value => parse_value(inner),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_length_call(pair: Pair<Rule>) -> Result<crate::ast::LengthExpr, GraphemeError> {
    let mut name = None;
    let mut args = Vec::new();
    for part in pair.into_inner() {
        match part.as_rule() {
            Rule::length_fn => name = Some(part.as_str().to_string()),
            Rule::length_arg => args.push(parse_length_arg(part)?),
            _ => {}
        }
    }
    let name = name.unwrap_or_default();
    match name.as_str() {
        "clamp" if args.len() == 3 => {
            let mut args = args;
            let max = args.pop().unwrap();
            let preferred = args.pop().unwrap();
            let min = args.pop().unwrap();
            Ok(crate::ast::LengthExpr::Clamp(
                Box::new(min),
                Box::new(preferred),
                Box::new(max),
            ))
        }
        "clamp" => Err(GraphemeError::parse_error(format!(
            "clamp() takes 3 lengths, found {}",
            args.len()
        ))),
        "min" if args.len() >= 2 => Ok(crate::ast::LengthExpr::Min(args)),
        "min" => Err(GraphemeError::parse_error(format!(
            "min() takes at least 2 lengths, found {}",
            args.len()
        ))),
        "max" if args.len() >= 2 => Ok(crate::ast::LengthExpr::Max(args)),
        "max" => Err(GraphemeError::parse_error(format!(
            "max() takes at least 2 lengths, found {}",
            args.len()
        ))),
        other => Err(GraphemeError::parse_error(format!(
            "unknown length function '{other}'"
        ))),
    }
}

fn parse_length_arg(pair: Pair<Rule>) -> Result<crate::ast::LengthExpr, GraphemeError> {
    let inner = pair.into_inner().next().unwrap();
    parse_length_piece(inner)
}

fn parse_length_piece(pair: Pair<Rule>) -> Result<crate::ast::LengthExpr, GraphemeError> {
    match pair.as_rule() {
        Rule::length_sum | Rule::style_length_sum => parse_length_binop(pair),
        Rule::length_head | Rule::length_term => {
            parse_length_piece(pair.into_inner().next().unwrap())
        }
        Rule::length_paren => parse_length_arg(pair.into_inner().next().unwrap()),
        Rule::length_call => parse_length_call(pair),
        Rule::length_lit => parse_length_lit(pair),
        Rule::float_lit => Ok(crate::ast::LengthExpr::Unit(
            crate::ast::LengthNum::Float(pair.as_str().parse().map_err(|_| {
                GraphemeError::parse_error(format!("invalid float '{}'", pair.as_str()))
            })?),
            crate::ast::LengthUnit::Px,
        )),
        Rule::int_lit => Ok(crate::ast::LengthExpr::Unit(
            crate::ast::LengthNum::Int(pair.as_str().parse().map_err(|_| {
                GraphemeError::parse_error(format!("invalid integer '{}'", pair.as_str()))
            })?),
            crate::ast::LengthUnit::Px,
        )),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

/// `a + b - c` is `sub(add(a, b), c)`.
fn parse_length_binop(pair: Pair<Rule>) -> Result<crate::ast::LengthExpr, GraphemeError> {
    let mut expr = None;
    let mut op = None;
    for part in pair.into_inner() {
        match part.as_rule() {
            Rule::length_op => op = Some(part.as_str().to_string()),
            Rule::length_head | Rule::length_term => {
                let term = parse_length_piece(part)?;
                expr = Some(match (expr.take(), op.take()) {
                    (None, _) => term,
                    (Some(left), Some(sign)) if sign == "+" => {
                        crate::ast::LengthExpr::Add(Box::new(left), Box::new(term))
                    }
                    (Some(left), Some(sign)) if sign == "-" => {
                        crate::ast::LengthExpr::Sub(Box::new(left), Box::new(term))
                    }
                    _ => {
                        return Err(GraphemeError::parse_error(
                            "length sum is missing an operand".to_string(),
                        ));
                    }
                });
            }
            _ => {}
        }
    }
    expr.ok_or_else(|| GraphemeError::parse_error("length sum is empty".to_string()))
}

fn parse_length_lit(pair: Pair<Rule>) -> Result<crate::ast::LengthExpr, GraphemeError> {
    let text = pair.as_str();
    let (number, unit) = split_length_unit(text).ok_or_else(|| {
        GraphemeError::parse_error(format!(
            "'{text}' is not a length; units are px, rem, em, vw, vh, ch"
        ))
    })?;
    let num = if number.contains('.') {
        crate::ast::LengthNum::Float(
            number
                .parse()
                .map_err(|_| GraphemeError::parse_error(format!("invalid length '{text}'")))?,
        )
    } else {
        crate::ast::LengthNum::Int(
            number
                .parse()
                .map_err(|_| GraphemeError::parse_error(format!("invalid length '{text}'")))?,
        )
    };
    Ok(crate::ast::LengthExpr::Unit(num, unit))
}

fn split_length_unit(text: &str) -> Option<(&str, crate::ast::LengthUnit)> {
    for (suffix, unit) in [
        ("rem", crate::ast::LengthUnit::Rem),
        ("px", crate::ast::LengthUnit::Px),
        ("em", crate::ast::LengthUnit::Em),
        ("vw", crate::ast::LengthUnit::Vw),
        ("vh", crate::ast::LengthUnit::Vh),
        ("ch", crate::ast::LengthUnit::Ch),
    ] {
        if let Some(number) = text.strip_suffix(suffix)
            && !number.is_empty()
        {
            return Some((number, unit));
        }
    }
    None
}

fn parse_view_prim(pair: Pair<Rule>) -> Result<ViewElement, GraphemeError> {
    let mut element = empty_view_element();
    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::view_child_name => {
                element.child_name = Some(p.into_inner().next().unwrap().as_str().to_string())
            }
            Rule::ident | Rule::qualified_ident => {
                element.span = Some(source_pos(&p));
                element.kind = p.as_str().to_string();
            }
            Rule::arg_list => {
                let parsed = parse_view_args(p)?;
                element.props = parsed.props;
                element.prop_spans = parsed.spans;
            }
            Rule::view_content => {
                element.content = Some(parse_value(p.into_inner().next().unwrap())?)
            }
            Rule::view_body => parse_view_body_children(
                p,
                &mut element.events,
                &mut element.children,
                &mut element.style,
                &mut element.style_ref,
            )?,
            _ => {}
        }
    }
    Ok(element)
}

fn parse_view_if(pair: Pair<Rule>) -> Result<ViewElement, GraphemeError> {
    let mut element = empty_view_element();
    element.kind = "if".to_string();
    let mut bodies = Vec::new();
    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::view_child_name => {
                element.child_name = Some(p.into_inner().next().unwrap().as_str().to_string())
            }
            Rule::value => element.condition = Some(parse_value(p)?),
            Rule::view_body => bodies.push(p),
            _ => {}
        }
    }
    if element.condition.is_none() {
        return Err(GraphemeError::parse_error(
            "if requires a condition expression".to_string(),
        ));
    }
    let mut bodies = bodies.into_iter();
    let Some(then_body) = bodies.next() else {
        return Err(GraphemeError::parse_error("if requires a body".to_string()));
    };
    element.children = parse_if_body(then_body, "if")?;
    if let Some(else_body) = bodies.next() {
        element.else_children = parse_if_body(else_body, "else")?;
    }
    Ok(element)
}

fn parse_if_body(body: Pair<Rule>, which: &str) -> Result<Vec<ViewElement>, GraphemeError> {
    let mut events = Vec::new();
    let mut children = Vec::new();
    let mut style = None;
    let mut style_ref = None;
    parse_view_body_children(body, &mut events, &mut children, &mut style, &mut style_ref)?;
    if !events.is_empty() || style.is_some() || style_ref.is_some() {
        return Err(GraphemeError::parse_error(format!(
            "{which} {{ … }} may only contain elements"
        )));
    }
    Ok(children)
}

fn parse_view_for(pair: Pair<Rule>) -> Result<ViewElement, GraphemeError> {
    let mut element = empty_view_element();
    element.kind = "for".to_string();
    element.span = Some(source_pos(&pair));
    let mut names = Vec::new();
    let mut source = None;
    let mut key = None;
    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::view_child_name => {
                element.child_name = Some(p.into_inner().next().unwrap().as_str().to_string())
            }
            Rule::ident => names.push(p.as_str().to_string()),
            Rule::for_binding => {
                if let Some(ident) = p.into_inner().find(|part| part.as_rule() == Rule::ident) {
                    names.push(ident.as_str().to_string());
                }
            }
            Rule::value if source.is_none() => source = Some(parse_value(p)?),
            Rule::value if key.is_none() => key = Some(parse_value(p)?),
            Rule::view_body => {
                element.children = parse_if_body(p, "for")?;
            }
            _ => {}
        }
    }
    let Some(item) = names.first().cloned() else {
        return Err(GraphemeError::parse_error(
            "for requires `$item in <source> key <expr>`".to_string(),
        ));
    };
    if names.len() > 2 {
        return Err(GraphemeError::parse_error(
            "for takes at most `$item, $index`".to_string(),
        ));
    }
    let (Some(source), Some(key_expr)) = (source, key) else {
        return Err(GraphemeError::parse_error(
            "for requires `$item in <source> key <expr>`".to_string(),
        ));
    };
    element.repeat = Some(crate::ast::ViewFor {
        item,
        index: names.get(1).cloned(),
        source,
        key: key_expr,
    });
    Ok(element)
}

fn parse_view_event(pair: Pair<Rule>) -> Result<ViewEvent, GraphemeError> {
    let span = Some(source_pos(&pair));
    let mut idents = Vec::new();
    let mut args = Vec::new();
    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::ident | Rule::qualified_ident => idents.push(p.as_str().to_string()),
            Rule::arg_list => args = parse_view_args(p)?.props,
            _ => {}
        }
    }
    let mut idents = idents.into_iter();
    Ok(ViewEvent {
        event: idents.next().unwrap_or_default(),
        target: idents.next().unwrap_or_default(),
        args,
        span,
    })
}

/// Keeps duplicates so the compiler can report them. Spans point at each prop name.
struct ParsedViewArgs {
    props: Vec<(String, Value)>,
    spans: Vec<SourcePos>,
}

/// Keeps duplicates so the compiler can report them. Spans point at each prop name.
fn parse_view_args(pair: Pair<Rule>) -> Result<ParsedViewArgs, GraphemeError> {
    let mut props = Vec::new();
    let mut spans = Vec::new();
    for arg in pair.into_inner() {
        let mut inner = arg.into_inner();
        let key_pair = inner.next().unwrap();
        spans.push(source_pos(&key_pair));
        let key = key_pair.as_str().to_string();
        let val = parse_value(inner.next().unwrap())?;
        props.push((key, val));
    }
    Ok(ParsedViewArgs { props, spans })
}

fn parse_store_def(pair: Pair<Rule>) -> Result<StoreDef, GraphemeError> {
    let mut lifetime = None;
    let mut owner = None;
    let mut name = None;
    let mut fields = Vec::new();
    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::store_lifetime => lifetime = Some(p.as_str().to_string()),
            Rule::kw_state => {}
            Rule::ident if name.is_none() => name = Some(p.as_str().to_string()),
            Rule::ident | Rule::qualified_ident => owner = Some(p.as_str().to_string()),
            Rule::store_field | Rule::store_derive => {
                let derive = p.as_rule() == Rule::store_derive;
                let mut kind = if derive {
                    StoreFieldKind::Derive
                } else {
                    StoreFieldKind::Plain
                };
                let mut field_name = None;
                let mut field_span = None;
                let mut type_ref = None;
                let mut value = None;
                for part in p.into_inner() {
                    match part.as_rule() {
                        Rule::kw_derive => {}
                        Rule::store_field_kind => {
                            kind = match part.as_str() {
                                "const" => StoreFieldKind::Const,
                                _ => StoreFieldKind::Transient,
                            }
                        }
                        Rule::ident => {
                            field_span = Some(source_pos(&part));
                            field_name = Some(part.as_str().to_string());
                        }
                        Rule::type_ref => type_ref = Some(parse_type_ref(part)?),
                        _ => value = Some(parse_value(part)?),
                    }
                }
                fields.push(StoreFieldDef {
                    name: field_name.unwrap_or_default(),
                    kind,
                    type_ref: type_ref.ok_or_else(|| {
                        GraphemeError::parse_error("store field missing type".to_string())
                    })?,
                    value: value.ok_or_else(|| {
                        GraphemeError::parse_error("store field missing value".to_string())
                    })?,
                    span: field_span,
                });
            }
            r => return Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
        }
    }
    Ok(StoreDef {
        name: name.unwrap_or_default(),
        lifetime,
        owner,
        fields,
    })
}

fn parse_enum_def(pair: Pair<Rule>) -> Result<EnumDef, GraphemeError> {
    let mut inner = pair.into_inner().peekable();
    let mut sign_attrs = Vec::new();
    while inner.peek().is_some_and(|p| p.as_rule() == Rule::sign_attr) {
        sign_attrs.extend(parse_sign_attr(inner.next().unwrap())?);
    }
    let name = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("enum missing name".to_string()))?
        .as_str()
        .to_string();
    let type_params = if inner
        .peek()
        .is_some_and(|p| p.as_rule() == Rule::type_params)
    {
        parse_type_params(inner.next().unwrap())?
    } else {
        Vec::new()
    };

    let mut members = Vec::new();
    let mut variants = Vec::new();
    for p in inner {
        if p.as_rule() != Rule::enum_variant {
            continue;
        }
        let mut vi = p.into_inner();
        let variant_name = vi
            .next()
            .ok_or_else(|| {
                GraphemeError::parse_error(format!("enum '{name}' variant missing name"))
            })?
            .as_str()
            .to_string();
        let kind = match vi.next() {
            None => EnumVariantKind::Unit,
            Some(payload) => match payload.as_rule() {
                Rule::enum_variant_tuple => {
                    let tys = payload
                        .into_inner()
                        .filter(|c| c.as_rule() == Rule::type_ref)
                        .map(parse_type_ref)
                        .collect::<Result<Vec<_>, _>>()?;
                    EnumVariantKind::Tuple(tys)
                }
                Rule::enum_variant_record => {
                    let mut fields = Vec::new();
                    for f in payload.into_inner() {
                        if f.as_rule() != Rule::struct_field_def {
                            continue;
                        }
                        let raw = f.as_str();
                        let mut fi = f.into_inner();
                        let field_name = fi.next().unwrap().as_str().to_string();
                        let field_ty = parse_type_ref(fi.next().unwrap())?;
                        let optional = raw
                            .split(':')
                            .next()
                            .is_some_and(|lhs| lhs.trim().ends_with('?'));
                        fields.push(StructFieldDef {
                            name: field_name,
                            type_ref: field_ty,
                            optional,
                        });
                    }
                    EnumVariantKind::Record(fields)
                }
                other => return Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
            },
        };
        members.push(variant_name.clone());
        variants.push(EnumVariantDef {
            name: variant_name,
            kind,
        });
    }

    if members.is_empty() {
        return Err(GraphemeError::parse_error(format!(
            "enum '{}' must declare at least one member",
            name
        )));
    }

    Ok(EnumDef {
        name,
        type_params,
        sign_attrs,
        members,
        variants,
    })
}

fn parse_tag_def(pair: Pair<Rule>) -> Result<TagDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("tag missing name".to_string()))?
        .as_str()
        .to_string();

    let mut allow_list = Vec::new();
    let mut variables = Vec::new();
    for p in inner {
        match p.as_rule() {
            Rule::ident => allow_list.push(p.as_str().to_string()),
            Rule::variable_def => variables.push(parse_variable_def(p)?),
            _ => {}
        }
    }

    if variables.is_empty() {
        return Err(GraphemeError::parse_error(format!(
            "tag '{}' must declare at least one binding",
            name
        )));
    }

    Ok(TagDef {
        name,
        allow_list,
        variables,
    })
}

fn parse_using_mutability(pair: Pair<Rule>) -> Result<UsingMutability, GraphemeError> {
    match pair.as_str() {
        "const" => Ok(UsingMutability::Const),
        "mutable" => Ok(UsingMutability::Mutable),
        other => Err(GraphemeError::parse_error(format!(
            "unknown using mutability '{other}'"
        ))),
    }
}

fn parse_using_fields(pair: Pair<Rule>) -> Result<Vec<(String, Value)>, GraphemeError> {
    match pair.as_rule() {
        Rule::arg_list => {
            let mut fields = Vec::new();
            for arg in pair.into_inner() {
                let mut inner = arg.into_inner();
                let name = inner.next().unwrap().as_str().to_string();
                let value = parse_value(inner.next().unwrap())?;
                fields.push((name, value));
            }
            Ok(fields)
        }
        Rule::object_value => {
            let mut fields = Vec::new();
            for field in pair.into_inner() {
                let mut inner = field.into_inner();
                let name = inner.next().unwrap().as_str().to_string();
                let value = parse_value(inner.next().unwrap())?;
                fields.push((name, value));
            }
            Ok(fields)
        }
        r => Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
    }
}

fn parse_using_binding(pair: Pair<Rule>) -> Result<UsingBinding, GraphemeError> {
    let mut mutability = None;
    let mut idents = Vec::new();
    let mut fields = Vec::new();

    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::using_mutability => mutability = Some(parse_using_mutability(p)?),
            Rule::ident => idents.push(p.as_str().to_string()),
            Rule::arg_list | Rule::object_value => fields = parse_using_fields(p)?,
            _ => {}
        }
    }

    let (handle, tag) = match idents.as_slice() {
        [tag] => (None, tag.clone()),
        [handle, tag] => (Some(handle.clone()), tag.clone()),
        _ => {
            return Err(GraphemeError::parse_error(
                "using binding must be `tag(...)` or `$handle: tag(...)`".to_string(),
            ));
        }
    };

    Ok(UsingBinding {
        mutability,
        handle,
        tag,
        fields,
    })
}

fn parse_using_decl(pair: Pair<Rule>) -> Result<UsingDecl, GraphemeError> {
    let mut mutability = None;
    let mut handle = None;
    let mut tag = None;
    let mut fields = Vec::new();

    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::using_mutability => mutability = Some(parse_using_mutability(p)?),
            Rule::ident => {
                if handle.is_none() {
                    handle = Some(p.as_str().to_string());
                } else if tag.is_none() {
                    tag = Some(p.as_str().to_string());
                }
            }
            Rule::arg_list | Rule::object_value => fields = parse_using_fields(p)?,
            _ => {}
        }
    }

    Ok(UsingDecl {
        mutability: mutability.ok_or_else(|| {
            GraphemeError::parse_error("using decl requires const or mutable".to_string())
        })?,
        handle: handle.ok_or_else(|| {
            GraphemeError::parse_error("using decl missing handle name".to_string())
        })?,
        tag: tag.ok_or_else(|| GraphemeError::parse_error("using decl missing tag".to_string()))?,
        fields,
    })
}

fn parse_using_step(pair: Pair<Rule>, state: &mut ParseState) -> Result<UsingStep, GraphemeError> {
    let mut bindings = Vec::new();
    let mut pipelines = Vec::new();

    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::using_binding => bindings.push(parse_using_binding(p)?),
            Rule::pipeline => pipelines.push(parse_pipeline(p, state)?),
            _ => {}
        }
    }

    if bindings.is_empty() {
        return Err(GraphemeError::parse_error(
            "using step requires at least one binding".to_string(),
        ));
    }
    if pipelines.is_empty() {
        return Err(GraphemeError::parse_error(
            "using step requires a body pipeline".to_string(),
        ));
    }

    Ok(UsingStep {
        bindings,
        pipelines,
    })
}

fn parse_state_machine_def(pair: Pair<Rule>) -> Result<StateMachineDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("state_machine missing name".to_string()))?
        .as_str()
        .to_string();
    let enum_name = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("state_machine missing enum target".to_string()))?
        .as_str()
        .to_string();

    let mut terminals = Vec::new();
    let mut transitions = Vec::new();

    for entry in inner {
        match entry.as_rule() {
            Rule::state_terminal_def => {
                let terminal = entry
                    .into_inner()
                    .next()
                    .ok_or_else(|| {
                        GraphemeError::parse_error(
                            "state_machine terminal missing member".to_string(),
                        )
                    })?
                    .as_str()
                    .to_string();
                terminals.push(terminal);
            }
            Rule::state_transition_def => {
                let mut ti = entry.into_inner();
                let from = ti
                    .next()
                    .ok_or_else(|| {
                        GraphemeError::parse_error(
                            "state_machine transition missing from member".to_string(),
                        )
                    })?
                    .as_str()
                    .to_string();
                let to = ti
                    .next()
                    .ok_or_else(|| {
                        GraphemeError::parse_error(
                            "state_machine transition missing to member".to_string(),
                        )
                    })?
                    .as_str()
                    .to_string();
                transitions.push(StateTransitionDef { from, to });
            }
            _ => {}
        }
    }

    if transitions.is_empty() {
        return Err(GraphemeError::parse_error(format!(
            "state_machine '{}' must define at least one transition",
            name
        )));
    }

    Ok(StateMachineDef {
        name,
        enum_name,
        terminals,
        transitions,
    })
}

fn parse_type_def(pair: Pair<Rule>) -> Result<TypeDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let mut directives = vec![];
    let mut fields = vec![];

    for p in inner {
        match p.as_rule() {
            Rule::directive => directives.push(parse_directive(p)?),
            Rule::field_def => fields.push(parse_field_def(p)?),
            _ => {}
        }
    }

    Ok(TypeDef {
        name,
        fields,
        directives,
    })
}

fn parse_field_def(pair: Pair<Rule>) -> Result<FieldDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let type_ref = parse_type_ref(inner.next().unwrap())?;
    let directives = inner
        .filter(|p| p.as_rule() == Rule::directive)
        .map(parse_directive)
        .collect::<Result<_, _>>()?;

    Ok(FieldDef {
        name,
        type_ref,
        directives,
    })
}

// ── Type References ───────────────────────────────────────────

fn parse_type_params(pair: Pair<Rule>) -> Result<Vec<TypeParam>, GraphemeError> {
    let mut params = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for p in pair.into_inner() {
        if p.as_rule() != Rule::type_param {
            continue;
        }
        let mut it = p.into_inner();
        let name = it.next().unwrap().as_str().to_string();
        if !seen.insert(name.clone()) {
            return Err(GraphemeError::type_error(format!(
                "error[duplicate_type_param]: generic type parameter '{name}' is declared more than once"
            )));
        }
        let mut bounds = Vec::new();
        if let Some(bound_list) = it.next()
            && bound_list.as_rule() == Rule::type_bound_list
        {
            for b in bound_list.into_inner() {
                if b.as_rule() != Rule::type_bound {
                    continue;
                }
                let mut bi = b.into_inner();
                let bname = bi
                    .next()
                    .ok_or_else(|| GraphemeError::parse_error("type bound missing name"))?
                    .as_str()
                    .to_string();
                let bargs = match bi.next() {
                    Some(ta) if ta.as_rule() == Rule::type_args => parse_type_args(ta)?,
                    _ => Vec::new(),
                };
                let bound = TypeBound::from_contract_or_builtin(bname, bargs);
                if !bounds.contains(&bound) {
                    bounds.push(bound);
                }
            }
        }
        params.push(TypeParam { name, bounds });
    }
    Ok(params)
}

fn parse_type_args(pair: Pair<Rule>) -> Result<Vec<TypeRef>, GraphemeError> {
    pair.into_inner()
        .filter(|p| p.as_rule() == Rule::type_ref)
        .map(parse_type_ref)
        .collect()
}

fn parse_type_ref(pair: Pair<Rule>) -> Result<TypeRef, GraphemeError> {
    let mut inner = pair.into_inner().peekable();
    let is_ref = if inner.peek().is_some_and(|p| p.as_rule() == Rule::kw_ref) {
        inner.next();
        true
    } else {
        false
    };
    let base_pair = inner.next().unwrap();
    let base_text = base_pair.as_str().to_string();
    let mut ty = match base_pair.as_rule() {
        Rule::scalar_type => {
            let kind = ScalarKind::from_name(base_pair.as_str()).ok_or_else(|| {
                GraphemeError::parse_error(format!("unknown scalar: {}", base_pair.as_str()))
            })?;
            TypeRef::Scalar(kind)
        }
        Rule::id_type => {
            let entity_pair = base_pair
                .into_inner()
                .find(|p| p.as_rule() == Rule::type_ref)
                .unwrap();
            let entity_ty = parse_type_ref(entity_pair)?;
            TypeRef::Id(Box::new(entity_ty))
        }
        Rule::map_type => {
            let mut type_args = base_pair
                .into_inner()
                .filter(|p| p.as_rule() == Rule::type_ref);
            let key_ty = parse_type_ref(type_args.next().unwrap())?;
            let val_ty = parse_type_ref(type_args.next().unwrap())?;
            TypeRef::Map(Box::new(key_ty), Box::new(val_ty))
        }
        Rule::set_type => {
            let elem_pair = base_pair
                .into_inner()
                .find(|p| p.as_rule() == Rule::type_ref)
                .unwrap();
            let elem_ty = parse_type_ref(elem_pair)?;
            TypeRef::Set(Box::new(elem_ty))
        }
        Rule::list_type => {
            let inner_type = parse_type_ref(base_pair.into_inner().next().unwrap())?;
            TypeRef::List(Box::new(inner_type))
        }
        Rule::tuple_type => {
            let elems = base_pair
                .into_inner()
                .filter(|p| p.as_rule() == Rule::type_ref)
                .map(parse_type_ref)
                .collect::<Result<Vec<_>, _>>()?;
            TypeRef::Tuple(elems)
        }
        Rule::generic_named_type => {
            let mut gi = base_pair.into_inner();
            let name = gi.next().unwrap().as_str().to_string();
            let args = parse_type_args(gi.next().unwrap())?;
            TypeRef::Generic { name, args }
        }
        Rule::qualified_ident => TypeRef::Named(base_pair.as_str().to_string()),
        r => return Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
    };
    if is_ref {
        ty = TypeRef::Ref(Box::new(ty));
    }
    for suffix in inner {
        match suffix.as_rule() {
            Rule::type_opt => {
                ty = match ty {
                    TypeRef::Optional(_) | TypeRef::Scalar(ScalarKind::None) => ty,
                    other => TypeRef::Optional(Box::new(other)),
                };
            }
            Rule::type_removed_bang => {
                return Err(GraphemeError::parse_error(format!(
                    "error[removed_non_null]: trailing '!' on type '{base_text}!' was removed; types are non-optional by default (use '{base_text}?' for optional)"
                )));
            }
            r => return Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
        }
    }
    Ok(ty)
}

// ── Module Proposals ──────────────────────────────────────────

fn parse_module_proposal(pair: Pair<Rule>) -> Result<ModuleProposal, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let ops = inner.map(parse_op_def).collect::<Result<_, _>>()?;
    Ok(ModuleProposal { name, ops })
}

fn parse_op_def(pair: Pair<Rule>) -> Result<OpDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let kind_str = inner.next().unwrap().as_str();
    let kind = if kind_str == "query" {
        OpKind::Query
    } else {
        OpKind::Mutation
    };
    let name = inner.next().unwrap().as_str().to_string();

    let mut args = vec![];
    let mut returns = None;

    for p in inner {
        match p.as_rule() {
            Rule::type_arg_list => {
                for arg in p.into_inner() {
                    if arg.as_rule() == Rule::type_named_arg {
                        let mut ai = arg.into_inner();
                        let aname = ai.next().unwrap().as_str().to_string();
                        let atype = parse_type_ref(ai.next().unwrap())?;
                        args.push((aname, atype));
                    }
                }
            }
            Rule::type_ref => returns = Some(parse_type_ref(p)?),
            _ => {}
        }
    }

    Ok(OpDef {
        kind,
        name,
        args,
        returns: returns.ok_or_else(|| GraphemeError::parse_error("op_def missing return type"))?,
    })
}

// ── Queries, Mutations, Fragments, Subscriptions ──────────────

fn parse_query(pair: Pair<Rule>, state: &mut ParseState) -> Result<QueryDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let header = parse_operation_body(inner, state)?;
    Ok(QueryDef {
        name,
        type_params: header.type_params,
        variables: header.variables,
        signature: header.signature,
        throws: header.throws,
        directives: header.directives,
        pipelines: header.pipelines,
        statements: header.statements,
        data_query: header.data_query,
    })
}

fn parse_mutation(pair: Pair<Rule>, state: &mut ParseState) -> Result<MutationDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let header = parse_operation_body(inner, state)?;
    Ok(MutationDef {
        name,
        type_params: header.type_params,
        variables: header.variables,
        signature: header.signature,
        throws: header.throws,
        directives: header.directives,
        pipelines: header.pipelines,
        statements: header.statements,
        data_mutation: header.data_mutation,
    })
}

fn parse_task(
    pair: Pair<Rule>,
    state: &mut ParseState,
) -> Result<crate::ast::TaskDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let header = parse_operation_body(inner, state)?;
    Ok(crate::ast::TaskDef {
        name,
        type_params: header.type_params,
        variables: header.variables,
        signature: header.signature,
        throws: header.throws,
        directives: header.directives,
        pipelines: header.pipelines,
        statements: header.statements,
    })
}

fn parse_iterator(pair: Pair<Rule>, state: &mut ParseState) -> Result<IteratorDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name_pair = inner.next().unwrap();
    let span = Some(source_pos(&name_pair));
    let name = name_pair.as_str().to_string();
    let header = parse_operation_body(inner, state)?;
    if header.signature.is_none() && header.statements.is_empty() {
        return Err(GraphemeError::parse_error(format!(
            "iterator '{}' is missing required signature",
            name
        )));
    }
    Ok(IteratorDef {
        name,
        type_params: header.type_params,
        variables: header.variables,
        signature: header.signature,
        throws: header.throws,
        directives: header.directives,
        pipelines: header.pipelines,
        statements: header.statements,
        span,
    })
}

fn parse_fragment(pair: Pair<Rule>, state: &mut ParseState) -> Result<FragmentDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let header = parse_operation_body(inner, state)?;
    let signature = header.signature.ok_or_else(|| {
        GraphemeError::parse_error(format!("fragment '{}' is missing required signature", name))
    })?;
    let directives = header.directives;
    let pipelines = header.pipelines;
    if !header.throws.is_empty() {
        return Err(GraphemeError::parse_error(format!(
            "fragment '{name}' cannot declare throws"
        )));
    }

    if !directives.is_empty() {
        return Err(GraphemeError::parse_error(format!(
            "fragment '{}' does not support directives in Phase A",
            name
        )));
    }

    Ok(FragmentDef {
        name,
        signature,
        pipelines,
    })
}

fn parse_subscription(
    pair: Pair<Rule>,
    state: &mut ParseState,
) -> Result<SubscriptionDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let header = parse_operation_body(inner, state)?;
    Ok(SubscriptionDef {
        name,
        type_params: header.type_params,
        variables: header.variables,
        signature: header.signature,
        throws: header.throws,
        directives: header.directives,
        pipelines: header.pipelines,
        statements: header.statements,
    })
}

struct OperationBody {
    type_params: Vec<TypeParam>,
    variables: Vec<VariableDef>,
    signature: Option<ExecutableSignature>,
    throws: Vec<TypeRef>,
    directives: Vec<Directive>,
    pipelines: Vec<Pipeline>,
    statements: Vec<Stmt>,
    data_query: Option<DataQueryBody>,
    data_mutation: Option<DataMutationBody>,
}

/// Shared body parser for query/mutation/task/iterator/subscription.
fn parse_operation_body<'a>(
    inner: impl Iterator<Item = Pair<'a, Rule>>,
    state: &mut ParseState,
) -> Result<OperationBody, GraphemeError> {
    let mut type_params = vec![];
    let mut variables = vec![];
    let mut signature = None;
    let mut throws = vec![];
    let mut directives = vec![];
    let mut pipelines = vec![];
    let mut statements = vec![];
    let mut data_query = None;
    let mut data_mutation = None;

    for p in inner {
        match p.as_rule() {
            Rule::type_params => {
                type_params = parse_type_params(p)?;
            }
            Rule::variable_defs => {
                for vd in p.into_inner() {
                    if vd.as_rule() == Rule::op_param {
                        variables.push(parse_op_param(vd)?);
                    }
                }
            }
            Rule::executable_signature => {
                let (sig, sig_throws) = parse_executable_signature(p)?;
                signature = Some(sig);
                if !sig_throws.is_empty() {
                    if !throws.is_empty() {
                        return Err(GraphemeError::parse_error(
                            "throws is declared more than once".to_string(),
                        ));
                    }
                    throws = sig_throws;
                }
            }
            Rule::throws_clause => {
                if !throws.is_empty() {
                    return Err(GraphemeError::parse_error(
                        "throws is declared more than once".to_string(),
                    ));
                }
                throws = parse_throws_clause(p)?;
            }
            Rule::directive => directives.push(parse_directive(p)?),
            Rule::pipeline => pipelines.push(parse_pipeline(p, state)?),
            Rule::expr_body => pipelines.push(parse_expr_body(p)?),
            Rule::stmt_pipe_body => {
                let span = source_pos(&p);
                let expr = parse_stmt_pipe_expr(p)?;
                statements = vec![Stmt::Return {
                    expr: Some(expr),
                    span,
                }];
            }
            Rule::stmt_list => statements = parse_stmt_list(p)?,
            Rule::data_query_body => data_query = Some(parse_data_query_body(p)?),
            Rule::data_mutation_body => data_mutation = Some(parse_data_mutation_body(p)?),
            _ => {}
        }
    }

    if statements.is_empty()
        && data_query.is_none()
        && data_mutation.is_none()
        && let Some(expr) = pipeline_as_value_pipe(&pipelines, &variables)
    {
        statements = vec![Stmt::Return {
            expr: Some(expr),
            span: SourcePos { line: 0, column: 0 },
        }];
        pipelines.clear();
    }

    Ok(OperationBody {
        type_params,
        variables,
        signature,
        throws,
        directives,
        pipelines,
        statements,
        data_query,
        data_mutation,
    })
}

/// Reinterpret `{ param |> Fn(...) }` as a statement-body value pipe.
/// Workflow pipelines such as `{ PollJob |> Next() }` stay pipelines because
/// the first step is not a parameter of this executable.
fn pipeline_as_value_pipe(pipelines: &[Pipeline], variables: &[VariableDef]) -> Option<SExpr> {
    if pipelines.len() != 1 {
        return None;
    }
    let steps = &pipelines[0].steps;
    if steps.len() < 2 {
        return None;
    }
    let PipelineStep::Field(first) = &steps[0] else {
        return None;
    };
    if first.module.is_some()
        || !first.args.is_empty()
        || first.selection.is_some()
        || !first.directives.is_empty()
    {
        return None;
    }
    if !variables.iter().any(|v| v.name == first.name) {
        return None;
    }
    let mut expr = SExpr::Name(first.name.clone());
    for step in &steps[1..] {
        let PipelineStep::Field(call) = step else {
            return None;
        };
        if call.selection.is_some() || !call.directives.is_empty() {
            return None;
        }
        let mut args = Vec::with_capacity(call.args.len());
        for (name, value) in &call.args {
            args.push((name.clone(), value_to_sexpr(value)));
        }
        let right = SExpr::Call {
            module: call.module.clone(),
            name: call.name.clone(),
            type_args: Vec::new(),
            args,
        };
        expr = SExpr::Pipe {
            left: Box::new(expr),
            right: Box::new(right),
        };
    }
    Some(expr)
}

fn value_to_sexpr(value: &Value) -> SExpr {
    match value {
        Value::Symbol(name) => SExpr::Name(name.clone()),
        Value::Path(path) => {
            let mut parts = path.split('.');
            let first = parts.next().unwrap_or("");
            let mut expr = SExpr::Name(first.to_string());
            for field in parts {
                expr = SExpr::Field {
                    base: Box::new(expr),
                    field: field.to_string(),
                };
            }
            expr
        }
        Value::List(items) => SExpr::List(items.iter().map(value_to_sexpr).collect()),
        Value::Tuple(items) => SExpr::Tuple(items.iter().map(value_to_sexpr).collect()),
        Value::Object(fields) => SExpr::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), value_to_sexpr(v)))
                .collect(),
        ),
        Value::Map {
            key_ty,
            val_ty,
            entries,
        } => SExpr::Map {
            key_ty: key_ty.as_deref().cloned(),
            val_ty: val_ty.as_deref().cloned(),
            entries: entries
                .iter()
                .map(|(k, v)| (value_to_sexpr(k), value_to_sexpr(v)))
                .collect(),
        },
        Value::Set { elem_ty, items } => SExpr::Set {
            elem_ty: elem_ty.as_deref().cloned(),
            items: items.iter().map(value_to_sexpr).collect(),
        },
        Value::Expr(expr) => value_expr_to_sexpr(expr),
        other => SExpr::Value(other.clone()),
    }
}

fn value_expr_to_sexpr(expr: &ValueExpr) -> SExpr {
    match expr {
        ValueExpr::Unary(op, inner) => SExpr::Unary(*op, Box::new(value_to_sexpr(inner))),
        ValueExpr::Binary(op, left, right) => SExpr::Binary(
            *op,
            Box::new(value_to_sexpr(left)),
            Box::new(value_to_sexpr(right)),
        ),
        ValueExpr::Cast { expr, target_ty } => SExpr::Cast {
            expr: Box::new(value_to_sexpr(expr)),
            target_ty: target_ty.clone(),
        },
        ValueExpr::If(cond, then_v, else_v) => SExpr::If {
            cond: Box::new(value_to_sexpr(cond)),
            then_expr: Box::new(value_to_sexpr(then_v)),
            else_expr: Box::new(value_to_sexpr(else_v)),
        },
        ValueExpr::MethodCall {
            receiver,
            method,
            args,
        } => SExpr::MethodCall {
            receiver: Box::new(value_to_sexpr(receiver)),
            method: method.clone(),
            args: args.iter().map(|a| (None, value_to_sexpr(a))).collect(),
        },
        ValueExpr::TupleIndex { tuple, index } => SExpr::TupleIndex {
            tuple: Box::new(value_to_sexpr(tuple)),
            index: *index,
        },
    }
}

fn parse_database_def(pair: Pair<Rule>) -> Result<DatabaseDef, GraphemeError> {
    let span = Some(source_pos(&pair));
    let mut inner = pair.into_inner();
    let mut name = String::new();
    let mut tables = Vec::new();
    let mut relations = Vec::new();

    for p in inner.by_ref() {
        match p.as_rule() {
            Rule::ident if name.is_empty() => name = p.as_str().to_string(),
            Rule::database_table => {
                let tspan = Some(source_pos(&p));
                let mut ti = p
                    .into_inner()
                    .filter(|x| matches!(x.as_rule(), Rule::ident | Rule::qualified_ident));
                let table_name = ti.next().unwrap().as_str().to_string();
                let row_type = ti.next().unwrap().as_str().to_string();
                let key_field = ti.next().unwrap().as_str().to_string();
                tables.push(DatabaseTableDef {
                    name: table_name,
                    row_type,
                    key_field,
                    span: tspan,
                });
            }
            Rule::database_relation => {
                let rspan = Some(source_pos(&p));
                let mut ri = p.into_inner().filter(|x| x.as_rule() == Rule::ident);
                let from_table = ri.next().unwrap().as_str().to_string();
                let from_column = ri.next().unwrap().as_str().to_string();
                let to_table = ri.next().unwrap().as_str().to_string();
                let to_column = ri.next().unwrap().as_str().to_string();
                relations.push(DatabaseRelationDef {
                    from_table,
                    from_column,
                    to_table,
                    to_column,
                    span: rspan,
                });
            }
            _ => {}
        }
    }

    Ok(DatabaseDef {
        name,
        tables,
        relations,
        span,
    })
}

fn parse_data_assign_block(pair: Pair<Rule>) -> Result<Vec<(String, Value)>, GraphemeError> {
    let mut fields = Vec::new();
    for item in pair.into_inner() {
        if item.as_rule() == Rule::data_assign {
            let mut ai = item.into_inner();
            let k = ai.next().unwrap().as_str().to_string();
            let v = parse_value(ai.next().unwrap())?;
            fields.push((k, v));
        }
    }
    Ok(fields)
}

fn parse_data_query_body(pair: Pair<Rule>) -> Result<DataQueryBody, GraphemeError> {
    let span = Some(source_pos(&pair));
    let mut alias = String::new();
    let mut table = String::new();
    let mut joins = Vec::new();
    let mut filter = None;
    let mut order_by = Vec::new();
    let mut skip = None;
    let mut take = None;
    let mut select = None;

    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::ident => {
                if alias.is_empty() {
                    alias = p.as_str().to_string();
                } else {
                    table = p.as_str().to_string();
                }
            }
            Rule::data_join_clause => {
                let jspan = Some(source_pos(&p));
                let mut kind = DataJoinKind::Inner;
                let mut j_alias = String::new();
                let mut j_table = String::new();
                let mut on = None;
                for jp in p.into_inner() {
                    match jp.as_rule() {
                        Rule::data_join_kind => {
                            kind = if jp.into_inner().any(|k| k.as_rule() == Rule::kw_left) {
                                DataJoinKind::Left
                            } else {
                                DataJoinKind::Inner
                            };
                        }
                        Rule::ident => {
                            if j_alias.is_empty() {
                                j_alias = jp.as_str().to_string();
                            } else {
                                j_table = jp.as_str().to_string();
                            }
                        }
                        Rule::value => on = Some(parse_value(jp)?),
                        _ => {}
                    }
                }
                joins.push(DataJoinClause {
                    kind,
                    alias: j_alias,
                    table: j_table,
                    on: on.ok_or_else(|| {
                        GraphemeError::parse_error("join clause missing 'on' condition")
                    })?,
                    span: jspan,
                });
            }
            Rule::data_where_clause => {
                let val_pair = p.into_inner().find(|x| x.as_rule() == Rule::value).unwrap();
                filter = Some(parse_value(val_pair)?);
            }
            Rule::data_order_clause => {
                for item in p.into_inner() {
                    if item.as_rule() == Rule::data_order_item {
                        let mut expr = None;
                        let mut dir = DataSortDir::Asc;
                        for op in item.into_inner() {
                            match op.as_rule() {
                                Rule::value => expr = Some(parse_value(op)?),
                                Rule::data_sort_dir => {
                                    dir = if op.into_inner().any(|d| d.as_rule() == Rule::kw_desc) {
                                        DataSortDir::Desc
                                    } else {
                                        DataSortDir::Asc
                                    };
                                }
                                _ => {}
                            }
                        }
                        if let Some(expr) = expr {
                            order_by.push(DataOrderItem { expr, dir });
                        }
                    }
                }
            }
            Rule::data_skip_clause => {
                let val_pair = p.into_inner().find(|x| x.as_rule() == Rule::value).unwrap();
                skip = Some(parse_value(val_pair)?);
            }
            Rule::data_take_clause => {
                let val_pair = p.into_inner().find(|x| x.as_rule() == Rule::value).unwrap();
                take = Some(parse_value(val_pair)?);
            }
            Rule::data_select_clause => {
                for sp in p.into_inner() {
                    match sp.as_rule() {
                        Rule::data_struct_select => {
                            let mut si = sp.into_inner();
                            let type_name = si.next().unwrap().as_str().to_string();
                            let fields = parse_data_assign_block(si.next().unwrap())?;
                            select = Some(DataSelect::Struct { type_name, fields });
                        }
                        Rule::value => {
                            select = Some(DataSelect::Value(parse_value(sp)?));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    Ok(DataQueryBody {
        alias,
        table,
        joins,
        filter,
        order_by,
        skip,
        take,
        select: select.ok_or_else(|| {
            GraphemeError::parse_error("relational query missing 'select' clause")
        })?,
        span,
    })
}

fn parse_data_returning(pair: Pair<Rule>) -> DataReturning {
    for p in pair.into_inner() {
        if p.as_rule() == Rule::data_returning_mode
            && let Some(m) = p.into_inner().next()
        {
            return match m.as_rule() {
                Rule::kw_one => DataReturning::One,
                Rule::kw_many => DataReturning::Many,
                Rule::kw_count => DataReturning::Count,
                _ => DataReturning::None,
            };
        }
    }
    DataReturning::None
}

fn parse_data_mutation_body(pair: Pair<Rule>) -> Result<DataMutationBody, GraphemeError> {
    let span = Some(source_pos(&pair));
    let inner_body = pair.into_inner().next().unwrap();
    let kind = match inner_body.as_rule() {
        Rule::data_insert_body => DataMutationKind::Insert,
        Rule::data_update_body => DataMutationKind::Update,
        Rule::data_delete_body => DataMutationKind::Delete,
        other => {
            return Err(GraphemeError::parse_error(format!(
                "unexpected relational mutation rule: {other:?}"
            )));
        }
    };
    let mut table = String::new();
    let mut filter = None;
    let mut assignments = Vec::new();
    let mut returning = None;

    for p in inner_body.into_inner() {
        match p.as_rule() {
            Rule::ident if table.is_empty() => table = p.as_str().to_string(),
            Rule::data_where_clause => {
                let val_pair = p.into_inner().find(|x| x.as_rule() == Rule::value).unwrap();
                filter = Some(parse_value(val_pair)?);
            }
            Rule::data_assign_block => {
                assignments = parse_data_assign_block(p)?;
            }
            Rule::data_returning_clause => {
                returning = Some(parse_data_returning(p));
            }
            _ => {}
        }
    }

    Ok(DataMutationBody {
        kind,
        table,
        filter,
        assignments,
        returning,
        span,
    })
}

/// `{ expr }` lowers to one `core.value(value: expr)` step, whose output is the result.
fn parse_expr_body(pair: Pair<Rule>) -> Result<Pipeline, GraphemeError> {
    let value = parse_value(pair.into_inner().next().unwrap())?;
    Ok(Pipeline {
        steps: vec![PipelineStep::Field(FieldCall {
            module: Some("core".to_string()),
            name: "value".to_string(),
            args: vec![("value".to_string(), value)],
            directives: vec![],
            selection: None,
        })],
    })
}

fn parse_executable_signature(
    pair: Pair<Rule>,
) -> Result<(ExecutableSignature, Vec<TypeRef>), GraphemeError> {
    let mut input = None;
    let mut input_mut = false;
    let mut output = None;
    let mut return_on = Vec::new();
    let mut throws = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::sig_input => {
                for in_child in child.into_inner() {
                    match in_child.as_rule() {
                        Rule::kw_mut => input_mut = true,
                        Rule::type_ref => input = Some(parse_type_ref(in_child)?),
                        _ => {}
                    }
                }
            }
            Rule::throws_clause => throws = parse_throws_clause(child)?,
            Rule::sig_output => {
                for out_child in child.into_inner() {
                    match out_child.as_rule() {
                        Rule::type_ref => output = Some(parse_type_ref(out_child)?),
                        Rule::return_on_clause => {
                            for anchor in out_child.into_inner() {
                                if anchor.as_rule() == Rule::ident {
                                    return_on.push(anchor.as_str().to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let input = input.unwrap_or(TypeRef::Scalar(ScalarKind::Any));
    if input_mut && matches!(input, TypeRef::Ref(_)) {
        return Err(GraphemeError::type_error(
            "error[invalid_signature]: cannot combine 'mut' and 'ref' on receiver; use 'on mut Self' or 'on ref Self'".to_string(),
        ));
    }
    Ok((
        ExecutableSignature {
            input,
            input_mut,
            output,
            return_on,
        },
        throws,
    ))
}

fn parse_throws_clause(pair: Pair<Rule>) -> Result<Vec<TypeRef>, GraphemeError> {
    pair.into_inner()
        .filter(|child| child.as_rule() == Rule::type_ref)
        .map(parse_type_ref)
        .collect()
}

fn parse_op_param(pair: Pair<Rule>) -> Result<VariableDef, GraphemeError> {
    let mut bare = true;
    let mut is_mut = false;
    let mut name = None;
    let mut type_ref = None;
    let mut default = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::kw_mut => is_mut = true,
            Rule::dollar_token => bare = false,
            Rule::ident => name = Some(child.as_str().to_string()),
            Rule::type_ref => type_ref = Some(parse_type_ref(child)?),
            Rule::value => default = Some(parse_value(child)?),
            _ => {}
        }
    }
    let name = name.ok_or_else(|| GraphemeError::parse_error("parameter is missing a name"))?;
    let type_ref = match type_ref {
        Some(type_ref) => type_ref,
        None if bare => infer_param_type(&name, default.as_ref())?,
        None => {
            return Err(GraphemeError::parse_error(format!(
                "parameter '${name}' requires a type"
            )));
        }
    };
    Ok(VariableDef {
        name,
        type_ref,
        default,
        bare,
        is_mut,
    })
}

/// Literal defaults give a bare parameter its type. Anything else needs `: Type`.
fn infer_param_type(name: &str, default: Option<&Value>) -> Result<TypeRef, GraphemeError> {
    let Some(default) = default else {
        return Err(GraphemeError::parse_error(format!(
            "parameter '{name}' needs a type"
        )));
    };
    let kind = match default {
        Value::Int(_) => ScalarKind::Int,
        Value::Float(_) => ScalarKind::Float,
        Value::String(_) => ScalarKind::String,
        Value::Char(_) => ScalarKind::Char,
        Value::Bool(_) => ScalarKind::Bool,
        Value::None => ScalarKind::None,
        _ => {
            return Err(GraphemeError::parse_error(format!(
                "parameter '{name}' needs a type; only a literal default implies one"
            )));
        }
    };
    Ok(TypeRef::Scalar(kind))
}

fn parse_variable_def(pair: Pair<Rule>) -> Result<VariableDef, GraphemeError> {
    let mut inner = pair.into_inner();
    // grammar emits the ident directly after the $ ($ is silent in the pair)
    let name = inner.next().unwrap().as_str().to_string();
    let type_ref = parse_type_ref(inner.next().unwrap())?;
    let default = inner.next().map(parse_value).transpose()?;
    Ok(VariableDef {
        name,
        type_ref,
        default,
        bare: false,
        is_mut: false,
    })
}

// ── Pipeline ──────────────────────────────────────────────────

fn parse_pipeline(pair: Pair<Rule>, state: &mut ParseState) -> Result<Pipeline, GraphemeError> {
    let mut steps = vec![];

    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::match_step => steps.push(PipelineStep::Field(parse_match_step_as_match_call(
                p, state,
            )?)),
            Rule::if_step => {
                steps.push(PipelineStep::Field(parse_if_step_as_branch_call(p, state)?))
            }
            Rule::transition_step => steps.push(PipelineStep::Field(
                parse_transition_step_as_set_fields_call(p)?,
            )),
            Rule::apply_step => {
                steps.push(PipelineStep::Field(parse_apply_step_as_apply_lane_call(p)?))
            }
            Rule::set_step => {
                steps.push(PipelineStep::Field(parse_set_step_as_set_fields_call(p)?))
            }
            Rule::assert_step => steps.push(PipelineStep::Field(
                parse_assert_step_as_core_assert_call(p)?,
            )),
            Rule::struct_init_step => {
                steps.push(PipelineStep::StructInit(parse_struct_init_step(p)?))
            }
            Rule::using_step => steps.push(PipelineStep::Using(parse_using_step(p, state)?)),
            Rule::field_call => steps.push(PipelineStep::Field(parse_field_call(p)?)),
            Rule::call_step => steps.push(PipelineStep::Call(parse_call_step(p)?)),
            Rule::pipe_step => {
                let inner = p.into_inner().next().unwrap();
                match inner.as_rule() {
                    Rule::match_step => steps.push(PipelineStep::Field(
                        parse_match_step_as_match_call(inner, state)?,
                    )),
                    Rule::if_step => steps.push(PipelineStep::Field(parse_if_step_as_branch_call(
                        inner, state,
                    )?)),
                    Rule::transition_step => steps.push(PipelineStep::Field(
                        parse_transition_step_as_set_fields_call(inner)?,
                    )),
                    Rule::apply_step => steps.push(PipelineStep::Field(
                        parse_apply_step_as_apply_lane_call(inner)?,
                    )),
                    Rule::set_step => steps.push(PipelineStep::Field(
                        parse_set_step_as_set_fields_call(inner)?,
                    )),
                    Rule::assert_step => steps.push(PipelineStep::Field(
                        parse_assert_step_as_core_assert_call(inner)?,
                    )),
                    Rule::struct_init_step => {
                        steps.push(PipelineStep::StructInit(parse_struct_init_step(inner)?))
                    }
                    Rule::using_step => {
                        steps.push(PipelineStep::Using(parse_using_step(inner, state)?))
                    }
                    Rule::field_call => steps.push(PipelineStep::Field(parse_field_call(inner)?)),
                    Rule::call_step => steps.push(PipelineStep::Call(parse_call_step(inner)?)),
                    r => return Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
                }
            }
            _ => {}
        }
    }

    Ok(Pipeline { steps })
}

fn parse_match_step_as_match_call(
    pair: Pair<Rule>,
    state: &mut ParseState,
) -> Result<FieldCall, GraphemeError> {
    let (field_name, cases, default_target) = parse_match_spec(pair, state)?;

    let case_values = cases
        .into_iter()
        .map(|(eq, target)| {
            Value::Object(vec![("eq".to_string(), eq), ("then".to_string(), target)])
        })
        .collect::<Vec<_>>();

    Ok(FieldCall {
        module: Some("flow".to_string()),
        name: "match".to_string(),
        args: vec![
            ("field".to_string(), Value::String(field_name)),
            ("cases".to_string(), Value::List(case_values)),
            ("default".to_string(), default_target),
        ],
        directives: vec![],
        selection: None,
    })
}

type MatchSpec = (String, Vec<(Value, Value)>, Value);

fn parse_match_spec(pair: Pair<Rule>, state: &mut ParseState) -> Result<MatchSpec, GraphemeError> {
    let mut inner = pair.into_inner();
    let match_var = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("match-step missing variable".to_string()))?
        .as_str()
        .to_string();
    let field_name = parse_current_field_name(&match_var, "match-step")?;

    let mut cases = Vec::new();
    let mut default_target = None;

    for entry in inner {
        match entry.as_rule() {
            Rule::match_case => {
                let case_items = entry.into_inner().collect::<Vec<_>>();
                if case_items.len() < 2 {
                    return Err(GraphemeError::parse_error(
                        "match case requires at least one value and one target".to_string(),
                    ));
                }

                let target = parse_match_target_value(
                    case_items.last().cloned().ok_or_else(|| {
                        GraphemeError::parse_error("match case missing target".to_string())
                    })?,
                    state,
                )?;

                for value_pair in case_items
                    .into_iter()
                    .take_while(|p| p.as_rule() == Rule::value)
                {
                    let eq_value = parse_value(value_pair)?;
                    cases.push((eq_value, target.clone()));
                }
            }
            Rule::match_default => {
                let target_pair = entry.into_inner().next().ok_or_else(|| {
                    GraphemeError::parse_error("match default missing target".to_string())
                })?;
                default_target = Some(parse_match_target_value(target_pair, state)?);
            }
            _ => {}
        }
    }

    if cases.is_empty() {
        return Err(GraphemeError::parse_error(
            "match-step requires at least one case".to_string(),
        ));
    }

    let default_target = default_target.ok_or_else(|| {
        GraphemeError::parse_error("match-step requires a default target".to_string())
    })?;

    Ok((field_name, cases, default_target))
}

fn parse_set_step_as_set_fields_call(pair: Pair<Rule>) -> Result<FieldCall, GraphemeError> {
    let object = pair
        .into_inner()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("set-step missing object body".to_string()))?;

    let mut fields = Vec::new();
    for field in object.into_inner() {
        let mut fi = field.into_inner();
        let key = fi.next().unwrap().as_str().to_string();
        let value = parse_value(fi.next().unwrap())?;
        fields.push((key, value));
    }

    Ok(FieldCall {
        module: Some("core".to_string()),
        name: "set_fields".to_string(),
        args: vec![("fields".to_string(), Value::Object(fields))],
        directives: vec![],
        selection: None,
    })
}

/// Op emitted for `apply { ... }` with no lane; HIR lowering resolves it against the store.
pub(crate) const STORE_APPLY_OP: &str = "apply_store";

fn parse_apply_step_as_apply_lane_call(pair: Pair<Rule>) -> Result<FieldCall, GraphemeError> {
    let mut inner = pair.into_inner().peekable();
    if inner.peek().map(|p| p.as_rule()) == Some(Rule::object_value) {
        let object = inner.next().unwrap();
        let mut fields = Vec::new();
        for field in object.into_inner() {
            let mut fi = field.into_inner();
            let key = fi.next().unwrap().as_str().to_string();
            let value = parse_value(fi.next().unwrap())?;
            fields.push((key, value));
        }
        return Ok(FieldCall {
            module: Some("core".to_string()),
            name: STORE_APPLY_OP.to_string(),
            args: vec![("fields".to_string(), Value::Object(fields))],
            directives: vec![],
            selection: None,
        });
    }
    let lane = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("apply-step missing lane name".to_string()))?
        .as_str()
        .to_string();

    if lane != "state" && lane != "data" {
        return Err(GraphemeError::parse_error(format!(
            "apply-step lane must be 'state' or 'data', got '{}'",
            lane
        )));
    }

    let object = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("apply-step missing object body".to_string()))?;

    let mut fields = Vec::new();
    for field in object.into_inner() {
        let mut fi = field.into_inner();
        let key = fi.next().unwrap().as_str().to_string();
        let value = parse_value(fi.next().unwrap())?;
        fields.push((key, value));
    }

    Ok(FieldCall {
        module: Some("core".to_string()),
        name: "apply_lane".to_string(),
        args: vec![
            ("lane".to_string(), Value::String(lane)),
            ("fields".to_string(), Value::Object(fields)),
        ],
        directives: vec![],
        selection: None,
    })
}

fn parse_transition_step_as_set_fields_call(pair: Pair<Rule>) -> Result<FieldCall, GraphemeError> {
    let mut inner = pair.into_inner();
    let left_var = inner
        .next()
        .ok_or_else(|| {
            GraphemeError::parse_error("transition-step missing left variable".to_string())
        })?
        .as_str()
        .to_string();
    let to_value = parse_value(inner.next().ok_or_else(|| {
        GraphemeError::parse_error("transition-step missing target value".to_string())
    })?)?;
    let to_value = match to_value {
        Value::Symbol(member) => Value::String(member),
        other => other,
    };

    let field_name = parse_current_field_name(&left_var, "transition-step")?;
    let field_name = match field_name.strip_prefix("state.") {
        Some(root_field) => root_field.to_string(),
        None => field_name,
    };
    let mut fields = vec![(field_name, to_value)];

    if let Some(extra_obj) = inner.next() {
        for field in extra_obj.into_inner() {
            let mut fi = field.into_inner();
            let key = fi.next().unwrap().as_str().to_string();
            let value = parse_value(fi.next().unwrap())?;
            fields.push((key, value));
        }
    }

    Ok(FieldCall {
        module: Some("core".to_string()),
        name: TRANSITION_OP.to_string(),
        args: vec![("fields".to_string(), Value::Object(fields))],
        directives: vec![],
        selection: None,
    })
}

fn parse_match_target_value(
    pair: Pair<Rule>,
    state: &mut ParseState,
) -> Result<Value, GraphemeError> {
    let inner = if pair.as_rule() == Rule::match_target {
        pair.into_inner()
            .next()
            .ok_or_else(|| GraphemeError::parse_error("match target is empty".to_string()))?
    } else {
        pair
    };

    match inner.as_rule() {
        Rule::symbol_lit => Ok(Value::Symbol(inner.as_str().to_string())),
        Rule::branch_target => parse_branch_target_value(inner, state),
        Rule::match_step => {
            let (field_name, cases, default_target) = parse_match_spec(inner, state)?;
            let case_values = cases
                .into_iter()
                .map(|(eq, target)| {
                    Value::Object(vec![("eq".to_string(), eq), ("then".to_string(), target)])
                })
                .collect::<Vec<_>>();

            Ok(Value::Object(vec![(
                "$match".to_string(),
                Value::Object(vec![
                    ("field".to_string(), Value::String(field_name)),
                    ("cases".to_string(), Value::List(case_values)),
                    ("default".to_string(), default_target),
                ]),
            )]))
        }
        r => Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
    }
}

fn parse_branch_target_value(
    pair: Pair<Rule>,
    state: &mut ParseState,
) -> Result<Value, GraphemeError> {
    let inner = if pair.as_rule() == Rule::branch_target {
        pair.into_inner()
            .next()
            .ok_or_else(|| GraphemeError::parse_error("branch target is empty".to_string()))?
    } else {
        pair
    };

    match inner.as_rule() {
        Rule::symbol_lit => Ok(Value::Symbol(inner.as_str().to_string())),
        Rule::inline_target_pipeline => {
            if let Some(symbol) = extract_symbol_target_from_inline_pipeline(inner.clone())? {
                return Ok(Value::Symbol(symbol));
            }
            let steps = parse_inline_target_pipeline_steps(inner, state)?;
            let target = state.push_inline_target_iterator(steps);
            Ok(Value::Symbol(target))
        }
        Rule::inline_target_step
        | Rule::transition_step
        | Rule::apply_step
        | Rule::set_step
        | Rule::assert_step
        | Rule::struct_init_step
        | Rule::field_call
        | Rule::call_step
        | Rule::if_step
        | Rule::match_step => {
            if let Some(symbol) = extract_symbol_target_from_inline_step(inner.clone())? {
                return Ok(Value::Symbol(symbol));
            }
            let step = parse_inline_target_step(inner, state)?;
            let target = state.push_inline_target_iterator(vec![step]);
            Ok(Value::Symbol(target))
        }
        r => Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
    }
}

fn extract_symbol_target_from_inline_step(
    pair: Pair<Rule>,
) -> Result<Option<String>, GraphemeError> {
    let step_pair = if pair.as_rule() == Rule::inline_target_step {
        pair.into_inner()
            .next()
            .ok_or_else(|| GraphemeError::parse_error("inline target step is empty".to_string()))?
    } else {
        pair
    };

    match step_pair.as_rule() {
        Rule::field_call => {
            let call = parse_field_call(step_pair)?;
            if call.module.is_none()
                && call.args.is_empty()
                && call.directives.is_empty()
                && call.selection.is_none()
            {
                Ok(Some(call.name))
            } else {
                Ok(None)
            }
        }
        Rule::call_step => {
            let call = parse_call_step(step_pair)?;
            if call.args.is_empty() && call.directives.is_empty() && call.selection.is_none() {
                Ok(Some(call.target))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

fn extract_symbol_target_from_inline_pipeline(
    pair: Pair<Rule>,
) -> Result<Option<String>, GraphemeError> {
    let mut entries = pair.into_inner();
    let first = match entries.next() {
        Some(p) => p,
        None => return Ok(None),
    };

    if entries.next().is_some() {
        return Ok(None);
    }

    extract_symbol_target_from_inline_step(first)
}

fn parse_inline_target_pipeline_steps(
    pair: Pair<Rule>,
    state: &mut ParseState,
) -> Result<Vec<PipelineStep>, GraphemeError> {
    let mut steps = Vec::new();
    for entry in pair.into_inner() {
        match entry.as_rule() {
            Rule::inline_target_step => {
                let step = entry.into_inner().next().ok_or_else(|| {
                    GraphemeError::parse_error("inline target step is empty".to_string())
                })?;
                steps.push(parse_inline_target_step(step, state)?);
            }
            Rule::inline_target_pipe => {
                let step = entry.into_inner().next().ok_or_else(|| {
                    GraphemeError::parse_error("inline target pipe step is empty".to_string())
                })?;
                steps.push(parse_inline_target_step(step, state)?);
            }
            _ => {}
        }
    }
    Ok(steps)
}

fn parse_inline_target_step(
    pair: Pair<Rule>,
    state: &mut ParseState,
) -> Result<PipelineStep, GraphemeError> {
    let step_pair = if pair.as_rule() == Rule::inline_target_step {
        pair.into_inner()
            .next()
            .ok_or_else(|| GraphemeError::parse_error("inline target step is empty".to_string()))?
    } else {
        pair
    };

    match step_pair.as_rule() {
        Rule::transition_step => Ok(PipelineStep::Field(
            parse_transition_step_as_set_fields_call(step_pair)?,
        )),
        Rule::apply_step => Ok(PipelineStep::Field(parse_apply_step_as_apply_lane_call(
            step_pair,
        )?)),
        Rule::set_step => Ok(PipelineStep::Field(parse_set_step_as_set_fields_call(
            step_pair,
        )?)),
        Rule::assert_step => Ok(PipelineStep::Field(parse_assert_step_as_core_assert_call(
            step_pair,
        )?)),
        Rule::struct_init_step => Ok(PipelineStep::StructInit(parse_struct_init_step(step_pair)?)),
        Rule::field_call => Ok(PipelineStep::Field(parse_field_call(step_pair)?)),
        Rule::call_step => Ok(PipelineStep::Call(parse_call_step(step_pair)?)),
        Rule::if_step => Ok(PipelineStep::Field(parse_if_step_as_branch_call(
            step_pair, state,
        )?)),
        Rule::match_step => Ok(PipelineStep::Field(parse_match_step_as_match_call(
            step_pair, state,
        )?)),
        r => Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
    }
}

fn parse_if_step_as_branch_call(
    pair: Pair<Rule>,
    state: &mut ParseState,
) -> Result<FieldCall, GraphemeError> {
    let mut inner = pair.into_inner();
    let left_var = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("if-step missing left variable".to_string()))?
        .as_str()
        .to_string();
    let cmp = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("if-step missing comparator".to_string()))?
        .as_str()
        .to_string();
    let right_value =
        parse_value(inner.next().ok_or_else(|| {
            GraphemeError::parse_error("if-step missing right value".to_string())
        })?)?;
    let then_target = parse_branch_target_value(
        inner
            .next()
            .ok_or_else(|| GraphemeError::parse_error("if-step missing then target".to_string()))?,
        state,
    )?;
    let else_target = parse_branch_target_value(
        inner
            .next()
            .ok_or_else(|| GraphemeError::parse_error("if-step missing else target".to_string()))?,
        state,
    )?;

    let field_name = parse_current_field_name(&left_var, "if-step")?;

    let cmp_key = match cmp.as_str() {
        "==" => "eq",
        ">" => "gt",
        ">=" => "gte",
        "<" => "lt",
        "<=" => "lte",
        _ => {
            return Err(GraphemeError::parse_error(format!(
                "unsupported if-step comparator: {}",
                cmp
            )));
        }
    };

    let when = Value::Object(vec![
        ("field".to_string(), Value::String(field_name)),
        (cmp_key.to_string(), right_value),
    ]);

    Ok(FieldCall {
        module: Some("flow".to_string()),
        name: "branch".to_string(),
        args: vec![
            ("when".to_string(), when),
            ("then".to_string(), then_target),
            ("else".to_string(), else_target),
        ],
        directives: vec![],
        selection: None,
    })
}

fn parse_current_field_name(var_expr: &str, context: &str) -> Result<String, GraphemeError> {
    let var_name = var_expr.trim_start_matches('$');
    if let Some(path) = var_name.strip_prefix("current.") {
        return Ok(path.to_string());
    }

    if let Some(path) = var_name.strip_prefix("item.") {
        return Ok(format!("item.{path}"));
    }

    if let Some(path) = var_name.strip_prefix("state.") {
        return Ok(format!("state.{path}"));
    }

    if !var_name.is_empty() && !var_name.contains(':') {
        return Ok(format!("{BARE_FIELD_PREFIX}{var_name}"));
    }

    Err(GraphemeError::parse_error(format!(
        "{} expression must reference $state.<field> or $item.<field>",
        context
    )))
}

/// Marks a bare `$field` path in transition/if/match; HIR resolves it against the store in scope.
pub(crate) const BARE_FIELD_PREFIX: &str = "$bare:";

/// Op emitted for `transition`; HIR lowering checks it against the store and lowers it to `set_fields`.
pub(crate) const TRANSITION_OP: &str = "transition_fields";

fn parse_struct_init_step(pair: Pair<Rule>) -> Result<StructInitStep, GraphemeError> {
    let mut inner = pair.into_inner();
    let type_name = inner.next().unwrap().as_str().to_string();
    let object = inner.next().ok_or_else(|| {
        GraphemeError::parse_error("struct initializer missing object body".to_string())
    })?;

    let mut fields = Vec::new();
    for field in object.into_inner() {
        let mut fi = field.into_inner();
        let key = fi.next().unwrap().as_str().to_string();
        let value = parse_value(fi.next().unwrap())?;
        fields.push((key, value));
    }

    Ok(StructInitStep { type_name, fields })
}

fn parse_call_step(pair: Pair<Rule>) -> Result<CallStep, GraphemeError> {
    let mut target = String::new();
    let mut args = vec![];
    let mut directives = vec![];
    let mut selection = None;

    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::ident | Rule::qualified_ident => {
                target = p.as_str().to_string();
            }
            Rule::arg_list => {
                for arg in p.into_inner() {
                    if arg.as_rule() == Rule::named_arg {
                        args.push(parse_named_arg(arg)?);
                    }
                }
            }
            Rule::directive => directives.push(parse_directive(p)?),
            Rule::selection_set => selection = Some(parse_selection_set(p)?),
            _ => {}
        }
    }

    Ok(CallStep {
        target,
        args,
        directives,
        selection,
    })
}

// ── Field Calls ───────────────────────────────────────────────

fn parse_field_call(pair: Pair<Rule>) -> Result<FieldCall, GraphemeError> {
    let mut module = None;
    let mut name = String::new();
    let mut args = vec![];
    let mut directives = vec![];
    let mut selection = None;

    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::module_prefix => {
                // module_prefix = { ident ~ "." }
                module = Some(p.into_inner().next().unwrap().as_str().to_string());
            }
            Rule::ident => {
                name = p.as_str().to_string();
            }
            Rule::arg_list => {
                for arg in p.into_inner() {
                    if arg.as_rule() == Rule::named_arg {
                        args.push(parse_named_arg(arg)?);
                    }
                }
            }
            Rule::directive => directives.push(parse_directive(p)?),
            Rule::selection_set => selection = Some(parse_selection_set(p)?),
            _ => {}
        }
    }

    Ok(FieldCall {
        module,
        name,
        args,
        directives,
        selection,
    })
}

fn parse_named_arg(pair: Pair<Rule>) -> Result<(String, Value), GraphemeError> {
    let mut inner = pair.into_inner();
    let key = inner.next().unwrap().as_str().to_string();
    let val = parse_value(inner.next().unwrap())?;
    Ok((key, val))
}

// ── Selection Sets ────────────────────────────────────────────

fn parse_selection_set(pair: Pair<Rule>) -> Result<SelectionSet, GraphemeError> {
    let fields = pair
        .into_inner()
        .map(|p| {
            let selected = if p.as_rule() == Rule::selected_field {
                p.into_inner().next().unwrap()
            } else {
                p
            };
            parse_selected_field(selected)
        })
        .collect::<Result<_, _>>()?;
    Ok(SelectionSet { fields })
}

fn parse_selected_field(pair: Pair<Rule>) -> Result<SelectedField, GraphemeError> {
    match pair.as_rule() {
        Rule::spread_field => {
            let name = pair.into_inner().next().unwrap().as_str().to_string();
            Ok(SelectedField::Spread(name))
        }
        Rule::state_field => {
            let selectors = pair
                .into_inner()
                .map(|p| match p.as_str() {
                    "current" => Ok(StateSelector::Current),
                    "diff" => Ok(StateSelector::Diff),
                    "errors" => Ok(StateSelector::Errors),
                    "pipeline" => Ok(StateSelector::Pipeline),
                    "proposed" => Ok(StateSelector::Proposed),
                    s => Err(GraphemeError::parse_error(format!(
                        "unknown state selector: {s}"
                    ))),
                })
                .collect::<Result<_, _>>()?;
            Ok(SelectedField::State(selectors))
        }
        Rule::aliased_field => {
            let mut inner = pair.into_inner();
            let alias = inner.next().unwrap().as_str().to_string();
            let fc = parse_field_call(inner.next().unwrap())?;
            Ok(SelectedField::Aliased(alias, Box::new(fc)))
        }
        Rule::plain_field => {
            let inner = pair.into_inner().next().unwrap();
            match inner.as_rule() {
                Rule::field_call => Ok(SelectedField::Plain(parse_field_call(inner)?)),
                Rule::ident => Ok(SelectedField::Bare(inner.as_str().to_string())),
                r => Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
            }
        }
        r => Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
    }
}

// ── Values ────────────────────────────────────────────────────

fn is_operator_rule(rule: &Rule) -> bool {
    matches!(
        rule,
        Rule::or_op | Rule::and_op | Rule::value_cmp_op | Rule::add_op | Rule::mul_op
    )
}

/// Reports the binary-operator alternatives after a value as one "operator".
fn parse_failure(error: pest::error::Error<Rule>) -> GraphemeError {
    let span = span_of_pest(&error);
    let message = readable_parse_error(error);
    match span {
        Some(span) => GraphemeError::parse_error_at(message, span),
        None => GraphemeError::parse_error(message),
    }
}

fn span_of_pest(error: &pest::error::Error<Rule>) -> Option<crate::error::SourceSpan> {
    use pest::error::LineColLocation;
    let (start, end) = match error.line_col {
        LineColLocation::Pos(start) => (start, start),
        LineColLocation::Span(start, end) => (start, end),
    };
    Some(crate::error::SourceSpan {
        line: start.0 as u32,
        column: start.1 as u32,
        end_line: end.0 as u32,
        end_column: end.1 as u32,
    })
}

fn readable_parse_error(mut error: pest::error::Error<Rule>) -> String {
    if let pest::error::ErrorVariant::ParsingError { positives, .. } = &mut error.variant {
        let mut seen_operator = false;
        positives.retain(|rule| {
            if !is_operator_rule(rule) {
                return true;
            }
            !std::mem::replace(&mut seen_operator, true)
        });
    }
    error
        .renamed_rules(|rule| {
            if is_operator_rule(rule) {
                "operator".to_string()
            } else {
                format!("{rule:?}")
            }
        })
        .to_string()
}

fn parse_value(pair: Pair<Rule>) -> Result<Value, GraphemeError> {
    let inner = pair.into_inner().next().unwrap();
    parse_value_expr(inner)
}

fn parse_value_expr(pair: Pair<Rule>) -> Result<Value, GraphemeError> {
    match pair.as_rule() {
        Rule::value | Rule::paren_value => parse_value_expr(pair.into_inner().next().unwrap()),
        Rule::if_value => {
            let mut operands = pair
                .into_inner()
                .filter(|p| p.as_rule() == Rule::value)
                .map(parse_value);
            let cond = operands.next().unwrap()?;
            let then = operands.next().unwrap()?;
            let otherwise = operands.next().unwrap()?;
            Ok(Value::Expr(Box::new(ValueExpr::If(cond, then, otherwise))))
        }
        Rule::coalesce_value => {
            let mut operands: Vec<Value> = pair
                .into_inner()
                .filter(|p| p.as_rule() != Rule::coalesce_op)
                .map(parse_value_expr)
                .collect::<Result<_, _>>()?;
            let mut acc = operands.pop().unwrap();
            while let Some(left) = operands.pop() {
                acc = Value::Expr(Box::new(ValueExpr::Binary(BinaryOp::Coalesce, left, acc)));
            }
            Ok(acc)
        }
        Rule::or_value
        | Rule::and_value
        | Rule::cmp_value
        | Rule::bitor_value
        | Rule::bitxor_value
        | Rule::bitand_value
        | Rule::shift_value
        | Rule::add_value
        | Rule::mul_value => {
            let mut inner = pair.into_inner();
            let mut left = parse_value_expr(inner.next().unwrap())?;
            while let Some(op) = inner.next() {
                let op = BinaryOp::from_token(op.as_str().trim()).ok_or_else(|| {
                    GraphemeError::parse_error(format!("unknown operator '{}'", op.as_str()))
                })?;
                let right = parse_value_expr(inner.next().unwrap())?;
                left = Value::Expr(Box::new(ValueExpr::Binary(op, left, right)));
            }
            Ok(left)
        }
        Rule::cast_value => {
            let mut inner = pair.into_inner();
            let mut expr = parse_value_expr(inner.next().unwrap())?;
            while let Some(next) = inner.next() {
                if next.as_rule() == Rule::kw_as {
                    let ty_pair = inner.next().unwrap();
                    let target_ty = parse_type_ref(ty_pair)?;
                    expr = Value::Expr(Box::new(ValueExpr::Cast {
                        expr: Box::new(expr),
                        target_ty,
                    }));
                }
            }
            Ok(expr)
        }
        Rule::unary_value => {
            let mut ops = Vec::new();
            let mut operand_pair = None;
            for p in pair.into_inner() {
                if p.as_rule() == Rule::unary_op {
                    ops.push(match p.as_str().trim() {
                        "!" => UnaryOp::Not,
                        "~" => UnaryOp::BitNot,
                        _ => UnaryOp::Neg,
                    });
                } else {
                    operand_pair = Some(p);
                }
            }
            let operand_pair = operand_pair.unwrap();
            let mut value = if ops.last() == Some(&UnaryOp::Neg) {
                if let Some(neg_lit) = try_parse_negated_postfix_literal(&operand_pair)? {
                    ops.pop();
                    neg_lit
                } else {
                    parse_value_expr(operand_pair)?
                }
            } else {
                parse_value_expr(operand_pair)?
            };
            for op in ops.into_iter().rev() {
                value = match (op, value) {
                    (UnaryOp::Neg, Value::Int(v)) => Value::Int(-v),
                    (UnaryOp::Neg, Value::Float(v)) => Value::Float(-v),
                    (UnaryOp::Neg, Value::SizedFloat { value: v, kind }) => {
                        Value::SizedFloat { value: -v, kind }
                    }
                    (op, operand) => Value::Expr(Box::new(ValueExpr::Unary(op, operand))),
                };
            }
            Ok(value)
        }
        Rule::postfix_value => {
            let mut inner = pair.into_inner();
            let mut value = parse_value_atom(inner.next().unwrap())?;
            for call in inner {
                match call.as_rule() {
                    Rule::value_method_call => {
                        let mut ci = call.into_inner();
                        let method = ci.next().unwrap().as_str().to_string();
                        let args = match ci.next() {
                            Some(arg_pair) => arg_pair
                                .into_inner()
                                .map(parse_value)
                                .collect::<Result<Vec<_>, _>>()?,
                            None => Vec::new(),
                        };
                        value = Value::Expr(Box::new(ValueExpr::MethodCall {
                            receiver: Box::new(value),
                            method,
                            args,
                        }));
                    }
                    Rule::value_tuple_index => {
                        let raw_idx = call.as_str().trim_start_matches('.');
                        let index = raw_idx.parse::<usize>().map_err(|_| {
                            GraphemeError::parse_error(format!("invalid tuple index '.{raw_idx}'"))
                        })?;
                        value = Value::Expr(Box::new(ValueExpr::TupleIndex {
                            tuple: Box::new(value),
                            index,
                        }));
                    }
                    _ => {}
                }
            }
            Ok(value)
        }
        _ => parse_value_atom(pair),
    }
}

fn parse_path(pair: Pair<Rule>) -> String {
    pair.into_inner()
        .filter(|part| matches!(part.as_rule(), Rule::ident | Rule::qualified_ident))
        .map(|part| part.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

fn parse_value_atom(inner: Pair<Rule>) -> Result<Value, GraphemeError> {
    match inner.as_rule() {
        Rule::paren_value => parse_value_expr(inner),
        Rule::tuple_value => {
            let elems = inner
                .into_inner()
                .map(parse_value)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Value::Tuple(elems))
        }
        Rule::variant_tuple_value => {
            let mut it = inner.into_inner();
            let path = it.next().unwrap().as_str();
            let (enum_name, variant) = path.split_once("::").unwrap();
            let args = it.map(parse_value).collect::<Result<Vec<_>, _>>()?;
            Ok(Value::Variant {
                enum_name: enum_name.to_string(),
                variant: variant.to_string(),
                payload: ValueVariantPayload::Tuple(args),
            })
        }
        Rule::variant_record_value => {
            let mut it = inner.into_inner();
            let path = it.next().unwrap().as_str();
            let (enum_name, variant) = path.split_once("::").unwrap();
            let mut fields = Vec::new();
            for field in it {
                if field.as_rule() == Rule::object_field {
                    let mut fi = field.into_inner();
                    let k = fi.next().unwrap().as_str().to_string();
                    let v = parse_value(fi.next().unwrap())?;
                    fields.push((k, v));
                }
            }
            Ok(Value::Variant {
                enum_name: enum_name.to_string(),
                variant: variant.to_string(),
                payload: ValueVariantPayload::Record(fields),
            })
        }
        Rule::variant_path => {
            let path = inner.as_str();
            let (enum_name, variant) = path.split_once("::").unwrap();
            Ok(Value::Variant {
                enum_name: enum_name.to_string(),
                variant: variant.to_string(),
                payload: ValueVariantPayload::Unit,
            })
        }
        Rule::int_lit => parse_int_literal(inner.as_str()),
        Rule::float_lit => parse_float_literal(inner.as_str()),
        Rule::bool_lit => Ok(Value::Bool(inner.as_str() == "true")),
        Rule::none_lit => Ok(Value::None),
        Rule::removed_null_lit => Err(GraphemeError::parse_error(
            "error[removed_null]: 'null' was removed in favor of 'None'".to_string(),
        )),
        Rule::string_lit => Ok(Value::String(parse_string_lit(inner))),
        Rule::char_lit => Ok(Value::Char(parse_char_lit(inner)?)),
        Rule::variable => {
            // variable includes full token, e.g. "$name" or "$current.value".
            let name = inner.as_str().trim_start_matches('$').to_string();
            Ok(Value::Variable(name))
        }
        Rule::path_value => Ok(Value::Path(parse_path(inner))),
        Rule::symbol_lit => Ok(Value::Symbol(inner.as_str().to_string())),
        Rule::list_value => {
            let items = inner
                .into_inner()
                .map(parse_value)
                .collect::<Result<_, _>>()?;
            Ok(Value::List(items))
        }
        Rule::map_value => {
            let mut types = Vec::new();
            let mut entries = Vec::new();
            for p in inner.into_inner() {
                match p.as_rule() {
                    Rule::type_ref => types.push(parse_type_ref(p)?),
                    Rule::map_value_entry => {
                        let mut ei = p.into_inner();
                        let k = parse_value(ei.next().unwrap())?;
                        let v = parse_value(ei.next().unwrap())?;
                        entries.push((k, v));
                    }
                    _ => {}
                }
            }
            let (key_ty, val_ty) = if types.len() == 2 {
                let mut it = types.into_iter();
                (
                    Some(Box::new(it.next().unwrap())),
                    Some(Box::new(it.next().unwrap())),
                )
            } else {
                (None, None)
            };
            Ok(Value::Map {
                key_ty,
                val_ty,
                entries,
            })
        }
        Rule::set_value => {
            let mut elem_ty = None;
            let mut items = Vec::new();
            for p in inner.into_inner() {
                match p.as_rule() {
                    Rule::type_ref => elem_ty = Some(Box::new(parse_type_ref(p)?)),
                    Rule::value => items.push(parse_value(p)?),
                    _ => {}
                }
            }
            Ok(Value::Set { elem_ty, items })
        }
        Rule::object_value => {
            let fields = inner
                .into_inner()
                .map(|f| {
                    let mut fi = f.into_inner();
                    let key = fi.next().unwrap().as_str().to_string();
                    let val = parse_value(fi.next().unwrap())?;
                    Ok((key, val))
                })
                .collect::<Result<_, _>>()?;
            Ok(Value::Object(fields))
        }
        r => Err(GraphemeError::UnexpectedRule(format!("{r:?}"))),
    }
}

// ── Directives ────────────────────────────────────────────────

fn parse_directive(pair: Pair<Rule>) -> Result<Directive, GraphemeError> {
    let mut inner = pair.into_inner();
    let raw_name = inner.next().unwrap().as_str().to_string();
    let name = match raw_name.as_str() {
        "r" => "retry".to_string(),
        "t" => "timeout".to_string(),
        _ => raw_name,
    };
    let mut args = Vec::new();

    for p in inner {
        match p.as_rule() {
            Rule::arg_list => {
                for arg in p.into_inner() {
                    if arg.as_rule() == Rule::named_arg {
                        args.push(parse_named_arg(arg)?);
                    }
                }
            }
            Rule::object_value => {
                for field in p.into_inner() {
                    let mut fi = field.into_inner();
                    let key = fi.next().unwrap().as_str().to_string();
                    let value = parse_value(fi.next().unwrap())?;
                    args.push((key, value));
                }
            }
            _ => {}
        }
    }

    Ok(Directive { name, args })
}

// ── Statement bodies ──────────────────────────────────────────

fn parse_error_def(pair: Pair<Rule>) -> Result<ErrorDef, GraphemeError> {
    let mut name = None;
    let mut fields = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::ident => name = Some(child.as_str().to_string()),
            Rule::error_fields => {
                for field in child.into_inner() {
                    if field.as_rule() == Rule::error_field {
                        fields.push(parse_error_field(field)?);
                    }
                }
            }
            _ => {}
        }
    }
    let name = name.ok_or_else(|| GraphemeError::parse_error("error type is missing a name"))?;
    if fields
        .iter()
        .filter(|field| field.name == "message")
        .count()
        > 1
    {
        return Err(GraphemeError::parse_error(format!(
            "error '{name}' declares 'message' more than once"
        )));
    }
    if let Some(message) = fields.iter().find(|field| field.name == "message") {
        let is_string = matches!(message.type_ref, TypeRef::Scalar(ScalarKind::String));
        if !is_string {
            return Err(GraphemeError::parse_error(format!(
                "error '{name}' field 'message' must be String"
            )));
        }
    } else {
        fields.push(StructFieldDef {
            name: "message".to_string(),
            type_ref: TypeRef::Scalar(ScalarKind::String),
            optional: false,
        });
    }
    let mut seen = std::collections::HashSet::new();
    for field in &fields {
        if !seen.insert(field.name.clone()) {
            return Err(GraphemeError::parse_error(format!(
                "error '{name}' declares field '{}' more than once",
                field.name
            )));
        }
    }
    Ok(ErrorDef { name, fields })
}

fn parse_error_field(pair: Pair<Rule>) -> Result<StructFieldDef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner.next().unwrap().as_str().to_string();
    let type_ref = parse_type_ref(inner.next().unwrap())?;
    Ok(StructFieldDef {
        name,
        type_ref,
        optional: false,
    })
}

fn parse_stmt_list(pair: Pair<Rule>) -> Result<Vec<Stmt>, GraphemeError> {
    pair.into_inner()
        .filter(|child| child.as_rule() == Rule::stmt)
        .map(parse_stmt)
        .collect()
}

fn parse_stmt(pair: Pair<Rule>) -> Result<Stmt, GraphemeError> {
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("empty statement".to_string()))?;
    let span = source_pos(&inner);
    match inner.as_rule() {
        Rule::let_tuple_stmt => parse_let_tuple_stmt(inner, span),
        Rule::let_stmt => parse_let_stmt(inner, span),
        Rule::assign_stmt => parse_assign_stmt(inner, span),
        Rule::while_stmt => parse_while_stmt(inner, span),
        Rule::loop_stmt => parse_loop_stmt(inner, span),
        Rule::for_stmt => parse_for_stmt(inner, span),
        Rule::break_stmt => Ok(Stmt::Break { span }),
        Rule::continue_stmt => Ok(Stmt::Continue { span }),
        Rule::fail_stmt => parse_fail_stmt(inner, span),
        Rule::if_stmt => parse_if_stmt(inner, span),
        Rule::match_stmt => parse_match_stmt(inner, span),
        Rule::return_stmt => parse_return_stmt(inner, span),
        Rule::assert_stmt => parse_assert_stmt(inner, span),
        Rule::expr_stmt => Ok(Stmt::Expr {
            expr: parse_expr_stmt(inner)?,
            span,
        }),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_let_tuple_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut names = Vec::new();
    let mut ty = None;
    let mut expr = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::ident => names.push(child.as_str().to_string()),
            Rule::type_ref => ty = Some(parse_type_ref(child)?),
            Rule::stmt_expr => expr = Some(parse_stmt_expr(child)?),
            _ => {}
        }
    }
    Ok(Stmt::LetTuple {
        names,
        ty,
        expr: expr
            .ok_or_else(|| GraphemeError::parse_error("let tuple is missing an expression"))?,
        span,
    })
}

fn parse_let_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut mutable = false;
    let mut name = None;
    let mut ty = None;
    let mut expr = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::kw_mut => mutable = true,
            Rule::ident => name = Some(child.as_str().to_string()),
            Rule::type_ref => ty = Some(parse_type_ref(child)?),
            Rule::stmt_expr => expr = Some(parse_stmt_expr(child)?),
            _ => {}
        }
    }
    Ok(Stmt::Let {
        name: name.ok_or_else(|| GraphemeError::parse_error("let is missing a name"))?,
        ty,
        expr: expr.ok_or_else(|| GraphemeError::parse_error("let is missing an expression"))?,
        mutable,
        span,
    })
}

fn parse_assign_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut target = None;
    let mut fields = Vec::new();
    let mut op = None;
    let mut expr = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::assign_target => {
                let mut parts = child.into_inner();
                target = parts.next().map(|p| p.as_str().to_string());
                fields = parts.map(|p| p.as_str().to_string()).collect();
            }
            Rule::assign_op => {
                op = match child.as_str() {
                    "+=" => Some(BinaryOp::Add),
                    "-=" => Some(BinaryOp::Sub),
                    "*=" => Some(BinaryOp::Mul),
                    "/=" => Some(BinaryOp::Div),
                    "&=" => Some(BinaryOp::BitAnd),
                    "|=" => Some(BinaryOp::BitOr),
                    "^=" => Some(BinaryOp::BitXor),
                    "<<=" => Some(BinaryOp::Shl),
                    ">>=" => Some(BinaryOp::Shr),
                    _ => None,
                };
            }
            Rule::stmt_expr => expr = Some(parse_stmt_expr(child)?),
            _ => {}
        }
    }
    let target =
        target.ok_or_else(|| GraphemeError::parse_error("assignment is missing a target"))?;
    let rhs =
        expr.ok_or_else(|| GraphemeError::parse_error("assignment is missing a value expression"))?;
    let final_expr = if let Some(bin_op) = op {
        let mut lhs = SExpr::Name(target.clone());
        for f in &fields {
            lhs = SExpr::Field {
                base: Box::new(lhs),
                field: f.clone(),
            };
        }
        SExpr::Binary(bin_op, Box::new(lhs), Box::new(rhs))
    } else {
        rhs
    };
    Ok(Stmt::Assign {
        target,
        fields,
        expr: final_expr,
        span,
    })
}

fn parse_loop_max(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    let expr = pair
        .into_inner()
        .find(|p| p.as_rule() == Rule::stmt_expr)
        .ok_or_else(|| GraphemeError::parse_error("@max(...) is missing an expression"))?;
    parse_stmt_expr(expr)
}

fn parse_while_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut max = None;
    let mut cond = None;
    let mut body = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::loop_max => max = Some(parse_loop_max(child)?),
            Rule::stmt_expr => cond = Some(parse_stmt_expr(child)?),
            Rule::stmt_block => body = parse_stmt_block(child)?,
            _ => {}
        }
    }
    Ok(Stmt::While {
        cond: cond.ok_or_else(|| GraphemeError::parse_error("while is missing a condition"))?,
        max,
        body,
        span,
    })
}

fn parse_loop_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut max = None;
    let mut body = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::loop_max => max = Some(parse_loop_max(child)?),
            Rule::stmt_block => body = parse_stmt_block(child)?,
            _ => {}
        }
    }
    Ok(Stmt::Loop { max, body, span })
}

fn parse_for_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut binding = None;
    let mut iterable = None;
    let mut body = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::for_stmt_binding => {
                let inner = child
                    .into_inner()
                    .next()
                    .ok_or_else(|| GraphemeError::parse_error("for is missing a binding"))?;
                binding = Some(match inner.as_rule() {
                    Rule::for_ref_binding => {
                        let name = inner
                            .into_inner()
                            .find(|p| p.as_rule() == Rule::ident)
                            .unwrap()
                            .as_str()
                            .to_string();
                        ForBinding::Ref(name)
                    }
                    Rule::for_tuple_binding => {
                        let names = inner
                            .into_inner()
                            .filter(|p| p.as_rule() == Rule::ident)
                            .map(|p| p.as_str().to_string())
                            .collect();
                        ForBinding::Tuple(names)
                    }
                    Rule::for_indexed_binding => {
                        let mut idents = inner
                            .into_inner()
                            .filter(|p| p.as_rule() == Rule::ident)
                            .map(|p| p.as_str().to_string());
                        let item = idents.next().unwrap();
                        let index = idents.next().unwrap();
                        ForBinding::Indexed { item, index }
                    }
                    Rule::ident => ForBinding::Single(inner.as_str().to_string()),
                    other => return Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
                });
            }
            Rule::for_iterable => {
                let inner = child
                    .into_inner()
                    .next()
                    .ok_or_else(|| GraphemeError::parse_error("for is missing an iterable"))?;
                iterable = Some(match inner.as_rule() {
                    Rule::for_range_inclusive => {
                        let mut exprs = inner
                            .into_inner()
                            .filter(|p| p.as_rule() == Rule::stmt_expr);
                        let start = parse_stmt_expr(exprs.next().unwrap())?;
                        let end = parse_stmt_expr(exprs.next().unwrap())?;
                        ForIterable::Range {
                            start,
                            end,
                            inclusive: true,
                        }
                    }
                    Rule::for_range_exclusive => {
                        let mut exprs = inner
                            .into_inner()
                            .filter(|p| p.as_rule() == Rule::stmt_expr);
                        let start = parse_stmt_expr(exprs.next().unwrap())?;
                        let end = parse_stmt_expr(exprs.next().unwrap())?;
                        ForIterable::Range {
                            start,
                            end,
                            inclusive: false,
                        }
                    }
                    Rule::stmt_expr => ForIterable::Collection(parse_stmt_expr(inner)?),
                    other => return Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
                });
            }
            Rule::stmt_block => body = parse_stmt_block(child)?,
            _ => {}
        }
    }
    Ok(Stmt::For {
        binding: binding.ok_or_else(|| GraphemeError::parse_error("for is missing a binding"))?,
        iterable: iterable
            .ok_or_else(|| GraphemeError::parse_error("for is missing an iterable"))?,
        body,
        span,
    })
}

fn parse_fail_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut name = None;
    let mut fields = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::ident | Rule::qualified_ident => name = Some(child.as_str().to_string()),
            Rule::stmt_brace => fields = Some(parse_stmt_fields(child)?),
            _ => {}
        }
    }
    Ok(Stmt::Fail {
        name: name.ok_or_else(|| GraphemeError::parse_error("fail is missing an error name"))?,
        fields: fields.unwrap_or_default(),
        span,
    })
}

fn parse_if_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut expr = None;
    let mut is_test = None;
    let mut blocks = Vec::new();
    let mut else_if = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::stmt_expr => expr = Some(parse_stmt_expr(child)?),
            Rule::is_test => is_test = Some(parse_is_test(child)?),
            Rule::stmt_block => blocks.push(parse_stmt_block(child)?),
            Rule::if_stmt => {
                let span = source_pos(&child);
                else_if = Some(parse_if_stmt(child, span)?);
            }
            _ => {}
        }
    }
    let expr = expr.ok_or_else(|| GraphemeError::parse_error("if is missing a condition"))?;
    let then_body = blocks.first().cloned().unwrap_or_default();
    let else_body = if let Some(stmt) = else_if {
        Some(vec![stmt])
    } else {
        blocks.get(1).cloned()
    };
    let cond = match is_test {
        Some(ParsedIsTest::None) => Cond::IsNone { expr },
        Some(ParsedIsTest::Typed(ty_name, binding)) => Cond::Is {
            expr,
            ty_name,
            binding,
        },
        None => Cond::Expr(expr),
    };
    Ok(Stmt::If {
        cond,
        then_body,
        else_body,
        span,
    })
}

enum ParsedIsTest {
    None,
    Typed(String, String),
}

fn parse_is_test(pair: Pair<Rule>) -> Result<ParsedIsTest, GraphemeError> {
    let mut ty = None;
    let mut binding = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::none_lit => return Ok(ParsedIsTest::None),
            Rule::type_ref => ty = Some(named_type(parse_type_ref(child)?, "is")?),
            Rule::ident => binding = Some(child.as_str().to_string()),
            _ => {}
        }
    }
    Ok(ParsedIsTest::Typed(
        ty.ok_or_else(|| GraphemeError::parse_error("'is' is missing a type"))?,
        binding.ok_or_else(|| GraphemeError::parse_error("'is' is missing a binding"))?,
    ))
}

fn parse_match_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut scrutinee = None;
    let mut arms = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::stmt_expr => scrutinee = Some(parse_stmt_expr(child)?),
            Rule::match_arm => arms.push(parse_match_arm(child)?),
            _ => {}
        }
    }
    Ok(Stmt::Match {
        scrutinee: scrutinee
            .ok_or_else(|| GraphemeError::parse_error("match is missing an expression"))?,
        arms,
        span,
    })
}

fn parse_match_arm(pair: Pair<Rule>) -> Result<MatchArm, GraphemeError> {
    let mut pattern = None;
    let mut expr = None;
    let mut block = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::match_pattern => pattern = Some(parse_match_pattern(child)?),
            Rule::match_arm_body => {
                let body = child.into_inner().next().ok_or_else(|| {
                    GraphemeError::parse_error("match arm is missing a body".to_string())
                })?;
                match body.as_rule() {
                    Rule::stmt_block => block = Some(parse_stmt_block(body)?),
                    Rule::stmt_expr => expr = Some(parse_stmt_expr(body)?),
                    other => {
                        return Err(GraphemeError::UnexpectedRule(format!("{other:?}")));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(MatchArm {
        pattern: pattern
            .ok_or_else(|| GraphemeError::parse_error("match arm is missing a pattern"))?,
        expr,
        block,
    })
}

fn parse_variant_path_pair(pair: Pair<Rule>) -> Result<(String, String), GraphemeError> {
    let mut idents = Vec::new();
    for c in pair.into_inner() {
        if c.as_rule() == Rule::ident {
            idents.push(c.as_str().to_string());
        }
    }
    if idents.len() == 2 {
        Ok((idents.remove(0), idents.remove(0)))
    } else {
        Err(GraphemeError::parse_error(
            "variant pattern must have form Enum::Variant".to_string(),
        ))
    }
}

fn parse_match_pattern(pair: Pair<Rule>) -> Result<MatchPattern, GraphemeError> {
    let mut alternatives = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::match_single_pattern {
            alternatives.push(parse_match_single_pattern(child)?);
        }
    }
    match alternatives.len() {
        0 => Ok(MatchPattern::Wildcard),
        1 => Ok(alternatives.pop().unwrap()),
        _ => Ok(MatchPattern::Or(alternatives)),
    }
}

fn parse_match_literal(pair: Pair<Rule>) -> Result<Value, GraphemeError> {
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("empty match literal".to_string()))?;
    match inner.as_rule() {
        Rule::char_lit => Ok(Value::Char(parse_char_lit(inner)?)),
        Rule::string_lit => Ok(Value::String(parse_string_lit(inner))),
        Rule::int_lit => parse_int_literal(inner.as_str()),
        Rule::match_bool_lit => Ok(Value::Bool(inner.as_str() == "true")),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_match_single_pattern(pair: Pair<Rule>) -> Result<MatchPattern, GraphemeError> {
    let mut ty = None;
    let mut binding = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::match_wildcard => return Ok(MatchPattern::Wildcard),
            Rule::none_lit => return Ok(MatchPattern::None),
            Rule::match_literal => return Ok(MatchPattern::Literal(parse_match_literal(child)?)),
            Rule::match_variant_unit => {
                let (enum_name, variant) =
                    parse_variant_path_pair(child.into_inner().next().unwrap())?;
                return Ok(MatchPattern::VariantUnit { enum_name, variant });
            }
            Rule::match_variant_tuple => {
                let mut it = child.into_inner();
                let (enum_name, variant) = parse_variant_path_pair(it.next().unwrap())?;
                let bindings = it.map(|p| p.as_str().to_string()).collect();
                return Ok(MatchPattern::VariantTuple {
                    enum_name,
                    variant,
                    bindings,
                });
            }
            Rule::match_variant_record => {
                let mut it = child.into_inner();
                let (enum_name, variant) = parse_variant_path_pair(it.next().unwrap())?;
                let mut fields = Vec::new();
                for f in it {
                    if f.as_rule() == Rule::match_record_field {
                        let mut fi = f.into_inner();
                        let field_name = fi.next().unwrap().as_str().to_string();
                        let bind_name = fi
                            .next()
                            .map(|p| p.as_str().to_string())
                            .unwrap_or_else(|| field_name.clone());
                        fields.push((field_name, bind_name));
                    }
                }
                return Ok(MatchPattern::VariantRecord {
                    enum_name,
                    variant,
                    fields,
                });
            }
            Rule::type_ref => ty = Some(named_type(parse_type_ref(child)?, "match")?),
            Rule::ident => binding = Some(child.as_str().to_string()),
            _ => {}
        }
    }
    match (ty, binding) {
        (None, None) => Ok(MatchPattern::Wildcard),
        (Some(name), Some(binding)) => Ok(MatchPattern::Type { name, binding }),
        _ => Err(GraphemeError::parse_error(
            "match pattern must be '_', 'None', a literal, Enum::Variant(...), or Type(name)"
                .to_string(),
        )),
    }
}

fn parse_return_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let expr = pair
        .into_inner()
        .find(|child| child.as_rule() == Rule::stmt_expr)
        .map(parse_stmt_expr)
        .transpose()?;
    Ok(Stmt::Return { expr, span })
}

fn parse_expr_stmt(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    let mut inner = pair.into_inner();
    let path = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("expression statement is empty".to_string()))?;
    let expr = parse_stmt_path(path)?;
    apply_stmt_postfix(expr, inner)
}

fn parse_stmt_block(pair: Pair<Rule>) -> Result<Vec<Stmt>, GraphemeError> {
    pair.into_inner()
        .filter(|child| child.as_rule() == Rule::stmt)
        .map(parse_stmt)
        .collect()
}

fn parse_stmt_fields(pair: Pair<Rule>) -> Result<Vec<(String, SExpr)>, GraphemeError> {
    let mut fields = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::stmt_field_list {
            for named in child.into_inner() {
                if named.as_rule() == Rule::stmt_named {
                    fields.push(parse_stmt_named(named)?);
                }
            }
        }
    }
    Ok(fields)
}

fn parse_stmt_named(pair: Pair<Rule>) -> Result<(String, SExpr), GraphemeError> {
    let mut name = None;
    let mut expr = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::ident => name = Some(child.as_str().to_string()),
            Rule::stmt_expr => expr = Some(parse_stmt_expr(child)?),
            _ => {}
        }
    }
    Ok((
        name.ok_or_else(|| GraphemeError::parse_error("field is missing a name"))?,
        expr.ok_or_else(|| GraphemeError::parse_error("field is missing a value"))?,
    ))
}

fn named_type(type_ref: TypeRef, what: &str) -> Result<String, GraphemeError> {
    match type_ref {
        TypeRef::Named(name) => Ok(name),
        _ => Err(GraphemeError::parse_error(format!(
            "{what} expects a named type"
        ))),
    }
}

fn parse_stmt_expr(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("empty expression".to_string()))?;
    parse_stmt_expr_rule(inner)
}

fn parse_stmt_expr_rule(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    match pair.as_rule() {
        Rule::stmt_expr | Rule::stmt_paren => {
            parse_stmt_expr_rule(pair.into_inner().next().unwrap())
        }
        Rule::stmt_pipe_expr | Rule::stmt_pipe_body => parse_stmt_pipe_expr(pair),
        Rule::stmt_if_expr => {
            let mut parts = pair.into_inner().filter(|child| {
                matches!(
                    child.as_rule(),
                    Rule::stmt_coalesce_expr | Rule::stmt_or_expr | Rule::stmt_expr
                )
            });
            let cond = parse_stmt_expr_rule(parts.next().unwrap())?;
            let then_expr = parse_stmt_expr_rule(parts.next().unwrap())?;
            let else_expr = parse_stmt_expr_rule(parts.next().unwrap())?;
            Ok(SExpr::If {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
            })
        }
        Rule::stmt_match_expr => {
            let mut scrutinee = None;
            let mut arms = Vec::new();
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::stmt_coalesce_expr | Rule::stmt_or_expr => {
                        scrutinee = Some(parse_stmt_expr_rule(child)?)
                    }
                    Rule::match_arm => arms.push(parse_match_arm(child)?),
                    _ => {}
                }
            }
            Ok(SExpr::Match {
                scrutinee: Box::new(scrutinee.ok_or_else(|| {
                    GraphemeError::parse_error("match is missing an expression".to_string())
                })?),
                arms,
            })
        }
        Rule::stmt_coalesce_expr => {
            let mut operands: Vec<SExpr> = pair
                .into_inner()
                .filter(|child| child.as_rule() != Rule::coalesce_op)
                .map(parse_stmt_expr_rule)
                .collect::<Result<_, _>>()?;
            let mut acc = operands.pop().unwrap();
            while let Some(left) = operands.pop() {
                acc = SExpr::Binary(BinaryOp::Coalesce, Box::new(left), Box::new(acc));
            }
            Ok(acc)
        }
        Rule::stmt_or_expr
        | Rule::stmt_and_expr
        | Rule::stmt_cmp_expr
        | Rule::stmt_bitor_expr
        | Rule::stmt_bitxor_expr
        | Rule::stmt_bitand_expr
        | Rule::stmt_shift_expr
        | Rule::stmt_add_expr
        | Rule::stmt_mul_expr => parse_stmt_binary(pair),
        Rule::stmt_cast_expr => {
            let mut inner = pair.into_inner();
            let mut expr = parse_stmt_expr_rule(inner.next().unwrap())?;
            while let Some(next) = inner.next() {
                if next.as_rule() == Rule::kw_as {
                    let ty_pair = inner.next().unwrap();
                    let target_ty = parse_type_ref(ty_pair)?;
                    expr = SExpr::Cast {
                        expr: Box::new(expr),
                        target_ty,
                    };
                }
            }
            Ok(expr)
        }
        Rule::stmt_unary_expr => parse_stmt_unary(pair),
        Rule::stmt_postfix => parse_stmt_postfix(pair),
        Rule::stmt_pipe_rhs => parse_stmt_expr_rule(pair.into_inner().next().unwrap()),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_stmt_pipe_expr(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    let mut inner = pair.into_inner().filter(|child| {
        matches!(
            child.as_rule(),
            Rule::stmt_coalesce_expr | Rule::stmt_pipe_rhs | Rule::stmt_postfix
        )
    });
    let mut left = parse_stmt_expr_rule(inner.next().ok_or_else(|| {
        GraphemeError::parse_error("pipe expression is missing a left-hand side".to_string())
    })?)?;
    for rhs_pair in inner {
        let right = parse_stmt_expr_rule(rhs_pair)?;
        if !pipe_rhs_is_call(&right) {
            return Err(GraphemeError::parse_error(
                "error[invalid_pipe]: right-hand side of '|>' must be a function call such as 'Fn(...)', 'Mod.Fn(...)', or 'Mod::Fn(...)'"
                    .to_string(),
            ));
        }
        left = SExpr::Pipe {
            left: Box::new(left),
            right: Box::new(right),
        };
    }
    Ok(left)
}

fn pipe_rhs_is_call(expr: &SExpr) -> bool {
    match expr {
        SExpr::Call { .. } | SExpr::MethodCall { .. } => true,
        SExpr::Question(inner) => pipe_rhs_is_call(inner),
        _ => false,
    }
}

fn parse_stmt_binary(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    let mut inner = pair.into_inner();
    let mut left = parse_stmt_expr_rule(inner.next().unwrap())?;
    while let Some(op_pair) = inner.next() {
        let op = BinaryOp::from_token(op_pair.as_str().trim()).ok_or_else(|| {
            GraphemeError::parse_error(format!("unknown operator '{}'", op_pair.as_str()))
        })?;
        let right = parse_stmt_expr_rule(inner.next().unwrap())?;
        left = SExpr::Binary(op, Box::new(left), Box::new(right));
    }
    Ok(left)
}

fn parse_stmt_unary(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    let mut ops = Vec::new();
    let mut operand_pair = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::stmt_move_expr => {
                let inner = child
                    .into_inner()
                    .find(|p| p.as_rule() == Rule::stmt_postfix)
                    .ok_or_else(|| GraphemeError::parse_error("move expression is empty"))?;
                return Ok(SExpr::Move(Box::new(parse_stmt_postfix(inner)?)));
            }
            Rule::stmt_ref_expr => {
                let inner = child
                    .into_inner()
                    .find(|p| p.as_rule() == Rule::stmt_postfix)
                    .ok_or_else(|| GraphemeError::parse_error("ref expression is empty"))?;
                return Ok(SExpr::Ref(Box::new(parse_stmt_postfix(inner)?)));
            }
            Rule::stmt_mut_arg => {
                let inner = child
                    .into_inner()
                    .find(|p| p.as_rule() == Rule::stmt_postfix)
                    .ok_or_else(|| GraphemeError::parse_error("mut argument is empty"))?;
                return Ok(SExpr::MutArg(Box::new(parse_stmt_postfix(inner)?)));
            }
            Rule::stmt_unary_op => {
                ops.push(match child.as_str().trim() {
                    "!" => UnaryOp::Not,
                    "~" => UnaryOp::BitNot,
                    _ => UnaryOp::Neg,
                });
            }
            _ => {
                operand_pair = Some(child);
            }
        }
    }
    let operand_pair =
        operand_pair.ok_or_else(|| GraphemeError::parse_error("unary expression is empty"))?;
    let mut expr = if ops.last() == Some(&UnaryOp::Neg) {
        if let Some(neg_lit) = try_parse_negated_postfix_literal(&operand_pair)? {
            ops.pop();
            SExpr::Value(neg_lit)
        } else {
            parse_stmt_expr_rule(operand_pair)?
        }
    } else {
        parse_stmt_expr_rule(operand_pair)?
    };
    for op in ops.into_iter().rev() {
        expr = match (op, expr) {
            (UnaryOp::Neg, SExpr::Value(Value::Int(value))) => SExpr::Value(Value::Int(-value)),
            (UnaryOp::Neg, SExpr::Value(Value::Float(value))) => SExpr::Value(Value::Float(-value)),
            (UnaryOp::Neg, SExpr::Value(Value::SizedFloat { value, kind })) => {
                SExpr::Value(Value::SizedFloat {
                    value: -value,
                    kind,
                })
            }
            (op, operand) => SExpr::Unary(op, Box::new(operand)),
        };
    }
    Ok(expr)
}

fn parse_stmt_postfix(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    let mut inner = pair.into_inner();
    let atom = inner.next().unwrap();
    let expr = parse_stmt_atom(atom)?;
    apply_stmt_postfix(expr, inner)
}

fn apply_stmt_postfix<'a>(
    mut expr: SExpr,
    ops: impl Iterator<Item = Pair<'a, Rule>>,
) -> Result<SExpr, GraphemeError> {
    for op in ops {
        match op.as_rule() {
            Rule::stmt_question => {
                expr = SExpr::Question(Box::new(expr));
            }
            Rule::stmt_postfix_index => {
                let raw_idx = op.as_str().trim_start_matches('.');
                let index = raw_idx.parse::<usize>().map_err(|_| {
                    GraphemeError::parse_error(format!("invalid tuple index '.{raw_idx}'"))
                })?;
                expr = SExpr::TupleIndex {
                    tuple: Box::new(expr),
                    index,
                };
            }
            Rule::stmt_postfix_field => {
                let field = op.into_inner().next().unwrap().as_str().to_string();
                expr = SExpr::Field {
                    base: Box::new(expr),
                    field,
                };
            }
            Rule::stmt_postfix_method => {
                let mut mi = op.into_inner();
                let method = mi.next().unwrap().as_str().to_string();
                let args = match mi.next() {
                    Some(args_pair) => parse_stmt_call_args(args_pair)?,
                    None => Vec::new(),
                };
                if let SExpr::Name(mod_name) = &expr
                    && !args.is_empty()
                    && args.iter().all(|(n, _)| n.is_some())
                {
                    let named = args.into_iter().map(|(n, e)| (n.unwrap(), e)).collect();
                    expr = SExpr::Call {
                        module: Some(mod_name.clone()),
                        name: method,
                        type_args: Vec::new(),
                        args: named,
                    };
                } else {
                    expr = SExpr::MethodCall {
                        receiver: Box::new(expr),
                        method,
                        args,
                    };
                }
            }
            _ => {}
        }
    }
    Ok(expr)
}

fn parse_stmt_call_args(pair: Pair<Rule>) -> Result<Vec<(Option<String>, SExpr)>, GraphemeError> {
    let mut out = Vec::new();
    for item in pair.into_inner() {
        if item.as_rule() == Rule::stmt_arg_item {
            let mut it = item.into_inner();
            let first = it.next().unwrap();
            if first.as_rule() == Rule::ident {
                let name = first.as_str().to_string();
                let value = parse_stmt_expr(it.next().unwrap())?;
                out.push((Some(name), value));
            } else {
                let value = parse_stmt_expr(first)?;
                out.push((None, value));
            }
        }
    }
    Ok(out)
}

fn parse_stmt_atom(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    match pair.as_rule() {
        Rule::string_lit => Ok(SExpr::Value(Value::String(parse_string_lit(pair)))),
        Rule::char_lit => Ok(SExpr::Value(Value::Char(parse_char_lit(pair)?))),
        Rule::int_lit => Ok(SExpr::Value(parse_int_literal(pair.as_str())?)),
        Rule::float_lit => Ok(SExpr::Value(parse_float_literal(pair.as_str())?)),
        Rule::bool_lit => Ok(SExpr::Value(Value::Bool(pair.as_str() == "true"))),
        Rule::none_lit => Ok(SExpr::Value(Value::None)),
        Rule::removed_null_lit => Err(GraphemeError::parse_error(
            "error[removed_null]: 'null' was removed in favor of 'None'".to_string(),
        )),
        Rule::variable => {
            let name = pair.as_str().trim_start_matches('$').to_string();
            Ok(SExpr::Value(Value::Variable(name)))
        }
        Rule::stmt_tuple_lit => {
            let elems = pair
                .into_inner()
                .map(parse_stmt_expr)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(SExpr::Tuple(elems))
        }
        Rule::stmt_paren => parse_stmt_expr_rule(pair),
        Rule::stmt_list_lit => {
            let items = pair
                .into_inner()
                .map(parse_stmt_expr)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(SExpr::List(items))
        }
        Rule::stmt_map_lit => {
            let mut types = Vec::new();
            let mut entries = Vec::new();
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::type_ref => types.push(parse_type_ref(child)?),
                    Rule::stmt_map_entry => {
                        let mut ei = child.into_inner();
                        let k = parse_stmt_expr(ei.next().unwrap())?;
                        let v = parse_stmt_expr(ei.next().unwrap())?;
                        entries.push((k, v));
                    }
                    _ => {}
                }
            }
            let (key_ty, val_ty) = if types.len() == 2 {
                let mut it = types.into_iter();
                (it.next(), it.next())
            } else {
                (None, None)
            };
            Ok(SExpr::Map {
                key_ty,
                val_ty,
                entries,
            })
        }
        Rule::stmt_set_lit => {
            let mut elem_ty = None;
            let mut items = Vec::new();
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::type_ref => elem_ty = Some(parse_type_ref(child)?),
                    Rule::stmt_expr => items.push(parse_stmt_expr(child)?),
                    _ => {}
                }
            }
            Ok(SExpr::Set { elem_ty, items })
        }
        Rule::stmt_object => Ok(SExpr::Object(parse_stmt_fields(pair)?)),
        Rule::stmt_path => parse_stmt_path(pair),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_stmt_path(pair: Pair<Rule>) -> Result<SExpr, GraphemeError> {
    let mut inner = pair.into_inner().peekable();
    if let Some(first) = inner.peek() {
        if first.as_rule() == Rule::stmt_generic_variant {
            let gv = inner.next().unwrap();
            let mut enum_name = None;
            let mut type_args = Vec::new();
            let mut variant = None;
            let mut call_args = None;
            let mut fields = None;
            for child in gv.into_inner() {
                match child.as_rule() {
                    Rule::qualified_ident => enum_name = Some(child.as_str().to_string()),
                    Rule::type_args => type_args = parse_type_args(child)?,
                    Rule::ident => variant = Some(child.as_str().to_string()),
                    Rule::stmt_call_args => call_args = Some(parse_stmt_call_args(child)?),
                    Rule::stmt_brace => fields = Some(parse_stmt_fields(child)?),
                    _ => {}
                }
            }
            let enum_name = enum_name.ok_or_else(|| {
                GraphemeError::parse_error("generic variant is missing enum name")
            })?;
            let variant = variant.ok_or_else(|| {
                GraphemeError::parse_error("generic variant is missing variant name")
            })?;
            return match (call_args, fields) {
                (None, None) => Ok(SExpr::VariantUnit {
                    enum_name,
                    type_args,
                    variant,
                }),
                (Some(args), None) => {
                    let any_named = args.iter().any(|(n, _)| n.is_some());
                    let any_pos = args.iter().any(|(n, _)| n.is_none());
                    if any_named && any_pos {
                        return Err(GraphemeError::parse_error(format!(
                            "call '{enum_name}::{variant}(...)' cannot mix named and positional arguments"
                        )));
                    }
                    if any_named {
                        Ok(SExpr::Call {
                            module: None,
                            name: format!("{enum_name}::{variant}"),
                            type_args,
                            args: args.into_iter().map(|(n, e)| (n.unwrap(), e)).collect(),
                        })
                    } else {
                        Ok(SExpr::VariantTuple {
                            enum_name,
                            type_args,
                            variant,
                            args: args.into_iter().map(|(_, e)| e).collect(),
                        })
                    }
                }
                (None, Some(fields)) => Ok(SExpr::Struct {
                    name: format!("{enum_name}::{variant}"),
                    type_args,
                    fields,
                }),
                (Some(_), Some(_)) => Err(GraphemeError::parse_error(
                    "variant constructor cannot have both (...) and {...}".to_string(),
                )),
            };
        }
        if first.as_rule() == Rule::stmt_generic_app {
            let ga = inner.next().unwrap();
            let mut name = None;
            let mut type_args = Vec::new();
            let mut call_args = None;
            let mut fields = None;
            for child in ga.into_inner() {
                match child.as_rule() {
                    Rule::qualified_ident => name = Some(child.as_str().to_string()),
                    Rule::type_args => type_args = parse_type_args(child)?,
                    Rule::stmt_call_args => call_args = Some(parse_stmt_call_args(child)?),
                    Rule::stmt_brace => fields = Some(parse_stmt_fields(child)?),
                    _ => {}
                }
            }
            let name = name.ok_or_else(|| {
                GraphemeError::parse_error("generic expression is missing a name")
            })?;
            return match (call_args, fields) {
                (Some(args), None) => {
                    let has_positional = args.iter().any(|(n, _)| n.is_none());
                    if has_positional {
                        return Err(GraphemeError::parse_error(format!(
                            "call to '{name}' requires named arguments (key: value)"
                        )));
                    }
                    let named = args.into_iter().map(|(n, e)| (n.unwrap(), e)).collect();
                    Ok(SExpr::Call {
                        module: None,
                        name,
                        type_args,
                        args: named,
                    })
                }
                (None, Some(fields)) => Ok(SExpr::Struct {
                    name,
                    type_args,
                    fields,
                }),
                _ => Err(GraphemeError::parse_error(
                    "generic application requires call arguments (...) or struct fields {...}"
                        .to_string(),
                )),
            };
        }
    }

    let mut name = None;
    let mut call_args = None;
    let mut fields = None;
    for child in inner {
        match child.as_rule() {
            Rule::ident | Rule::qualified_ident => name = Some(child.as_str().to_string()),
            Rule::stmt_call_args => call_args = Some(parse_stmt_call_args(child)?),
            Rule::stmt_args => {
                let named = parse_stmt_fields(child)?
                    .into_iter()
                    .map(|(k, v)| (Some(k), v))
                    .collect();
                call_args = Some(named);
            }
            Rule::stmt_brace => fields = Some(parse_stmt_fields(child)?),
            _ => {}
        }
    }
    let Some(name) = name else {
        return Err(GraphemeError::parse_error("expression is missing a name"));
    };
    if call_args.is_some() && fields.is_some() {
        return Err(GraphemeError::parse_error(
            "a call cannot also be a struct literal".to_string(),
        ));
    }
    match (call_args, fields) {
        (None, None) => Ok(SExpr::Name(name)),
        (Some(args), None) => {
            let has_positional = args.iter().any(|(n, _)| n.is_none());
            if has_positional {
                let Some((enum_name, variant)) = name.split_once("::") else {
                    return Err(GraphemeError::parse_error(format!(
                        "call to '{name}' requires named arguments (key: value); positional arguments are only supported for Enum::Variant(...) constructors and methods"
                    )));
                };
                if args.iter().any(|(n, _)| n.is_some()) {
                    return Err(GraphemeError::parse_error(format!(
                        "variant constructor '{name}(...)' cannot mix named and positional arguments"
                    )));
                }
                Ok(SExpr::VariantTuple {
                    enum_name: enum_name.to_string(),
                    type_args: Vec::new(),
                    variant: variant.to_string(),
                    args: args.into_iter().map(|(_, e)| e).collect(),
                })
            } else {
                let named = args.into_iter().map(|(n, e)| (n.unwrap(), e)).collect();
                Ok(SExpr::Call {
                    module: None,
                    name,
                    type_args: Vec::new(),
                    args: named,
                })
            }
        }
        (None, Some(fields)) => Ok(SExpr::Struct {
            name,
            type_args: Vec::new(),
            fields,
        }),
        _ => unreachable!(),
    }
}

// ── Tests, Asserts & Proofs ───────────────────────────────────

fn parse_assert_step_as_core_assert_call(pair: Pair<Rule>) -> Result<FieldCall, GraphemeError> {
    let mut cond = None;
    let mut message = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::value => cond = Some(parse_value(child)?),
            Rule::string_lit => message = Some(parse_string_lit(child)),
            Rule::kw_assert => {}
            _ => {}
        }
    }
    let cond = cond
        .ok_or_else(|| GraphemeError::parse_error("assert step missing condition".to_string()))?;
    let mut args = vec![("condition".to_string(), cond)];
    if let Some(msg) = message {
        args.push(("message".to_string(), Value::String(msg)));
    }
    Ok(FieldCall {
        module: Some("core".to_string()),
        name: "assert".to_string(),
        args,
        directives: vec![],
        selection: None,
    })
}

fn parse_assert_stmt(pair: Pair<Rule>, span: SourcePos) -> Result<Stmt, GraphemeError> {
    let mut cond = None;
    let mut message = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::stmt_expr => cond = Some(parse_stmt_expr(child)?),
            Rule::string_lit => message = Some(parse_string_lit(child)),
            Rule::kw_assert => {}
            _ => {}
        }
    }
    let cond = cond.ok_or_else(|| {
        GraphemeError::parse_error("assert statement missing condition".to_string())
    })?;
    Ok(Stmt::Assert {
        cond,
        message,
        span,
    })
}

fn parse_cap_ref(pair: Pair<Rule>) -> Result<CapRef, GraphemeError> {
    let mut idents = pair
        .into_inner()
        .filter(|p| p.as_rule() == Rule::ident)
        .map(|p| p.as_str().to_string());
    let module = idents
        .next()
        .ok_or_else(|| GraphemeError::parse_error("expected capability module name".to_string()))?;
    let op = idents.next();
    Ok(CapRef { module, op })
}

fn parse_test_def(pair: Pair<Rule>) -> Result<TestDef, GraphemeError> {
    let span = Some(source_pos(&pair));
    let mut name = None;
    let mut target = None;
    let mut body = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::ident if name.is_none() => name = Some(child.as_str().to_string()),
            Rule::qualified_ident => target = Some(child.as_str().to_string()),
            Rule::test_stmt => body.push(parse_test_stmt(child)?),
            _ => {}
        }
    }
    Ok(TestDef {
        name: name.ok_or_else(|| GraphemeError::parse_error("test missing name".to_string()))?,
        target,
        body,
        span,
    })
}

fn parse_test_stmt(pair: Pair<Rule>) -> Result<TestStmt, GraphemeError> {
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("empty test statement".to_string()))?;
    let span = source_pos(&inner);
    match inner.as_rule() {
        Rule::test_mock_stmt => {
            let mut cap = None;
            let mut ret_expr = None;
            let mut fail_msg = None;
            for child in inner.into_inner() {
                match child.as_rule() {
                    Rule::cap_ref => cap = Some(parse_cap_ref(child)?),
                    Rule::test_expr => ret_expr = Some(parse_test_expr(child)?),
                    Rule::string_lit => fail_msg = Some(parse_string_lit(child)),
                    _ => {}
                }
            }
            let cap = cap
                .ok_or_else(|| GraphemeError::parse_error("mock missing capability".to_string()))?;
            let outcome = if let Some(msg) = fail_msg {
                TestMockOutcome::Fail(msg)
            } else if let Some(expr) = ret_expr {
                TestMockOutcome::Return(expr)
            } else {
                return Err(GraphemeError::parse_error(
                    "mock missing return value or failure message".to_string(),
                ));
            };
            Ok(TestStmt::Mock { cap, outcome, span })
        }
        Rule::test_deny_stmt => {
            let cap = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::cap_ref)
                .ok_or_else(|| GraphemeError::parse_error("deny missing capability".to_string()))?;
            Ok(TestStmt::Deny {
                cap: parse_cap_ref(cap)?,
                span,
            })
        }
        Rule::test_given_stmt => {
            let obj = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::test_object)
                .ok_or_else(|| GraphemeError::parse_error("given missing object".to_string()))?;
            Ok(TestStmt::Given {
                fields: parse_test_object_fields(obj)?,
                span,
            })
        }
        Rule::test_let_stmt => {
            let mut name = None;
            let mut run_call = None;
            let mut expr = None;
            for child in inner.into_inner() {
                match child.as_rule() {
                    Rule::ident if name.is_none() => name = Some(child.as_str().to_string()),
                    Rule::test_run_call => run_call = Some(parse_test_run_call(child)?),
                    Rule::test_expr => expr = Some(parse_test_expr(child)?),
                    _ => {}
                }
            }
            Ok(TestStmt::Let {
                name: name.ok_or_else(|| {
                    GraphemeError::parse_error("test let missing binding name".to_string())
                })?,
                run_call,
                expr,
                span,
            })
        }
        Rule::test_run_stmt => {
            let call = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::test_run_call)
                .ok_or_else(|| GraphemeError::parse_error("test run missing call".to_string()))?;
            Ok(TestStmt::Run {
                call: parse_test_run_call(call)?,
                span,
            })
        }
        Rule::test_assert_stmt => {
            let mut expr = None;
            let mut source = String::new();
            let mut message = None;
            for child in inner.into_inner() {
                match child.as_rule() {
                    Rule::test_expr => {
                        source = child.as_str().trim().to_string();
                        expr = Some(parse_test_expr(child)?);
                    }
                    Rule::string_lit => message = Some(parse_string_lit(child)),
                    _ => {}
                }
            }
            Ok(TestStmt::Assert {
                expr: expr.ok_or_else(|| {
                    GraphemeError::parse_error("test assert missing expression".to_string())
                })?,
                message,
                source,
                span,
            })
        }
        Rule::test_forall_stmt => {
            let mut bindings = Vec::new();
            let mut cases = None;
            let mut seed = None;
            let mut body = Vec::new();
            for child in inner.into_inner() {
                match child.as_rule() {
                    Rule::test_forall_binding => bindings.push(parse_test_forall_binding(child)?),
                    Rule::test_forall_cases => {
                        if let Some(n) = child.into_inner().find(|p| p.as_rule() == Rule::int_lit) {
                            cases = Some(n.as_str().parse::<usize>().map_err(|_| {
                                GraphemeError::parse_error(format!(
                                    "invalid forall cases count '{}'",
                                    n.as_str()
                                ))
                            })?);
                        }
                    }
                    Rule::test_forall_seed => {
                        if let Some(n) = child.into_inner().find(|p| p.as_rule() == Rule::int_lit) {
                            seed = Some(n.as_str().parse::<u64>().map_err(|_| {
                                GraphemeError::parse_error(format!("invalid seed '{}'", n.as_str()))
                            })?);
                        }
                    }
                    Rule::test_stmt => body.push(parse_test_stmt(child)?),
                    _ => {}
                }
            }
            Ok(TestStmt::Forall {
                bindings,
                cases,
                seed,
                body,
                span,
            })
        }
        Rule::test_fuzz_stmt => {
            let mut steps = None;
            let mut seed = None;
            let mut body = Vec::new();
            for child in inner.into_inner() {
                match child.as_rule() {
                    Rule::int_lit if steps.is_none() => {
                        steps = Some(child.as_str().parse::<usize>().map_err(|_| {
                            GraphemeError::parse_error(format!(
                                "invalid fuzz step count '{}'",
                                child.as_str()
                            ))
                        })?);
                    }
                    Rule::test_forall_seed => {
                        if let Some(n) = child.into_inner().find(|p| p.as_rule() == Rule::int_lit) {
                            seed = Some(n.as_str().parse::<u64>().map_err(|_| {
                                GraphemeError::parse_error(format!(
                                    "invalid fuzz seed '{}'",
                                    n.as_str()
                                ))
                            })?);
                        }
                    }
                    Rule::test_stmt => body.push(parse_test_stmt(child)?),
                    _ => {}
                }
            }
            Ok(TestStmt::Fuzz {
                steps: steps.ok_or_else(|| {
                    GraphemeError::parse_error("fuzz statement missing step count".to_string())
                })?,
                seed,
                body,
                span,
            })
        }
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_test_forall_binding(pair: Pair<Rule>) -> Result<TestForallBinding, GraphemeError> {
    let mut name = None;
    let mut domain = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::ident if name.is_none() => name = Some(child.as_str().to_string()),
            Rule::test_forall_domain | Rule::test_forall_in_domain => {
                domain = Some(parse_test_forall_domain(child)?);
            }
            _ => {}
        }
    }
    Ok(TestForallBinding {
        name: name.ok_or_else(|| {
            GraphemeError::parse_error("forall binding missing variable name".to_string())
        })?,
        domain: domain.ok_or_else(|| {
            GraphemeError::parse_error("forall binding missing domain".to_string())
        })?,
    })
}

fn parse_test_forall_domain(pair: Pair<Rule>) -> Result<TestForallDomain, GraphemeError> {
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("empty forall domain".to_string()))?;
    match inner.as_rule() {
        Rule::test_int_range_domain => {
            let range_pair = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::test_int_range_expr)
                .ok_or_else(|| {
                    GraphemeError::parse_error("Int domain missing range expression".to_string())
                })?;
            parse_test_int_range_expr(range_pair)
        }
        Rule::test_int_range_expr => parse_test_int_range_expr(inner),
        Rule::test_bool_domain => Ok(TestForallDomain::Bool),
        Rule::test_list_domain => {
            let list_pair = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::test_list)
                .ok_or_else(|| GraphemeError::parse_error("empty list domain".to_string()))?;
            let mut items = Vec::new();
            for child in list_pair.into_inner() {
                if child.as_rule() == Rule::test_expr {
                    items.push(parse_test_expr(child)?);
                }
            }
            Ok(TestForallDomain::Values(items))
        }
        Rule::test_enum_domain => Ok(TestForallDomain::Enum(inner.as_str().trim().to_string())),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_test_int_range_expr(pair: Pair<Rule>) -> Result<TestForallDomain, GraphemeError> {
    let mut exprs = Vec::new();
    let mut inclusive = false;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::test_range_op => inclusive = child.as_str() == "..=",
            Rule::test_add_expr => exprs.push(parse_test_expr(child)?),
            _ => {}
        }
    }
    if exprs.len() != 2 {
        return Err(GraphemeError::parse_error(
            "range domain requires start and end bounds".to_string(),
        ));
    }
    let end = exprs.pop().unwrap();
    let start = exprs.pop().unwrap();
    Ok(TestForallDomain::IntRange {
        start: Box::new(start),
        end: Box::new(end),
        inclusive,
    })
}

fn parse_test_run_call(pair: Pair<Rule>) -> Result<TestRunCall, GraphemeError> {
    let mut target = None;
    let mut type_args = Vec::new();
    let mut args = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::test_run_target => target = Some(child.as_str().trim().to_string()),
            Rule::type_args => type_args = parse_type_args(child)?,
            Rule::test_arg_list => args = parse_test_arg_list(child)?,
            _ => {}
        }
    }
    Ok(TestRunCall {
        target,
        type_args,
        args,
    })
}

fn parse_test_arg_list(pair: Pair<Rule>) -> Result<Vec<(String, TestExpr)>, GraphemeError> {
    let mut out = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::test_named_arg {
            let mut it = child.into_inner();
            let key = it.next().unwrap().as_str().to_string();
            let val = parse_test_expr(it.next().unwrap())?;
            out.push((key, val));
        }
    }
    Ok(out)
}

fn parse_test_object_fields(pair: Pair<Rule>) -> Result<Vec<(String, TestExpr)>, GraphemeError> {
    let mut out = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() == Rule::test_object_field {
            let mut it = child.into_inner();
            let key = it.next().unwrap().as_str().to_string();
            let val = parse_test_expr(it.next().unwrap())?;
            out.push((key, val));
        }
    }
    Ok(out)
}

fn parse_test_expr(pair: Pair<Rule>) -> Result<TestExpr, GraphemeError> {
    match pair.as_rule() {
        Rule::test_expr => {
            let inner = pair.into_inner().next().unwrap();
            parse_test_expr(inner)
        }
        Rule::test_if_expr => {
            let mut exprs = pair.into_inner().filter(|p| p.as_rule() == Rule::test_expr);
            let cond = parse_test_expr(exprs.next().unwrap())?;
            let then_expr = parse_test_expr(exprs.next().unwrap())?;
            let else_expr = parse_test_expr(exprs.next().unwrap())?;
            Ok(TestExpr::If {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
            })
        }
        Rule::test_coalesce_expr => {
            let mut operands: Vec<TestExpr> = pair
                .into_inner()
                .filter(|p| p.as_rule() != Rule::coalesce_op)
                .map(parse_test_expr)
                .collect::<Result<_, _>>()?;
            let mut acc = operands.pop().unwrap();
            while let Some(left) = operands.pop() {
                acc = TestExpr::Binary {
                    op: BinaryOp::Coalesce,
                    left: Box::new(left),
                    right: Box::new(acc),
                };
            }
            Ok(acc)
        }
        Rule::test_or_expr
        | Rule::test_and_expr
        | Rule::test_cmp_expr
        | Rule::test_bitor_expr
        | Rule::test_bitxor_expr
        | Rule::test_bitand_expr
        | Rule::test_shift_expr
        | Rule::test_add_expr
        | Rule::test_mul_expr => {
            let mut items = pair.into_inner();
            let mut acc = parse_test_expr(items.next().unwrap())?;
            while let Some(op_pair) = items.next() {
                let op = binary_op_from_str(op_pair.as_str())?;
                let rhs = parse_test_expr(items.next().unwrap())?;
                acc = TestExpr::Binary {
                    op,
                    left: Box::new(acc),
                    right: Box::new(rhs),
                };
            }
            Ok(acc)
        }
        Rule::test_cast_expr => {
            let mut items = pair.into_inner();
            let mut acc = parse_test_expr(items.next().unwrap())?;
            while let Some(next) = items.next() {
                if next.as_rule() == Rule::kw_as {
                    let ty_pair = items.next().unwrap();
                    let target_ty = parse_type_ref(ty_pair)?;
                    acc = TestExpr::Cast {
                        expr: Box::new(acc),
                        target_ty,
                    };
                }
            }
            Ok(acc)
        }
        Rule::test_unary_expr => {
            let mut ops = Vec::new();
            let mut operand_pair = None;
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::unary_op => ops.push(match child.as_str().trim() {
                        "!" => UnaryOp::Not,
                        "-" => UnaryOp::Neg,
                        "~" => UnaryOp::BitNot,
                        other => {
                            return Err(GraphemeError::parse_error(format!(
                                "unknown unary op '{other}'"
                            )));
                        }
                    }),
                    _ => operand_pair = Some(child),
                }
            }
            let operand_pair = operand_pair.unwrap();
            let mut acc = if ops.last() == Some(&UnaryOp::Neg) {
                if let Some(neg_lit) = try_parse_negated_postfix_literal(&operand_pair)? {
                    ops.pop();
                    TestExpr::Value(neg_lit)
                } else {
                    parse_test_expr(operand_pair)?
                }
            } else {
                parse_test_expr(operand_pair)?
            };
            for op in ops.into_iter().rev() {
                acc = TestExpr::Unary {
                    op,
                    expr: Box::new(acc),
                };
            }
            Ok(acc)
        }
        Rule::test_called_expr => {
            let cap = pair
                .into_inner()
                .find(|p| p.as_rule() == Rule::cap_ref)
                .ok_or_else(|| {
                    GraphemeError::parse_error("called(...) missing capability".to_string())
                })?;
            Ok(TestExpr::Called(parse_cap_ref(cap)?))
        }
        Rule::test_refused_expr => {
            let mut action = None;
            let mut args = Vec::new();
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::qualified_ident => action = Some(child.as_str().to_string()),
                    Rule::test_arg_list => args = parse_test_arg_list(child)?,
                    _ => {}
                }
            }
            Ok(TestExpr::Refused {
                action: action.ok_or_else(|| {
                    GraphemeError::parse_error("refused(...) missing action name".to_string())
                })?,
                args,
            })
        }
        Rule::test_fails_expr => {
            let call = pair
                .into_inner()
                .find(|p| p.as_rule() == Rule::test_run_call)
                .ok_or_else(|| {
                    GraphemeError::parse_error("fails missing run(...) call".to_string())
                })?;
            Ok(TestExpr::Fails(Box::new(parse_test_run_call(call)?)))
        }
        Rule::test_throws_expr => {
            let mut error_type = None;
            let mut call = None;
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::qualified_ident => error_type = Some(child.as_str().to_string()),
                    Rule::test_run_call => call = Some(parse_test_run_call(child)?),
                    _ => {}
                }
            }
            Ok(TestExpr::Throws {
                error_type,
                call: Box::new(call.ok_or_else(|| {
                    GraphemeError::parse_error("throws missing run(...) call".to_string())
                })?),
            })
        }
        Rule::test_struct_lit => {
            let mut name = None;
            let mut fields = Vec::new();
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::qualified_ident => name = Some(child.as_str().to_string()),
                    Rule::test_object => fields = parse_test_object_fields(child)?,
                    _ => {}
                }
            }
            Ok(TestExpr::StructLit {
                name: name.unwrap_or_default(),
                fields,
            })
        }
        Rule::test_postfix => {
            let mut inner = pair.into_inner();
            let mut acc = parse_test_expr(inner.next().unwrap())?;
            for call in inner {
                match call.as_rule() {
                    Rule::test_method_call => {
                        let mut ci = call.into_inner();
                        let method = ci.next().unwrap().as_str().to_string();
                        let args = match ci.next() {
                            Some(args_pair) => args_pair
                                .into_inner()
                                .filter(|p| p.as_rule() == Rule::test_expr)
                                .map(parse_test_expr)
                                .collect::<Result<Vec<_>, _>>()?,
                            None => Vec::new(),
                        };
                        acc = TestExpr::MethodCall {
                            receiver: Box::new(acc),
                            method,
                            args,
                        };
                    }
                    Rule::test_tuple_index => {
                        let raw_idx = call.as_str().trim_start_matches('.');
                        let index = raw_idx.parse::<usize>().map_err(|_| {
                            GraphemeError::parse_error(format!("invalid tuple index '.{raw_idx}'"))
                        })?;
                        acc = TestExpr::TupleIndex {
                            tuple: Box::new(acc),
                            index,
                        };
                    }
                    _ => {}
                }
            }
            Ok(acc)
        }
        Rule::test_tuple_lit => {
            let mut out = Vec::new();
            for child in pair.into_inner() {
                if child.as_rule() == Rule::test_expr {
                    out.push(parse_test_expr(child)?);
                }
            }
            Ok(TestExpr::Tuple(out))
        }
        Rule::test_variant_tuple => {
            let mut it = pair.into_inner();
            let (enum_name, variant) = parse_variant_path_pair(it.next().unwrap())?;
            let mut args = Vec::new();
            for child in it {
                if child.as_rule() == Rule::test_expr {
                    args.push(parse_test_expr(child)?);
                }
            }
            Ok(TestExpr::VariantTuple {
                enum_name,
                variant,
                args,
            })
        }
        Rule::test_variant_record => {
            let mut it = pair.into_inner();
            let (enum_name, variant) = parse_variant_path_pair(it.next().unwrap())?;
            let mut fields = Vec::new();
            for child in it {
                if child.as_rule() == Rule::test_object_field {
                    let mut fi = child.into_inner();
                    let k = fi.next().unwrap().as_str().to_string();
                    let v = parse_test_expr(fi.next().unwrap())?;
                    fields.push((k, v));
                }
            }
            Ok(TestExpr::VariantRecord {
                enum_name,
                variant,
                fields,
            })
        }
        Rule::variant_path => {
            let path = pair.as_str();
            let (enum_name, variant) = path.split_once("::").unwrap();
            Ok(TestExpr::Value(Value::Variant {
                enum_name: enum_name.to_string(),
                variant: variant.to_string(),
                payload: ValueVariantPayload::Unit,
            }))
        }
        Rule::test_paren => parse_test_expr(pair.into_inner().next().unwrap()),
        Rule::test_list => {
            let mut out = Vec::new();
            for child in pair.into_inner() {
                if child.as_rule() == Rule::test_expr {
                    out.push(parse_test_expr(child)?);
                }
            }
            Ok(TestExpr::List(out))
        }
        Rule::test_map_lit => {
            let mut entries = Vec::new();
            for child in pair.into_inner() {
                if child.as_rule() == Rule::test_map_entry {
                    let mut ei = child.into_inner();
                    let k = parse_test_expr(ei.next().unwrap())?;
                    let v = parse_test_expr(ei.next().unwrap())?;
                    entries.push((k, v));
                }
            }
            Ok(TestExpr::Map(entries))
        }
        Rule::test_set_lit => {
            let mut items = Vec::new();
            for child in pair.into_inner() {
                if child.as_rule() == Rule::test_expr {
                    items.push(parse_test_expr(child)?);
                }
            }
            Ok(TestExpr::Set(items))
        }
        Rule::test_object => Ok(TestExpr::Object(parse_test_object_fields(pair)?)),
        _ => Ok(TestExpr::Value(parse_value_expr(pair)?)),
    }
}

fn parse_proof_def(pair: Pair<Rule>) -> Result<ProofDef, GraphemeError> {
    let span = Some(source_pos(&pair));
    let mut name = None;
    let mut target = None;
    let mut clauses = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::ident if name.is_none() => name = Some(child.as_str().to_string()),
            Rule::qualified_ident => target = Some(child.as_str().to_string()),
            Rule::proof_clause => clauses.push(parse_proof_clause(child)?),
            _ => {}
        }
    }
    Ok(ProofDef {
        name: name.ok_or_else(|| GraphemeError::parse_error("proof missing name".to_string()))?,
        target: target
            .ok_or_else(|| GraphemeError::parse_error("proof missing `on Target`".to_string()))?,
        clauses,
        span,
    })
}

fn parse_proof_clause(pair: Pair<Rule>) -> Result<ProofClause, GraphemeError> {
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("empty proof clause".to_string()))?;
    let span = source_pos(&inner);
    match inner.as_rule() {
        Rule::proof_invariant_clause => {
            let expr_pair = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::proof_expr)
                .ok_or_else(|| {
                    GraphemeError::parse_error("invariant missing expression".to_string())
                })?;
            let source = expr_pair.as_str().trim().to_string();
            Ok(ProofClause::Invariant {
                expr: parse_proof_expr(expr_pair)?,
                source,
                span,
            })
        }
        Rule::proof_requires_clause => {
            let expr_pair = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::proof_expr)
                .ok_or_else(|| {
                    GraphemeError::parse_error("requires missing expression".to_string())
                })?;
            let source = expr_pair.as_str().trim().to_string();
            Ok(ProofClause::Requires {
                expr: parse_proof_expr(expr_pair)?,
                source,
                span,
            })
        }
        Rule::proof_ensures_clause => {
            let expr_pair = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::proof_expr)
                .ok_or_else(|| {
                    GraphemeError::parse_error("ensures missing expression".to_string())
                })?;
            let source = expr_pair.as_str().trim().to_string();
            Ok(ProofClause::Ensures {
                expr: parse_proof_expr(expr_pair)?,
                source,
                span,
            })
        }
        Rule::proof_pure_clause => Ok(ProofClause::Pure { span }),
        Rule::proof_forbids_clause => {
            let mut caps = Vec::new();
            for child in inner.into_inner() {
                if child.as_rule() == Rule::cap_ref {
                    caps.push(parse_cap_ref(child)?);
                }
            }
            Ok(ProofClause::Forbids { caps, span })
        }
        Rule::proof_allows_only_clause => {
            let mut caps = Vec::new();
            for child in inner.into_inner() {
                if child.as_rule() == Rule::cap_ref {
                    caps.push(parse_cap_ref(child)?);
                }
            }
            Ok(ProofClause::AllowsOnly { caps, span })
        }
        Rule::proof_never_throws_clause => Ok(ProofClause::NeverThrows { span }),
        Rule::proof_throws_only_clause => {
            let errors = inner
                .into_inner()
                .filter(|p| p.as_rule() == Rule::qualified_ident)
                .map(|p| p.as_str().to_string())
                .collect();
            Ok(ProofClause::ThrowsOnly { errors, span })
        }
        Rule::proof_terminates_clause => Ok(ProofClause::Terminates { span }),
        Rule::proof_reachable_clause => {
            let state = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::ident)
                .ok_or_else(|| GraphemeError::parse_error("reachable missing state".to_string()))?
                .as_str()
                .to_string();
            Ok(ProofClause::Reachable { state, span })
        }
        Rule::proof_never_clause => {
            let mut idents = inner
                .into_inner()
                .filter(|p| p.as_rule() == Rule::ident)
                .map(|p| p.as_str().to_string());
            let from = idents.next().ok_or_else(|| {
                GraphemeError::parse_error("never missing source state".to_string())
            })?;
            let to = idents.next().ok_or_else(|| {
                GraphemeError::parse_error("never missing target state".to_string())
            })?;
            Ok(ProofClause::NeverTransition { from, to, span })
        }
        Rule::proof_no_dead_states_clause => Ok(ProofClause::NoDeadStates { span }),
        Rule::proof_all_transitions_valid_clause => Ok(ProofClause::AllTransitionsValid { span }),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_sign_attr(pair: Pair<Rule>) -> Result<Vec<SignAttr>, GraphemeError> {
    let mut attrs = Vec::new();
    for item in pair.into_inner() {
        if item.as_rule() != Rule::sign_attr_item {
            continue;
        }
        let mut inner = item.into_inner();
        let contract = inner
            .next()
            .ok_or_else(|| GraphemeError::parse_error("@sign item missing contract name"))?
            .as_str()
            .to_string();
        let mut config = Vec::new();
        if let Some(obj) = inner.next()
            && obj.as_rule() == Rule::object_value
        {
            for field in obj.into_inner() {
                if field.as_rule() == Rule::object_field {
                    let mut fi = field.into_inner();
                    let k = fi.next().unwrap().as_str().to_string();
                    let v = parse_value(fi.next().unwrap())?;
                    config.push((k, v));
                }
            }
        }
        attrs.push(SignAttr { contract, config });
    }
    Ok(attrs)
}

fn parse_contract_ref(pair: Pair<Rule>) -> Result<ContractRef, GraphemeError> {
    let mut inner = pair.into_inner();
    let name = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("contract reference missing name"))?
        .as_str()
        .to_string();
    let args = match inner.next() {
        Some(ta) if ta.as_rule() == Rule::type_args => parse_type_args(ta)?,
        _ => Vec::new(),
    };
    Ok(ContractRef { name, args })
}

fn parse_contract_method_def(pair: Pair<Rule>) -> Result<ContractMethodDef, GraphemeError> {
    let mut kind = OpKind::Query;
    let mut name = None;
    let mut type_params = Vec::new();
    let mut variables = Vec::new();
    let mut signature = None;
    let mut throws = Vec::new();
    let mut directives = Vec::new();
    let mut body = None;

    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::contract_method_kind => {
                kind = if child.as_str() == "mutation" {
                    OpKind::Mutation
                } else {
                    OpKind::Query
                };
            }
            Rule::ident => name = Some(child.as_str().to_string()),
            Rule::type_params => type_params = parse_type_params(child)?,
            Rule::variable_defs => {
                variables = child
                    .into_inner()
                    .filter(|p| p.as_rule() == Rule::op_param)
                    .map(parse_op_param)
                    .collect::<Result<Vec<_>, _>>()?;
            }
            Rule::executable_signature => {
                let (sig, sig_throws) = parse_executable_signature(child)?;
                signature = Some(sig);
                throws.extend(sig_throws);
            }
            Rule::throws_clause => throws.extend(parse_throws_clause(child)?),
            Rule::directive => directives.push(parse_directive(child)?),
            Rule::contract_method_body => {
                let mut stmts = Vec::new();
                for inner in child.into_inner() {
                    if inner.as_rule() == Rule::stmt_list {
                        stmts = parse_stmt_list(inner)?;
                    }
                }
                body = Some(stmts);
            }
            _ => {}
        }
    }

    Ok(ContractMethodDef {
        kind,
        name: name.ok_or_else(|| GraphemeError::parse_error("contract method missing name"))?,
        type_params,
        variables,
        signature,
        throws,
        directives,
        body,
    })
}

fn parse_contract_proof_clause(pair: Pair<Rule>) -> Result<ContractProofClause, GraphemeError> {
    let inner = pair
        .into_inner()
        .next()
        .ok_or_else(|| GraphemeError::parse_error("empty contract proof clause"))?;
    let span = source_pos(&inner);
    match inner.as_rule() {
        Rule::contract_proof_pure => {
            let target_method = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::contract_proof_target)
                .map(|p| p.as_str().to_string());
            Ok(ContractProofClause {
                target_method,
                clause: ProofClause::Pure { span },
            })
        }
        Rule::contract_proof_never_throws => {
            let target_method = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::contract_proof_target)
                .map(|p| p.as_str().to_string());
            Ok(ContractProofClause {
                target_method,
                clause: ProofClause::NeverThrows { span },
            })
        }
        Rule::contract_proof_terminates => {
            let target_method = inner
                .into_inner()
                .find(|p| p.as_rule() == Rule::contract_proof_target)
                .map(|p| p.as_str().to_string());
            Ok(ContractProofClause {
                target_method,
                clause: ProofClause::Terminates { span },
            })
        }
        Rule::contract_proof_forbids => {
            let mut caps = Vec::new();
            let mut target_method = None;
            for child in inner.into_inner() {
                match child.as_rule() {
                    Rule::cap_ref => caps.push(parse_cap_ref(child)?),
                    Rule::ident => target_method = Some(child.as_str().to_string()),
                    _ => {}
                }
            }
            Ok(ContractProofClause {
                target_method,
                clause: ProofClause::Forbids { caps, span },
            })
        }
        Rule::contract_proof_allows_only => {
            let mut caps = Vec::new();
            let mut target_method = None;
            for child in inner.into_inner() {
                match child.as_rule() {
                    Rule::cap_ref => caps.push(parse_cap_ref(child)?),
                    Rule::ident => target_method = Some(child.as_str().to_string()),
                    _ => {}
                }
            }
            Ok(ContractProofClause {
                target_method,
                clause: ProofClause::AllowsOnly { caps, span },
            })
        }
        Rule::proof_clause => Ok(ContractProofClause {
            target_method: None,
            clause: parse_proof_clause(inner)?,
        }),
        other => Err(GraphemeError::UnexpectedRule(format!("{other:?}"))),
    }
}

fn parse_contract_def(pair: Pair<Rule>) -> Result<ContractDef, GraphemeError> {
    let mut name = None;
    let mut type_params = Vec::new();
    let mut super_contracts = Vec::new();
    let mut methods = Vec::new();
    let mut proof_clauses = Vec::new();

    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::ident => name = Some(child.as_str().to_string()),
            Rule::type_params => type_params = parse_type_params(child)?,
            Rule::contract_super_list => {
                for sc in child.into_inner() {
                    if sc.as_rule() == Rule::contract_ref {
                        super_contracts.push(parse_contract_ref(sc)?);
                    }
                }
            }
            Rule::contract_method_def => methods.push(parse_contract_method_def(child)?),
            Rule::contract_proof_block => {
                for pc in child.into_inner() {
                    if pc.as_rule() == Rule::contract_proof_clause {
                        proof_clauses.push(parse_contract_proof_clause(pc)?);
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ContractDef {
        name: name.ok_or_else(|| GraphemeError::parse_error("contract missing name"))?,
        type_params,
        super_contracts,
        methods,
        proof_clauses,
    })
}

fn parse_sign_def(pair: Pair<Rule>) -> Result<SignDef, GraphemeError> {
    let mut type_params = Vec::new();
    let mut contract = None;
    let mut target = None;
    let mut methods = Vec::new();

    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::type_params => type_params = parse_type_params(child)?,
            Rule::contract_ref => contract = Some(parse_contract_ref(child)?),
            Rule::type_ref => target = Some(parse_type_ref(child)?),
            Rule::contract_method_def => methods.push(parse_contract_method_def(child)?),
            _ => {}
        }
    }

    let contract =
        contract.ok_or_else(|| GraphemeError::parse_error("sign block missing contract"))?;
    let target = target.ok_or_else(|| GraphemeError::parse_error("sign block missing target"))?;
    Ok(SignDef {
        type_params,
        contracts: vec![contract],
        target,
        methods,
    })
}

fn parse_on_def(pair: Pair<Rule>) -> Result<SignDef, GraphemeError> {
    let mut type_params = Vec::new();
    let mut target = None;
    let mut contracts = Vec::new();
    let mut methods = Vec::new();

    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::type_params => type_params = parse_type_params(child)?,
            Rule::type_ref => target = Some(parse_type_ref(child)?),
            Rule::contract_ref => contracts.push(parse_contract_ref(child)?),
            Rule::contract_method_def => methods.push(parse_contract_method_def(child)?),
            _ => {}
        }
    }

    let target = target.ok_or_else(|| GraphemeError::parse_error("on block missing target"))?;
    Ok(SignDef {
        type_params,
        contracts,
        target,
        methods,
    })
}

fn parse_proof_expr(pair: Pair<Rule>) -> Result<ProofExpr, GraphemeError> {
    match pair.as_rule() {
        Rule::proof_expr => parse_proof_expr(pair.into_inner().next().unwrap()),
        Rule::proof_implies_expr => {
            let mut items = pair.into_inner();
            let lhs = parse_proof_expr(items.next().unwrap())?;
            if let Some(_op) = items.next() {
                let rhs = parse_proof_expr(items.next().unwrap())?;
                Ok(ProofExpr::Implies(Box::new(lhs), Box::new(rhs)))
            } else {
                Ok(lhs)
            }
        }
        Rule::proof_coalesce_expr => {
            let mut operands: Vec<ProofExpr> = pair
                .into_inner()
                .filter(|p| p.as_rule() != Rule::coalesce_op)
                .map(parse_proof_expr)
                .collect::<Result<_, _>>()?;
            let mut acc = operands.pop().unwrap();
            while let Some(left) = operands.pop() {
                acc = ProofExpr::Binary {
                    op: BinaryOp::Coalesce,
                    left: Box::new(left),
                    right: Box::new(acc),
                };
            }
            Ok(acc)
        }
        Rule::proof_or_expr
        | Rule::proof_and_expr
        | Rule::proof_cmp_expr
        | Rule::proof_add_expr
        | Rule::proof_mul_expr => {
            let mut items = pair.into_inner();
            let mut acc = parse_proof_expr(items.next().unwrap())?;
            while let Some(op_pair) = items.next() {
                let op = binary_op_from_str(op_pair.as_str())?;
                let rhs = parse_proof_expr(items.next().unwrap())?;
                acc = ProofExpr::Binary {
                    op,
                    left: Box::new(acc),
                    right: Box::new(rhs),
                };
            }
            Ok(acc)
        }
        Rule::proof_unary_expr => {
            let mut ops = Vec::new();
            let mut operand = None;
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::unary_op => ops.push(match child.as_str() {
                        "!" => UnaryOp::Not,
                        "-" => UnaryOp::Neg,
                        other => {
                            return Err(GraphemeError::parse_error(format!(
                                "unknown unary op '{other}'"
                            )));
                        }
                    }),
                    _ => operand = Some(parse_proof_expr(child)?),
                }
            }
            let mut acc = operand.unwrap();
            for op in ops.into_iter().rev() {
                acc = ProofExpr::Unary {
                    op,
                    expr: Box::new(acc),
                };
            }
            Ok(acc)
        }
        Rule::proof_old_call => {
            let inner = pair
                .into_inner()
                .find(|p| p.as_rule() == Rule::proof_expr)
                .ok_or_else(|| {
                    GraphemeError::parse_error("old(...) missing expression".to_string())
                })?;
            Ok(ProofExpr::Old(Box::new(parse_proof_expr(inner)?)))
        }
        Rule::proof_old_field => {
            let field = pair
                .into_inner()
                .find(|p| p.as_rule() == Rule::ident)
                .ok_or_else(|| {
                    GraphemeError::parse_error("old.<field> missing field name".to_string())
                })?
                .as_str()
                .to_string();
            Ok(ProofExpr::Old(Box::new(ProofExpr::Value(Value::Symbol(
                field,
            )))))
        }
        Rule::proof_paren => parse_proof_expr(pair.into_inner().next().unwrap()),
        _ => Ok(ProofExpr::Value(parse_value_expr(pair)?)),
    }
}

fn binary_op_from_str(op: &str) -> Result<BinaryOp, GraphemeError> {
    BinaryOp::from_token(op.trim())
        .ok_or_else(|| GraphemeError::parse_error(format!("unknown binary operator '{op}'")))
}

// ── Helpers ───────────────────────────────────────────────────

/// If `pair` is a postfix wrapper containing a single bare `int_lit` or `float_lit`
/// with no trailing postfix operators, parse it with a leading `-` so boundary literals
/// like `-128i8`, `-32768i16`, `-2147483648i32`, and `-9223372036854775808i64` succeed
/// while positive out-of-range literals like `128i8` are still rejected.
fn try_parse_negated_postfix_literal(pair: &Pair<Rule>) -> Result<Option<Value>, GraphemeError> {
    if !matches!(
        pair.as_rule(),
        Rule::stmt_postfix | Rule::postfix_value | Rule::test_postfix
    ) {
        return Ok(None);
    }
    let mut inner = pair.clone().into_inner();
    let Some(first) = inner.next() else {
        return Ok(None);
    };
    if inner.next().is_some() {
        return Ok(None);
    }
    match first.as_rule() {
        Rule::int_lit => {
            let raw = first.as_str();
            if raw.starts_with('-') {
                return Ok(None);
            }
            let neg = format!("-{raw}");
            Ok(Some(parse_int_literal(&neg)?))
        }
        Rule::float_lit => {
            let raw = first.as_str();
            if raw.starts_with('-') {
                return Ok(None);
            }
            let neg = format!("-{raw}");
            Ok(Some(parse_float_literal(&neg)?))
        }
        _ => Ok(None),
    }
}

fn split_int_suffix(raw: &str) -> (&str, Option<ScalarKind>) {
    const SUFFIXES: &[(&str, ScalarKind)] = &[
        ("usize", ScalarKind::USize),
        ("isize", ScalarKind::ISize),
        ("u16", ScalarKind::U16),
        ("u32", ScalarKind::U32),
        ("u64", ScalarKind::U64),
        ("u8", ScalarKind::U8),
        ("i16", ScalarKind::I16),
        ("i32", ScalarKind::I32),
        ("i64", ScalarKind::I64),
        ("i8", ScalarKind::I8),
    ];
    for &(sfx, kind) in SUFFIXES {
        if let Some(stem) = raw.strip_suffix(sfx) {
            return (stem, Some(kind));
        }
    }
    (raw, None)
}

fn parse_int_literal(raw: &str) -> Result<Value, GraphemeError> {
    let (body, suffix) = split_int_suffix(raw);
    let (negative, unsigned_body) = match body.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    let (radix, digits_raw) = if let Some(rest) = unsigned_body
        .strip_prefix("0x")
        .or_else(|| unsigned_body.strip_prefix("0X"))
    {
        (16, rest)
    } else if let Some(rest) = unsigned_body
        .strip_prefix("0b")
        .or_else(|| unsigned_body.strip_prefix("0B"))
    {
        (2, rest)
    } else {
        (10, unsigned_body)
    };
    let clean: String = digits_raw.chars().filter(|&c| c != '_').collect();
    if clean.is_empty() {
        return Err(GraphemeError::parse_error(format!(
            "invalid integer literal '{raw}'"
        )));
    }
    let mag = u128::from_str_radix(&clean, radix)
        .map_err(|_| GraphemeError::parse_error(format!("invalid integer literal '{raw}'")))?;
    let val: i128 = if negative {
        -(mag as i128)
    } else {
        i128::try_from(mag).map_err(|_| {
            GraphemeError::parse_error(format!(
                "error[int_literal_out_of_range]: integer literal '{raw}' is out of range"
            ))
        })?
    };

    if let Some(kind) = suffix {
        let Some((lo, hi)) = kind.int_bounds() else {
            return Err(GraphemeError::parse_error(format!(
                "invalid integer suffix on '{raw}'"
            )));
        };
        if val < lo || val > hi {
            return Err(GraphemeError::parse_error(format!(
                "error[int_literal_out_of_range]: integer literal '{raw}' is out of range for {} ({lo}..={hi})",
                kind.as_str()
            )));
        }
        return Ok(Value::SizedInt {
            bits: kind.i128_to_bits_trunc(val),
            kind,
        });
    }

    if let Ok(i) = i64::try_from(val) {
        Ok(Value::Int(i))
    } else if !negative && let Ok(u) = u64::try_from(val) {
        Ok(Value::UInt(u))
    } else {
        Err(GraphemeError::parse_error(format!(
            "error[int_literal_out_of_range]: integer literal '{raw}' is out of 64-bit range"
        )))
    }
}

fn parse_float_literal(raw: &str) -> Result<Value, GraphemeError> {
    let (body, suffix) = if let Some(stem) = raw.strip_suffix("f32") {
        (stem, Some(ScalarKind::F32))
    } else if let Some(stem) = raw.strip_suffix("f64") {
        (stem, Some(ScalarKind::F64))
    } else {
        (raw, None)
    };
    let clean: String = body.chars().filter(|&c| c != '_').collect();
    let v: f64 = clean
        .parse()
        .map_err(|_| GraphemeError::parse_error(format!("invalid float literal '{raw}'")))?;
    match suffix {
        Some(ScalarKind::F32) => Ok(Value::SizedFloat {
            value: (v as f32) as f64,
            kind: ScalarKind::F32,
        }),
        Some(ScalarKind::F64) => Ok(Value::SizedFloat {
            value: v,
            kind: ScalarKind::F64,
        }),
        _ => Ok(Value::Float(v)),
    }
}

fn parse_string_lit(pair: Pair<Rule>) -> String {
    decode_string_literal(pair.as_str())
}

fn parse_char_lit(pair: Pair<Rule>) -> Result<char, GraphemeError> {
    decode_char_literal(pair.as_str()).map_err(GraphemeError::parse_error)
}

fn decode_char_literal(raw: &str) -> Result<char, String> {
    let interior = raw
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .ok_or_else(|| format!("malformed character literal {raw}"))?;
    if interior.is_empty() {
        return Err("empty character literal ''".to_string());
    }
    let mut chars = interior.chars();
    let ch = match chars.next() {
        Some('\\') => match chars.next() {
            Some('n') => '\n',
            Some('r') => '\r',
            Some('t') => '\t',
            Some('0') => '\0',
            Some('\\') => '\\',
            Some('\'') => '\'',
            Some('"') => '"',
            Some('u') => {
                if chars.next() != Some('{') {
                    return Err(format!("invalid unicode escape in character literal {raw}"));
                }
                let mut hex = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    hex.push(c);
                }
                if !closed || hex.is_empty() || hex.len() > 6 {
                    return Err(format!("invalid unicode escape in character literal {raw}"));
                }
                let code = u32::from_str_radix(&hex, 16).map_err(|_| {
                    format!("invalid hex code point '\\u{{{hex}}}' in character literal")
                })?;
                char::from_u32(code).ok_or_else(|| {
                    format!("invalid Unicode scalar value U+{code:04X} in character literal {raw}")
                })?
            }
            Some(other) => {
                return Err(format!(
                    "unknown escape sequence '\\{other}' in character literal {raw}"
                ));
            }
            None => return Err(format!("incomplete escape in character literal {raw}")),
        },
        Some(c) => c,
        None => return Err("empty character literal ''".to_string()),
    };
    if chars.next().is_some() {
        return Err(format!(
            "character literal {raw} must contain exactly one Unicode scalar value"
        ));
    }
    Ok(ch)
}

/// Decode one `"..."` literal.
///
/// The grammar has a single string form, and it may contain raw line breaks.
/// Single-line literals go through JSON, which is the escape set already
/// covered by the parser tests (`\"` `\\` `\/` `\b` `\f` `\n` `\r` `\t`
/// `\uXXXX`, including surrogate pairs). JSON rejects raw controls, so a
/// multiline literal used to miss that decode and keep the backslashes.
/// An unknown escape still leaves the interior undecoded, matching a one-line
/// literal that JSON rejects. There is no raw-string form.
fn decode_string_literal(raw: &str) -> String {
    if let Ok(decoded) = serde_json::from_str::<String>(raw) {
        return decoded;
    }
    let interior = raw
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(raw);
    unescape_string_body(interior).unwrap_or_else(|| interior.to_string())
}

fn unescape_string_body(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => out.push(decode_unicode_escape(&mut chars)?),
            _ => return None,
        }
    }
    Some(out)
}

fn decode_unicode_escape(chars: &mut std::str::Chars<'_>) -> Option<char> {
    let unit = read_hex4(chars)?;
    if (0xD800..=0xDBFF).contains(&unit) {
        let mut rest = chars.clone();
        if rest.next() == Some('\\')
            && rest.next() == Some('u')
            && let Some(low) = read_hex4(&mut rest)
            && (0xDC00..=0xDFFF).contains(&low)
        {
            *chars = rest;
            let cp = 0x10000 + (((unit - 0xD800) << 10) | (low - 0xDC00));
            return char::from_u32(cp);
        }
        return None;
    }
    if (0xDC00..=0xDFFF).contains(&unit) {
        return None;
    }
    char::from_u32(unit)
}

fn read_hex4(chars: &mut std::str::Chars<'_>) -> Option<u32> {
    let mut value = 0u32;
    for _ in 0..4 {
        let digit = chars.next()?.to_digit(16)?;
        value = (value << 4) | digit;
    }
    Some(value)
}

fn parse_extension_def(pair: Pair<Rule>) -> Result<crate::ast::ExtensionDef, GraphemeError> {
    let span = Some(source_pos(&pair));
    let mut inner = pair.into_inner();
    let keyword = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("extension definition missing keyword"))?
        .as_str()
        .to_string();
    let name = inner
        .next()
        .ok_or_else(|| GraphemeError::parse_error("extension definition missing name"))?
        .as_str()
        .to_string();

    let mut target = None;
    let mut headers = Vec::new();
    let mut raw_body = String::new();
    let mut body_pos = None;

    for part in inner {
        match part.as_rule() {
            Rule::kw_on => {}
            Rule::qualified_ident => {
                target = Some(part.as_str().to_string());
            }
            Rule::ext_header_mod => {
                let h_span = Some(source_pos(&part));
                let mut h_inner = part.into_inner();
                let h_kw = h_inner
                    .next()
                    .ok_or_else(|| GraphemeError::parse_error("extension header missing keyword"))?
                    .as_str()
                    .to_string();
                let atom_pair = h_inner
                    .next()
                    .ok_or_else(|| GraphemeError::parse_error("extension header missing value"))?;
                let atom = atom_pair
                    .into_inner()
                    .next()
                    .ok_or_else(|| GraphemeError::parse_error("empty extension header atom"))?;
                let value = match atom.as_rule() {
                    Rule::string_lit => Value::String(decode_string_literal(atom.as_str())),
                    Rule::int_lit => parse_int_literal(atom.as_str())?,
                    Rule::float_lit => parse_float_literal(atom.as_str())?,
                    Rule::bool_lit => Value::Bool(atom.as_str() == "true"),
                    Rule::qualified_ident => Value::Symbol(atom.as_str().to_string()),
                    other => {
                        return Err(GraphemeError::UnexpectedRule(format!("{other:?}")));
                    }
                };
                headers.push(crate::ast::ExtensionHeaderMod {
                    keyword: h_kw,
                    value,
                    span: h_span,
                });
            }
            Rule::ext_raw_body => {
                body_pos = Some(source_pos(&part));
                raw_body = part.as_str().to_string();
            }
            other => {
                return Err(GraphemeError::UnexpectedRule(format!("{other:?}")));
            }
        }
    }

    Ok(crate::ast::ExtensionDef {
        keyword,
        name,
        target,
        headers,
        raw_body,
        body_pos,
        span,
        symbol_map: std::collections::BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{BinaryOp, Definition, PipelineStep, UnaryOp, Value, ValueExpr};

    fn first_call_arg(source: &str, arg_name: &str) -> Value {
        let program = parse(source).expect("parse should succeed");
        let def = program
            .definitions
            .first()
            .expect("definition should exist");
        let query = match def {
            Definition::Query(query) => query,
            _ => panic!("expected query definition"),
        };
        let step = query
            .pipelines
            .first()
            .and_then(|pipeline| pipeline.steps.first())
            .expect("pipeline step should exist");
        let call = match step {
            PipelineStep::Field(call) => call,
            _ => panic!("expected field call step"),
        };

        call.args
            .iter()
            .find_map(|(name, value)| (name == arg_name).then_some(value.clone()))
            .expect("named arg should exist")
    }

    #[test]
    fn parses_common_escape_sequences_in_string_literals() {
        let source = r#"
query Escapes {
  core.echo(message: "line1\nline2\tindent")
}
"#;

        assert_eq!(
            first_call_arg(source, "message"),
            Value::String("line1\nline2\tindent".to_string())
        );
    }

    #[test]
    fn parses_escaped_quotes_and_backslashes() {
        let source = r#"
query Escapes {
  core.echo(message: "path C:\\tmp\\\"quote\"")
}
"#;

        assert_eq!(
            first_call_arg(source, "message"),
            Value::String("path C:\\tmp\\\"quote\"".to_string())
        );
    }

    fn expr_arg(expr: &str) -> Value {
        first_call_arg(
            &format!("query Q {{\n  core.echo(value: {expr})\n}}\n"),
            "value",
        )
    }

    fn binary(op: BinaryOp, left: Value, right: Value) -> Value {
        Value::Expr(Box::new(ValueExpr::Binary(op, left, right)))
    }

    fn var(name: &str) -> Value {
        Value::Variable(name.to_string())
    }

    #[test]
    fn value_expressions_follow_precedence() {
        assert_eq!(
            expr_arg("$a + $b * 2"),
            binary(
                BinaryOp::Add,
                var("a"),
                binary(BinaryOp::Mul, var("b"), Value::Int(2))
            )
        );
        assert_eq!(
            expr_arg("($a + $b) * 2"),
            binary(
                BinaryOp::Mul,
                binary(BinaryOp::Add, var("a"), var("b")),
                Value::Int(2)
            )
        );
        assert_eq!(
            expr_arg("$a - 1 - 2"),
            binary(
                BinaryOp::Sub,
                binary(BinaryOp::Sub, var("a"), Value::Int(1)),
                Value::Int(2)
            )
        );
        assert_eq!(
            expr_arg("$a > 1 && !$b || $c == done"),
            binary(
                BinaryOp::Or,
                binary(
                    BinaryOp::And,
                    binary(BinaryOp::Gt, var("a"), Value::Int(1)),
                    Value::Expr(Box::new(ValueExpr::Unary(UnaryOp::Not, var("b"))))
                ),
                binary(BinaryOp::Eq, var("c"), Value::Symbol("done".to_string()))
            )
        );
    }

    #[test]
    fn if_value_and_literals_stay_plain() {
        assert_eq!(
            expr_arg("if $n != 0 then busy else idle"),
            Value::Expr(Box::new(ValueExpr::If(
                binary(BinaryOp::Ne, var("n"), Value::Int(0)),
                Value::Symbol("busy".to_string()),
                Value::Symbol("idle".to_string())
            )))
        );
        assert_eq!(expr_arg("-3"), Value::Int(-3));
        assert_eq!(expr_arg("- 2.5"), Value::Float(-2.5));
        assert_eq!(expr_arg("ifx"), Value::Symbol("ifx".to_string()));
        assert_eq!(
            expr_arg("[1, -2, $a]"),
            Value::List(vec![Value::Int(1), Value::Int(-2), var("a")])
        );
    }

    #[test]
    fn expressions_leave_existing_step_syntax_intact() {
        let source = r#"
enum Status { draft, approved }

state_machine Lifecycle on Status {
    transition draft -> approved
}

struct Request { status: Status }

query Route on Request {
    match $state.status {
        case draft, approved => core.echo(message: "known")
        default => core.echo(message: "other")
    }
    |> transition $state.status -> approved
    |> if $state.status == approved then core.echo(message: "yes") else core.echo(message: "no")
}
"#;
        parse(source).expect("existing step syntax should still parse");
    }

    fn message_value(source: &str) -> Value {
        first_call_arg(source, "message")
    }

    #[test]
    fn string_literal_escapes_match_across_line_breaks() {
        let single = r#"
query Escapes {
  core.echo(message: "A\u0041 slash\/ bs\b ff\f cr\r tab\t nl\n quote\" back\\ smile\uD83D\uDE00\ntail")
}
"#;
        let multiline = r#"
query Escapes {
  core.echo(message: "A\u0041 slash\/ bs\b ff\f cr\r tab\t nl\n quote\" back\\ smile\uD83D\uDE00
tail")
}
"#;
        let expected = Value::String(format!(
            "AA slash/ bs{bs} ff{ff} cr\r tab\t nl\n quote\" back\\ smile{smile}\ntail",
            bs = '\u{0008}',
            ff = '\u{000c}',
            smile = '\u{1F600}',
        ));
        assert_eq!(message_value(single), expected);
        assert_eq!(message_value(multiline), expected);
    }

    #[test]
    fn string_literal_escapes_decode_code_block_quotes() {
        let source = r#"
query Escapes {
  core.echo(message: "import core from \"grapheme/core\"

query NeedsHttp {
  http.get(url: \"https://example.com\")
}
")
}
"#;
        assert_eq!(
            message_value(source),
            Value::String(
                "import core from \"grapheme/core\"\n\nquery NeedsHttp {\n  http.get(url: \"https://example.com\")\n}\n"
                    .to_string()
            )
        );
    }

    #[test]
    fn string_literal_escapes_reject_unknown_sequences() {
        assert_eq!(
            message_value(r#"query Q { core.echo(message: "line\n\q") }"#),
            Value::String("line\\n\\q".to_string())
        );
        let multiline = "query Q {\n  core.echo(message: \"keep \\\"q\\\" and \\q\nraw\")\n}\n";
        assert_eq!(
            message_value(multiline),
            Value::String("keep \\\"q\\\" and \\q\nraw".to_string())
        );
    }

    #[test]
    fn string_literal_escapes_reach_view_ir() {
        let source = r#"
query Ping { 1 }
view Sample {
  Text(content: "import core from \"grapheme/core\"
query NeedsHttp {
  http.get(url: \"https://example.com\")
}
")
}
"#;
        let artifact = crate::compile(source).expect("view should compile");
        let content = artifact.mir.views[0].root.props["content"]
            .as_str()
            .expect("text content");
        assert_eq!(
            content,
            "import core from \"grapheme/core\"\nquery NeedsHttp {\n  http.get(url: \"https://example.com\")\n}\n"
        );
        assert!(!content.contains("\\\""));
    }
}
