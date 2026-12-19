//! Fluid style lengths: units and clamp/min/max (RFC-0007 C.5).

use serde_json::json;

fn compile(source: &str) -> Result<grapheme_compiler::pipeline::CompilationArtifact, String> {
    grapheme_compiler::compile(source).map_err(|err| err.to_string())
}

fn error(source: &str) -> String {
    match compile(source) {
        Ok(_) => panic!("expected a compile error for: {source}"),
        Err(err) => err,
    }
}

fn style_of(source: &str) -> serde_json::Value {
    let artifact = compile(source).expect("compiles");
    artifact.mir.views[0].root.props["style"].clone()
}

const HEADER: &str = r#"
state Counter { count: Int = 0 }
query Ping { 1 }
view V on Counter {
"#;

fn view(body: &str) -> String {
    format!("{HEADER}{body}\n}}\n")
}

#[test]
fn lengths_lower_to_numbers_or_length_objects() {
    let style = style_of(&view(
        r##"
  Column {
    style {
      width: 100px
      height: 40
      max: { width: 60ch, height: 100 }
      padding: { x: clamp(1rem, 4vw, 3rem), top: clamp(2.5rem, 7vh, 4.5rem) }
      gap: min(4vw, 2rem)
      margin: { x: auto, top: 1em }
      below(760) { size: max(1rem, 2vw) }
    }
    Text("a")
  }
"##,
    ));
    assert_eq!(style["width"], 100, "Npx is a px number");
    assert_eq!(style["height"], 40, "a bare number stays px");
    assert_eq!(
        style["max"]["width"],
        json!({ "$length": { "value": 60, "unit": "ch" } })
    );
    assert_eq!(style["max"]["height"], 100);
    let clamp_x = json!({
        "$length": {
            "op": "clamp",
            "args": [
                { "$length": { "value": 1, "unit": "rem" } },
                { "$length": { "value": 4, "unit": "vw" } },
                { "$length": { "value": 3, "unit": "rem" } }
            ]
        }
    });
    assert_eq!(style["padding"]["left"], clamp_x);
    assert_eq!(style["padding"]["right"], clamp_x);
    assert!(style["padding"].get("bottom").is_none());
    assert_eq!(
        style["padding"]["top"]["$length"]["args"][1]["$length"]["unit"],
        "vh"
    );
    assert_eq!(style["gap"]["$length"]["op"], "min");
    assert_eq!(style["margin"]["left"], "auto");
    assert_eq!(style["margin"]["right"], "auto");
    assert_eq!(
        style["margin"]["top"],
        json!({ "$length": { "value": 1, "unit": "em" } })
    );
    assert_eq!(style["below"][0]["px"], 760);
    assert_eq!(style["below"][0]["size"]["$length"]["op"], "max");

    let text = &artifact_child_style(&view(
        r##"
  Column {
    Text("a") {
      style {
        size: clamp(1.75rem, min(3vw, 2rem), 2.5rem)
        line_height: 20px
        letter_spacing: -0.02
        radius: 2px
        top: -8px
        border: { width: 0.25rem, color: "#1f3528" }
      }
    }
  }
"##,
    ));
    assert_eq!(text["size"]["$length"]["op"], "clamp");
    assert_eq!(text["size"]["$length"]["args"][1]["$length"]["op"], "min");
    assert_eq!(
        text["line_height"], 20,
        "integer Npx on line_height stays px"
    );
    assert_eq!(text["letter_spacing"], -0.02);
    assert_eq!(text["radius"], 2);
    assert_eq!(text["top"], -8);
    assert_eq!(
        text["border"]["width"],
        json!({ "$length": { "value": 0.25, "unit": "rem" } })
    );
    assert_eq!(text["border"]["color"], "#1f3528");
}

fn artifact_child_style(source: &str) -> serde_json::Value {
    let artifact = compile(source).expect("compiles");
    artifact.mir.views[0].root.children[0].props["style"].clone()
}

#[test]
fn length_addition_and_subtraction_lower_to_ops() {
    let style = style_of(&view(
        r#"
  Text("a") {
    style {
      size: clamp(1.7rem, 2.6vw + 0.6rem, 2.4rem)
      gap: 2rem - 0.5rem
      padding: 1rem + 2vw - 1px
    }
  }
"#,
    ));
    let preferred = &style["size"]["$length"]["args"][1];
    assert_eq!(preferred["$length"]["op"], "add");
    assert_eq!(preferred["$length"]["args"][0]["$length"]["unit"], "vw");
    assert_eq!(preferred["$length"]["args"][0]["$length"]["value"], 2.6);
    assert_eq!(preferred["$length"]["args"][1]["$length"]["unit"], "rem");
    assert_eq!(preferred["$length"]["args"][1]["$length"]["value"], 0.6);
    assert_eq!(style["size"]["$length"]["args"][0]["$length"]["value"], 1.7);
    assert_eq!(style["size"]["$length"]["args"][2]["$length"]["value"], 2.4);

    assert_eq!(style["gap"]["$length"]["op"], "sub");
    assert_eq!(style["gap"]["$length"]["args"][0]["$length"]["value"], 2);
    assert_eq!(style["gap"]["$length"]["args"][1]["$length"]["value"], 0.5);

    let padding = &style["padding"]["top"]["$length"];
    assert_eq!(padding["op"], "sub");
    assert_eq!(padding["args"][0]["$length"]["op"], "add");
    assert_eq!(
        padding["args"][1], 1,
        "a px term inside a sum stays a number"
    );

    let numbers = style_of(&view(
        r#"
  Text("a") { style { gap: 4 + 4 } }
"#,
    ));
    assert_eq!(numbers["gap"]["$expr"]["op"], "+");
    assert_eq!(numbers["gap"]["$expr"]["args"], json!([4, 4]));
}

#[test]
fn if_branches_can_be_lengths() {
    let style = style_of(&view(
        r#"
  Text("a") {
    style { size: if $count == 0 then 40px else clamp(1rem, 3vw, 2.5rem) }
  }
"#,
    ));
    assert_eq!(style["size"]["$expr"]["op"], "if");
    assert_eq!(style["size"]["$expr"]["args"][1], 40);
    assert_eq!(style["size"]["$expr"]["args"][2]["$length"]["op"], "clamp");
}

#[test]
fn rejects_bad_lengths() {
    let cases = [
        (
            r#"view V on Counter { Text("a") { style { padding: clamp(1rem, 4vw) } } }"#,
            "clamp() takes 3 lengths, found 2",
        ),
        (
            r#"view V on Counter { Text("a") { style { gap: min(4vw) } } }"#,
            "min() takes at least 2 lengths, found 1",
        ),
        (
            r#"view V on Counter { Text("a") { style { padding: -1rem } } }"#,
            "length >= 0",
        ),
        (
            r#"view V on Counter { Text("a") { style { letter_spacing: 0.02em } } }"#,
            "em ratio",
        ),
        (
            r#"view V on Counter { Text("a") { style { line_height: 1.2rem } } }"#,
            "line_height",
        ),
        (
            r#"view V on Counter { Text("a") { style { radius: 2.5px } } }"#,
            "integer",
        ),
        (r#"state S { pad: Int = 1rem }"#, "1rem"),
    ];
    for (source, expected) in cases {
        let err = error(&format!("state Counter {{ count: Int = 0 }}\n{source}"));
        assert!(
            err.contains(expected),
            "{source}\nexpected '{expected}', got '{err}'"
        );
    }
}
