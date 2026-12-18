//! Adopted 2026-12-17 UI syntax: const, theme, named style, below(), view params and slots.

use grapheme_artifact::{MirProgram, MirView};
use grapheme_compiler::ast::{Definition, Value};
use grapheme_compiler::parse;

const PRELUDE: &str = r#"
struct LinkItem { label: String href: String }
state Site {
  learn: [LinkItem] = []
  page: Int = 1
}
query Ping { 1 }
"#;

fn compile(source: &str) -> Result<grapheme_compiler::pipeline::CompilationArtifact, String> {
    grapheme_compiler::compile(&format!("{PRELUDE}{source}")).map_err(|err| err.to_string())
}

fn error(source: &str) -> String {
    match compile(source) {
        Ok(_) => panic!("expected a compile error for: {source}"),
        Err(err) => err,
    }
}

fn view_named<'a>(views: &'a [MirView], name: &str) -> &'a MirView {
    views
        .iter()
        .find(|view| view.name == name)
        .unwrap_or_else(|| {
            panic!("missing view {name}");
        })
}

fn round_trip_program(program: &MirProgram) -> MirProgram {
    let json = serde_json::to_value(program).unwrap();
    serde_json::from_value(json).unwrap()
}

#[test]
fn parses_const_theme_and_named_style() {
    let program = parse(
        r##"
const PAGE_MAX = 1216
const FONT_SANS = "IBM Plex Sans"
theme SiteTheme {
  paper: "#f5f2ea"
  ink: "#1f3528"
  radius_sm: 2
  dark { paper: "#141a16", ink: "#ece8df" }
}
style NavLink {
  size: 14
  decoration: none
  hover { color: SiteTheme.ink }
}
view Placeholder { Text("ok") }
"##,
    )
    .expect("parses");
    let consts: Vec<_> = program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Const(item) => Some((item.name.as_str(), item.value.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        consts,
        vec![
            ("PAGE_MAX", Value::Int(1216)),
            ("FONT_SANS", Value::String("IBM Plex Sans".to_string())),
        ]
    );
    let theme = program
        .definitions
        .iter()
        .find_map(|def| match def {
            Definition::Theme(theme) => Some(theme),
            _ => None,
        })
        .expect("theme");
    assert_eq!(theme.name, "SiteTheme");
    assert_eq!(theme.tokens[0].name, "paper");
    assert_eq!(
        theme.tokens[0].dark,
        Some(Value::String("#141a16".to_string()))
    );
    assert!(theme.tokens[2].dark.is_none());
    let style = program
        .definitions
        .iter()
        .find_map(|def| match def {
            Definition::NamedStyle(style) => Some(style),
            _ => None,
        })
        .expect("style");
    assert_eq!(style.name, "NavLink");
    assert!(!style.style.items.is_empty());
}

#[test]
fn lowers_tokens_named_style_below_and_view_calls() {
    let artifact = compile(
        r##"
const PAGE_MAX = 1216
const FONT_SANS = "IBM Plex Sans"

theme SiteTheme {
  paper: "#f5f2ea"
  ink: "#1f3528"
  ink_muted: "#4f6656"
  radius_sm: 2
  dark { paper: "#141a16", ink: "#ece8df" }
}

style NavLink {
  size: 14
  weight: medium
  color: SiteTheme.ink_muted
  decoration: none
  hover { color: SiteTheme.ink }
}

view LinkList(heading: String, items: [LinkItem]) {
  col: Column {
    title: Text(heading)
    for item in items key item.label {
      row: Text(item.label)
    }
  }
}

view PageSection(eyebrow: String = "") {
  slot body
  section: Column {
    body
  }
}

view SiteFoot on Site {
  cols: Column {
    style {
      width: fill, gap: 32, padding: { x: 32 }
      below(900) { columns: [1, 1] }
      below(560) { columns: [1] }
    }
    learn_col: LinkList(heading: "LEARN", items: learn)
    refusal: PageSection(eyebrow: "FAILS CLOSED") {
      body: Row { Text("closed") }
    }
    shell: Column {
      style { width: fill, max: { width: PAGE_MAX }, fill: SiteTheme.paper, margin: { x: auto } }
    }
    title: Text("hello") {
      style {
        font: FONT_SANS
        size: 40
        line_height: 1.15
        letter_spacing: -0.02
        color: ink
      }
    }
    links: Row {
      style NavLink
      style { color: "#ffffff", below(760) { direction: column } }
      Text("go")
    }
    mark: Text(page)
  }
}

glyph LandingApp on Site theme SiteTheme {
  SiteFoot
}
"##,
    )
    .expect("compiles");

    let again = round_trip_program(&artifact.mir);
    assert_eq!(
        serde_json::to_value(&again.views).unwrap(),
        serde_json::to_value(&artifact.mir.views).unwrap()
    );
    assert_eq!(again.consts.len(), artifact.mir.consts.len());
    assert_eq!(again.themes.len(), artifact.mir.themes.len());
    assert_eq!(again.named_styles.len(), artifact.mir.named_styles.len());

    assert_eq!(artifact.mir.consts[0].name, "PAGE_MAX");
    assert_eq!(artifact.mir.consts[0].value, 1216);
    assert_eq!(artifact.mir.themes[0].name, "SiteTheme");
    assert_eq!(
        artifact.mir.themes[0].tokens[0].dark.as_ref().unwrap(),
        "#141a16"
    );
    assert!(artifact.mir.themes[0].tokens[3].dark.is_none());
    assert_eq!(
        artifact.mir.ui_glyphs[0].theme.as_deref(),
        Some("SiteTheme")
    );
    assert_eq!(artifact.mir.ui_glyphs[0].root, "SiteFoot");

    let named = &artifact.mir.named_styles[0];
    assert_eq!(named.name, "NavLink");
    assert_eq!(named.style["size"], 14);
    assert_eq!(named.style["decoration"], "none");
    assert_eq!(named.style["color"]["$theme"], "SiteTheme");
    assert_eq!(named.style["color"]["$key"], "ink_muted");
    assert!(named.style["color"].get("$light").is_none());
    assert_eq!(named.style["hover"]["color"]["$key"], "ink");

    let list = view_named(&artifact.mir.views, "LinkList");
    assert_eq!(list.params.len(), 2);
    assert_eq!(list.params[0].name, "heading");
    assert_eq!(list.params[0].type_name, "String");
    assert!(list.params[0].default.is_none());
    assert_eq!(list.params[1].type_name, "[LinkItem]");
    assert_eq!(
        list.root.children[0].props["content"],
        serde_json::json!({ "$var": "heading" })
    );
    let repeated = list
        .root
        .children
        .iter()
        .find(|child| child.repeat.is_some())
        .expect("for");
    assert_eq!(repeated.repeat.as_ref().unwrap().item, "item");
    assert_eq!(
        repeated.repeat.as_ref().unwrap().source,
        serde_json::json!({ "$var": "items" })
    );
    assert_eq!(
        repeated.repeat.as_ref().unwrap().key,
        serde_json::json!({ "$var": "item.label" })
    );

    let section = view_named(&artifact.mir.views, "PageSection");
    assert_eq!(section.slots, vec!["body".to_string()]);
    assert_eq!(section.params[0].default.as_ref().unwrap(), "");
    assert_eq!(section.root.children[0].slot.as_deref(), Some("body"));
    assert!(section.root.children[0].prim.is_none());

    let foot = view_named(&artifact.mir.views, "SiteFoot");
    let cols = &foot.root;
    let style = &cols.props["style"];
    assert_eq!(style["width"], "fill");
    assert_eq!(style["padding"]["left"], 32);
    assert_eq!(style["below"][0]["px"], 900);
    assert_eq!(style["below"][0]["columns"], serde_json::json!([1, 1]));
    assert_eq!(style["below"][1]["px"], 560);
    assert_eq!(style["below"][1]["columns"], serde_json::json!([1]));

    let call = &cols.children[0];
    assert_eq!(call.view.as_deref(), Some("LinkList"));
    assert_eq!(call.props["heading"], "LEARN");
    assert_eq!(
        call.props["items"],
        serde_json::json!({ "$var": "state.learn" })
    );

    let refusal = &cols.children[1];
    assert_eq!(refusal.view.as_deref(), Some("PageSection"));
    assert_eq!(refusal.props["eyebrow"], "FAILS CLOSED");
    assert_eq!(refusal.children[0].fills.as_deref(), Some("body"));
    assert_eq!(refusal.children[0].prim.as_deref(), Some("Row"));

    let shell = &cols.children[2].props["style"];
    assert_eq!(shell["max"]["width"], 1216);
    assert_eq!(shell["fill"]["$theme"], "SiteTheme");
    assert_eq!(shell["fill"]["$key"], "paper");
    assert_eq!(shell["margin"]["left"], "auto");
    assert_eq!(shell["margin"]["right"], "auto");

    let title = &cols.children[3].props["style"];
    assert_eq!(title["font"], "IBM Plex Sans");
    assert_eq!(title["line_height"], 1.15);
    assert_eq!(title["letter_spacing"], -0.02);
    assert_eq!(title["color"]["$key"], "ink");

    let links = &cols.children[4].props["style"];
    assert_eq!(links["size"], 14, "named style is applied");
    assert_eq!(links["weight"], "medium");
    assert_eq!(links["decoration"], "none");
    assert_eq!(links["color"], "#ffffff", "inline color overrides NavLink");
    assert_eq!(links["hover"]["color"]["$key"], "ink");
    assert_eq!(links["below"][0]["px"], 760);
    assert_eq!(links["below"][0]["direction"], "column");

    let mark = &cols.children[5];
    assert_eq!(
        mark.props["content"],
        serde_json::json!({ "$var": "state.page" })
    );
}

#[test]
fn inline_style_accepts_the_flat_keys() {
    let artifact = compile(
        r##"
view V on Site {
  Column {
    style {
      width: 320, below(760) { width: fill }, fill: "#1e1d1a", padding: 18
    }
    Text("a") {
      style {
        font: "IBM Plex Mono"
        whitespace: pre
        opacity: 0.8
        transform: uppercase
        radius: 2
        border: { width: 1, color: "#1f3528" }
        decoration: none
        position: sticky
        top: 0
        wrap: true
      }
    }
  }
}
"##,
    )
    .expect("compiles");
    let root = &artifact.mir.views[0].root.props["style"];
    assert_eq!(root["width"], 320);
    assert_eq!(root["below"][0]["width"], "fill");
    assert_eq!(root["fill"], "#1e1d1a");
    assert_eq!(root["padding"]["top"], 18);
    let text = &artifact.mir.views[0].root.children[0].props["style"];
    assert_eq!(text["font"], "IBM Plex Mono");
    assert_eq!(text["whitespace"], "pre");
    assert_eq!(text["opacity"], 0.8);
    assert_eq!(text["transform"], "uppercase");
    assert_eq!(text["radius"], 2);
    assert_eq!(text["border"]["width"], 1);
    assert_eq!(text["border"]["color"], "#1f3528");
    assert_eq!(text["position"], "sticky");
    assert_eq!(text["top"], 0);
    assert_eq!(text["wrap"], true);
    let again = round_trip_program(&artifact.mir);
    assert_eq!(
        serde_json::to_value(&again.views[0]).unwrap(),
        serde_json::to_value(&artifact.mir.views[0]).unwrap()
    );
}

#[test]
fn rejects_dollar_theme_unknown_key_wrong_type_and_unplaced_slot() {
    let dollar = error(
        r##"
theme SiteTheme { ink: "#1f3528" }
view V on Site { Text("a") { style { color: $SiteTheme.ink } } }
"##,
    );
    assert!(dollar.contains("uses '$' for a theme"), "{dollar}");
    let bare = error(
        r##"
theme SiteTheme { ink: "#1f3528" }
view V on Site { Text("a") { style { color: $ink } } }
"##,
    );
    assert!(bare.contains("uses '$' for a theme"), "{bare}");

    let unknown = error(r#"view V on Site { Text("a") { style { blur: 2 } } }"#);
    assert!(
        unknown.contains("style has no property 'blur'"),
        "{unknown}"
    );

    let wrong = error(r#"view V on Site { Text("a") { style { font: 12 } } }"#);
    assert!(
        wrong.contains("font") && wrong.contains("font name"),
        "{wrong}"
    );

    let opacity = error(r#"view V on Site { Text("a") { style { opacity: 2 } } }"#);
    assert!(opacity.contains("from 0 to 1"), "{opacity}");

    let unplaced = error(
        r#"
view PageSection {
  slot body
  Column { Text("no hole") }
}
"#,
    );
    assert!(
        unplaced.contains("declares slot 'body' but never places it"),
        "{unplaced}"
    );
}
