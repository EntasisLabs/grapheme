//! RFC-0007 step 2: view grammar, View IR lowering and binding checks.

const PRELUDE: &str = r#"
state Counter {
  count: Int = 0
  derive double: Int = $count * 2
}
state Other { n: Int = 0 }
mutation Increment on Counter {
  apply { count: $count + 1 }
}
mutation Add($by: Int) on Counter {
  apply { count: $count + $by }
}
mutation Bump on Other {
  apply { n: $n + 1 }
}
query Read on Counter -> Int { $count }
"#;

fn compile(views: &str) -> Result<grapheme_compiler::pipeline::CompilationArtifact, String> {
    grapheme_compiler::compile(&format!("{PRELUDE}{views}")).map_err(|e| e.to_string())
}

fn error(views: &str) -> String {
    match compile(views) {
        Ok(_) => panic!("expected a compile error for: {views}"),
        Err(e) => e,
    }
}

#[test]
fn lowers_elements_props_keys_and_bindings() {
    let artifact = compile(
        r#"
view CounterView on Counter {
  Column(gap: 4) {
    value: Text("{$count} / {$double}")
    Text($count)
    increment: Button(label: "Increment") { on click: Increment }
    Button { on click: Add(by: $count + 1), Text("Add") }
  }
}
"#,
    )
    .expect("compiles");
    let ir = grapheme_artifact::view_ir_document(&artifact.mir.views);
    assert_eq!(ir["$ir"], "grapheme-ui/2");
    let root = &ir["views"][0]["root"];
    assert_eq!(ir["views"][0]["store"], "Counter");
    assert_eq!(root["$prim"], "Column");
    assert_eq!(root["key"], "CounterView");
    assert_eq!(root["props"]["gap"], 4);
    let keys: Vec<_> = root["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        [
            "CounterView/value",
            "CounterView/0",
            "CounterView/increment",
            "CounterView/1"
        ]
    );
    assert_eq!(
        root["children"][0]["props"]["content"],
        "{$state.count} / {$state.double}"
    );
    assert_eq!(
        root["children"][1]["props"]["content"],
        serde_json::json!({"$var": "state.count"})
    );
    assert_eq!(
        root["children"][2]["events"]["click"],
        serde_json::json!({"$action": "Increment"})
    );
    assert_eq!(root["children"][3]["events"]["click"]["$action"], "Add");
    assert_eq!(root["children"][3]["children"][0]["key"], "CounterView/1/0");
    assert!(
        artifact.lint_warnings.is_empty(),
        "{:?}",
        artifact.lint_warnings
    );
}

#[test]
fn programs_without_views_emit_no_views_field() {
    let artifact = compile("").expect("compiles");
    let mir = serde_json::to_value(&artifact.mir).unwrap();
    assert!(mir.get("views").is_none());
}

#[test]
fn view_references_lower_to_view_nodes() {
    let artifact = compile(
        r#"
view Footer { Row { Text("footer") } }
view Main on Counter { Column { footer: Footer } }
"#,
    )
    .expect("compiles");
    let main = artifact
        .mir
        .views
        .iter()
        .find(|v| v.name == "Main")
        .unwrap();
    let footer = &main.root.children[0];
    assert_eq!(footer.view.as_deref(), Some("Footer"));
    assert_eq!(footer.key, "Main/footer");
    assert!(footer.prim.is_none());
}

#[test]
fn rejects_steps_and_module_calls() {
    let err = error(r#"view V on Counter { Column { Text("a") |> core.echo() } }"#);
    assert!(err.contains("a view contains elements only"), "{err}");
    let err = error(r#"view V on Counter { Column { core.echo(x: 1) } }"#);
    assert!(err.contains("a view contains elements only"), "{err}");
}

#[test]
fn rejects_unknown_elements_props_events_and_children() {
    for (source, expected) in [
        (
            r#"view V on Counter { Grid { Text("a") } }"#,
            "unknown element 'Grid'",
        ),
        (
            r#"view V on Counter { Button(color: "red") { on click: Increment } }"#,
            "'Button' has no prop 'color'",
        ),
        (
            r#"view V on Counter { Column(gap: 1, gap: 2) { Text("a") } }"#,
            "prop 'gap' is given more than once",
        ),
        (
            r#"view V on Counter { Column(gap: "wide") { Text("a") } }"#,
            "prop 'gap' expects Int, found String",
        ),
        (
            r#"view V on Counter { Column { on click: Increment } }"#,
            "'Column' has no event 'click'",
        ),
        (
            r#"view V on Counter { Text("a") { Text("b") } }"#,
            "'Text' cannot have children",
        ),
        (
            r#"view V on Counter { Column("a") { Text("b") } }"#,
            "'Column' takes no positional content",
        ),
        (
            r#"view V on Counter { Column { a: Text("x"), a: Text("y") } }"#,
            "two children are named 'a'",
        ),
        (
            r#"view V on Counter { Text("a") Text("b") }"#,
            "exactly one root element",
        ),
        (r#"view V on Missing { Text("a") }"#, "not a declared state"),
        (
            r#"view V on Counter { Text("{$missing}") }"#,
            "'$missing' is not a field",
        ),
        (r#"view V { Text($count) }"#, "has no `on` state"),
        (r#"view Text { Text("a") }"#, "name of a built-in primitive"),
        (
            r#"view A on Other { Text("a") } view B on Counter { Column { A } }"#,
            "view 'A' is on state 'Other'",
        ),
    ] {
        let err = error(source);
        assert!(
            err.contains(expected),
            "{source}: expected '{expected}', got '{err}'"
        );
    }
}

#[test]
fn checks_binding_targets_and_arguments() {
    for (binding, expected) in [
        (
            "on click: Missing",
            "binding target 'Missing' is not declared",
        ),
        ("on click: Read", "'Read' is not a mutation or task"),
        (
            "on click: Bump",
            "'Bump' is not a mutation or task on state 'Counter'",
        ),
        ("on click: Add", "'Add' needs argument 'by'"),
        (
            "on click: Add(by: 1, by: 2)",
            "argument 'by' is given more than once",
        ),
        ("on click: Add(step: 1)", "'Add' has no parameter 'step'"),
        (
            "on click: Add(by: \"one\")",
            "argument 'by' of 'Add' expects Int, found String",
        ),
        (
            "on click: Increment\n on click: Increment",
            "event 'click' is bound more than once",
        ),
    ] {
        let err = error(&format!(
            "view V on Counter {{ Button(label: \"x\") {{ {binding} }} }}"
        ));
        assert!(
            err.contains(expected),
            "{binding}: expected '{expected}', got '{err}'"
        );
    }
    compile(r#"view V on Counter { Button(label: "x") { on click: Add(by: $count) } }"#)
        .expect("a field of the parameter's type is accepted");
    let err = error(r#"view V { Button(label: "x") { on click: Increment } }"#);
    assert!(err.contains("has no `on` state"), "{err}");
}

#[test]
fn textfield_change_supplies_value_as_payload_param() {
    let source = |body: &str| {
        format!(
            r#"
state Form {{ query: String = "" }}
mutation SetQuery($value: String) on Form {{ apply {{ query: $value }} }}
mutation NeedsTwo($value: String, $extra: String) on Form {{
  apply {{ query: $value }}
}}
view V on Form {{ {body} }}
"#
        )
    };
    let artifact = grapheme_compiler::compile(&source(
        r#"TextField(value: $query, label: "Q") { on change: SetQuery }"#,
    ))
    .unwrap();
    let view = artifact.mir.views.iter().find(|v| v.name == "V").unwrap();
    let binding = view.root.events.get("change").expect("change binding");
    assert_eq!(binding.target, "SetQuery");
    assert!(binding.args.is_empty());
    assert_eq!(binding.payload_params, vec!["value".to_string()]);

    let err =
        grapheme_compiler::compile(&source(r#"TextField(label: "Q") { on change: NeedsTwo }"#))
            .unwrap_err()
            .to_string();
    assert!(err.contains("'NeedsTwo' needs argument 'extra'"), "{err}");

    let err =
        grapheme_compiler::compile(&source(r#"TextField(label: "Q") { on click: SetQuery }"#))
            .unwrap_err()
            .to_string();
    assert!(err.contains("'TextField' has no event 'click'"), "{err}");
}

#[test]
fn warns_when_an_interactive_element_has_no_accessible_name() {
    let artifact =
        compile(r#"view V on Counter { Column { Button { on click: Increment } } }"#).unwrap();
    let lint = artifact
        .lint_warnings
        .iter()
        .find(|w| w.code == "view-accessibility")
        .expect("accessibility lint");
    assert!(lint.message.contains("element 'V/0'"), "{}", lint.message);

    for named in [
        r#"view V on Counter { Button(label: "Go") { on click: Increment } }"#,
        r#"view V on Counter { Button { on click: Increment, Text("Go") } }"#,
    ] {
        let artifact = compile(named).unwrap();
        assert!(
            !artifact
                .lint_warnings
                .iter()
                .any(|w| w.code == "view-accessibility"),
            "{named}"
        );
    }
}

#[test]
fn counter_example_compiles_under_strict_policy() {
    let source = include_str!("../../../examples/view-counter.gr");
    let ast = grapheme_compiler::parse(source).expect("parses");
    let artifact = grapheme_compiler::compile_program(
        ast,
        grapheme_compiler::CompileOptions {
            executable_kind_policy_mode:
                grapheme_compiler::verifier::ExecutableKindPolicyMode::StrictMutationOnly,
            ..grapheme_compiler::CompileOptions::default()
        },
    )
    .expect("strict compile");
    assert_eq!(artifact.mir.views.len(), 2);
    assert_eq!(artifact.mir.ui_glyphs.len(), 1);
    assert_eq!(artifact.mir.ui_glyphs[0].name, "CounterApp");
    assert_eq!(artifact.mir.ui_glyphs[0].root, "CounterView");
    assert_eq!(artifact.mir.ui_glyphs[0].expose, vec!["Increment"]);
    assert!(
        artifact.lint_warnings.is_empty(),
        "{:?}",
        artifact.lint_warnings
    );
}

#[test]
fn ui_glyph_rejects_unknown_store_expose_and_cross_store_root() {
    assert!(
        error("glyph App on Missing { Text(\"x\") }").contains("not a declared state"),
        "{}",
        error("glyph App on Missing { Text(\"x\") }")
    );
    assert!(
        error(
            r#"
view CounterView on Counter { Text("x") }
glyph App on Counter {
  expose Missing
  CounterView
}
"#
        )
        .contains("exposes 'Missing'"),
        "{}",
        error(
            r#"
view CounterView on Counter { Text("x") }
glyph App on Counter {
  expose Missing
  CounterView
}
"#
        )
    );
    assert!(
        error(
            r#"
view OtherView on Other { Text("x") }
glyph App on Counter { OtherView }
"#
        )
        .contains("which is on Other"),
        "{}",
        error(
            r#"
view OtherView on Other { Text("x") }
glyph App on Counter { OtherView }
"#
        )
    );
}

#[test]
fn ui_glyph_synthesizes_an_inline_root_view() {
    let artifact = compile(
        r#"
glyph CounterApp on Counter {
  Column {
    value: Text("{$count}")
    go: Button(label: "Go") { on click: Increment }
  }
}
"#,
    )
    .expect("compiles");
    assert_eq!(artifact.mir.ui_glyphs.len(), 1);
    assert_eq!(artifact.mir.ui_glyphs[0].root, "CounterApp");
    let view = artifact
        .mir
        .views
        .iter()
        .find(|v| v.name == "CounterApp")
        .expect("synthetic view");
    assert_eq!(view.store.as_deref(), Some("Counter"));
    assert_eq!(view.root.prim.as_deref(), Some("Column"));
    assert_eq!(view.root.key, "CounterApp");
}

const LIST_STATE: &str = r#"
struct Item { id: String label: String }
state Items {
  active: Bool = true
  items: [Item] = []
}
"#;

#[test]
fn lowers_view_if_and_for_with_stable_keys() {
    let artifact = compile(&format!(
        r#"{LIST_STATE}
view ItemsView on Items {{
  Column {{
  if $active {{
    Text("on")
  }}
  for $item in $items key $item.id {{
    Text($item.label)
  }}
  }}
}}
"#
    ))
    .expect("compiles");
    let ir = grapheme_artifact::view_ir_document(&artifact.mir.views);
    let root = &ir["views"][0]["root"];
    assert_eq!(root["$prim"], "Column");
    let keys: Vec<_> = root["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["ItemsView/$if", "ItemsView/$for"]);
    let if_node = &root["children"][0];
    assert!(if_node.get("$prim").is_none());
    assert!(if_node.get("$if").is_some());
    assert_eq!(if_node["children"][0]["key"], "ItemsView/$if/0");
    let for_node = &root["children"][1];
    assert!(for_node.get("$for").is_some());
    assert_eq!(for_node["$for"]["item"], "item");
    assert_eq!(
        for_node["$for"]["source"],
        serde_json::json!({"$var": "state.items"})
    );
    assert_eq!(
        for_node["$for"]["key"],
        serde_json::json!({"$var": "item.id"})
    );
    assert_eq!(for_node["children"][0]["key"], "ItemsView/$for/0");
}

#[test]
fn rejects_for_item_shadowing_store_field() {
    let err = error(&format!(
        r#"{LIST_STATE}
view V on Items {{
  Column {{
    for $active in $items key $active.id {{ Text("x") }}
  }}
}}
"#
    ));
    assert!(
        err.contains("for item '$active' has the same name as a field of the store"),
        "{err}"
    );
}

#[test]
fn rejects_unknown_item_field_outside_for_allows_inside_for() {
    let err = error(&format!(
        r#"{LIST_STATE}
view V on Items {{ Text($item.label) }}
"#
    ));
    assert!(
        err.contains("'$item.label' is not a field of state 'Items'"),
        "{err}"
    );
    compile(&format!(
        r#"{LIST_STATE}
view V on Items {{
  Column {{
    for $item in $items key $item.id {{
      Text($item.label)
    }}
  }}
}}
"#
    ))
    .expect("item fields resolve inside for");
}

#[test]
fn nested_if_inside_for_compiles() {
    let artifact = compile(&format!(
        r#"{LIST_STATE}
view V on Items {{
  Column {{
    for $item in $items key $item.id {{
      if $active {{
        Text($item.label)
      }}
    }}
  }}
}}
"#
    ))
    .expect("compiles");
    let view = artifact.mir.views.iter().find(|v| v.name == "V").unwrap();
    let for_node = view
        .root
        .children
        .iter()
        .find(|c| c.repeat.is_some())
        .unwrap();
    assert_eq!(for_node.key, "V/$for");
    let if_child = for_node.children.iter().find(|c| c.when.is_some()).unwrap();
    assert_eq!(if_child.key, "V/$for/$if");
    assert_eq!(
        if_child.children[0].props.get("content"),
        Some(&serde_json::json!({"$var": "item.label"}))
    );
}

#[test]
fn view_if_requires_bool() {
    let err = error(
        r#"
state S { show: Int = 0 }
view V on S {
  Column { if $show { Text("x") } }
}
"#,
    );
    assert!(
        err.contains("if condition must be Bool, found Int"),
        "{err}"
    );
}

#[test]
fn nested_for_sees_the_outer_item_and_rejects_shadowing() {
    compile(
        r#"
struct Post { id: String title: String }
struct Group { name: String posts: [Post] }
state Feed { groups: [Group] = [] }
view V on Feed {
  Column {
    for $group in $groups key $group.name {
      for $post in $group.posts key $post.id {
        Text($group.name)
      }
    }
  }
}
"#,
    )
    .expect("outer item stays in scope");
    let err = error(
        r#"
struct Post { id: String }
struct Group { name: String posts: [Post] }
state Feed { groups: [Group] = [] }
view V on Feed {
  Column {
    for $group in $groups key $group.name {
      for $group in $group.posts key $group.id {
        Text("x")
      }
    }
  }
}
"#,
    );
    assert!(err.contains("shadows an outer for binding"), "{err}");
}

#[test]
fn else_and_for_index_lower() {
    let artifact = compile(
        r#"
state S { show: Bool = true, items: [Int] = [] }
view V on S {
  Column {
    if $show { Text("yes") } else { Text("no") }
    for $item, $index in $items key $index {
      Text("{$index}")
    }
  }
}
"#,
    )
    .expect("else and index compile");
    let view = artifact.mir.views.iter().find(|v| v.name == "V").unwrap();
    let if_node = view
        .root
        .children
        .iter()
        .find(|c| c.when.is_some())
        .unwrap();
    assert_eq!(if_node.else_children.len(), 1);
    let for_node = view
        .root
        .children
        .iter()
        .find(|c| c.repeat.is_some())
        .unwrap();
    assert_eq!(
        for_node.repeat.as_ref().and_then(|r| r.index.as_deref()),
        Some("index")
    );
}

#[test]
fn unnamed_if_does_not_use_a_child_name() {
    let artifact = compile(
        r#"
state S { show: Bool = true }
view V on S {
  Column {
    if: Text("named")
    if $show { Text("branch") }
  }
}
"#,
    )
    .expect("compiles");
    let view = artifact.mir.views.iter().find(|v| v.name == "V").unwrap();
    let keys: Vec<_> = view.root.children.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, ["V/if", "V/$if"]);
}

#[test]
fn textfield_change_payload_must_match_the_parameter_type() {
    let err = error(
        r#"
state S { n: Int = 0, text: String = "" }
mutation SetInt($value: Int) on S { apply { n: $value } }
view V on S {
  TextField(label: "Q") { on change: SetInt }
}
"#,
    );
    assert!(
        err.contains("has type Int") && err.contains("String"),
        "{err}"
    );
    let err = error(
        r#"
state S { text: String = "" }
mutation Set($value: String) on S { apply { text: $value } }
view V on S {
  TextField(label: "Q") { on change: Set(value: "fixed") }
}
"#,
    );
    assert!(
        err.contains("supplied by the binding and by the event payload"),
        "{err}"
    );
    compile(
        r#"
state S { text: String = "" }
mutation Set($value: String) on S { apply { text: $value } }
view V on S {
  TextField(label: "Q") { on change: Set }
}
"#,
    )
    .expect("String payload matches a String parameter");
}

const DIVIDER_CATALOG: &str = r#"{
  "$catalog": "test/divider",
  "elements": [
    {
      "name": "Divider",
      "role": "separator",
      "content": false,
      "children": false,
      "props": [{ "name": "label", "type": "String" }],
      "events": [{ "name": "activate", "payload": [{ "name": "on", "type": "Bool" }] }]
    }
  ]
}"#;

fn compile_with_catalog(
    source: &str,
    catalog: &str,
) -> Result<grapheme_compiler::pipeline::CompilationArtifact, String> {
    let ast = grapheme_compiler::parse(source).map_err(|err| err.to_string())?;
    let options = grapheme_compiler::CompileOptions {
        element_catalog: grapheme_compiler::ElementCatalog::parse(catalog)
            .map_err(|err| err.to_string())?,
        ..grapheme_compiler::CompileOptions::default()
    };
    grapheme_compiler::compile_program(ast, options).map_err(|err| err.to_string())
}

#[test]
fn unknown_element_and_prop_name_the_catalog_and_a_position() {
    let source = "state S { n: Int = 0 }\nview V on S { Grid { Text(\"a\") } }\n";
    let err =
        compile_with_catalog(source, include_str!("../src/builtin_catalog.json")).unwrap_err();
    assert!(
        err.contains("unknown element 'Grid'")
            && err.contains("in catalog 'grapheme/builtins'")
            && err.contains("--> 2:15"),
        "{err}"
    );

    let source = "state S { n: Int = 0 }\nview V on S { Button(color: \"red\") }\n";
    let err =
        compile_with_catalog(source, include_str!("../src/builtin_catalog.json")).unwrap_err();
    assert!(
        err.contains("'Button' has no prop 'color'")
            && err.contains("in catalog 'grapheme/builtins'")
            && err.contains("--> 2:22"),
        "{err}"
    );
}

#[test]
fn loaded_catalog_accepts_a_new_element_and_checks_its_payload() {
    let source = r#"
state S { n: Int = 0 }
mutation Flip($on: Bool) on S { apply { n: 1 } }
view V on S { Divider(label: "rule") { on activate: Flip } }
"#;
    let artifact = compile_with_catalog(source, DIVIDER_CATALOG).expect("Divider compiles");
    let root = &artifact.mir.views[0].root;
    assert_eq!(root.prim.as_deref(), Some("Divider"));
    assert_eq!(root.role.as_deref(), Some("separator"));
    assert_eq!(root.props["label"], "rule");
    assert_eq!(root.events["activate"].payload_params, ["on"]);

    let err = compile_with_catalog(
        "state S { n: Int = 0 }\nview V on S { Button(label: \"Go\") }\n",
        DIVIDER_CATALOG,
    )
    .unwrap_err();
    assert!(
        err.contains("unknown element 'Button'") && err.contains("catalog 'test/divider'"),
        "{err}"
    );
}

const CARD_CATALOG: &str = r#"{
  "$catalog": "test/card",
  "elements": [
    {
      "name": "Card",
      "role": "group",
      "children": true,
      "props": [
        {
          "name": "surface",
          "type": { "enum": ["Glass", "Solid", "Flat"] },
          "required": true
        },
        { "name": "elevation", "type": "Float" },
        { "name": "tags", "type": { "list": "String" } },
        { "name": "levels", "type": { "list": "Float" } },
        { "name": "surfaces", "type": { "list": { "enum": ["Glass", "Solid"] } } }
      ],
      "events": []
    }
  ]
}"#;

#[test]
fn catalog_enum_accepts_a_bare_name_and_rejects_an_unknown_one() {
    let source = "state S { n: Int = 0 }\nmutation Nop on S { apply { n: $n } }\nview V on S { Card(surface: Glass) }\n";
    let artifact = compile_with_catalog(source, CARD_CATALOG).expect("Glass is a variant");
    let surface = &artifact.mir.views[0].root.props["surface"];
    assert_eq!(surface["$symbol"], "Glass", "{surface}");

    for (value, expected) in [
        ("Paper", "found 'Paper'"),
        ("solid", "found 'solid'"),
        ("\"Glass\"", "found String"),
        ("$n", "found Int"),
    ] {
        let err = compile_with_catalog(
            &format!("state S {{ n: Int = 0 }}\nview V on S {{ Card(surface: {value}) }}\n"),
            CARD_CATALOG,
        )
        .unwrap_err();
        assert!(
            err.contains("prop 'surface' expects Glass, Solid or Flat") && err.contains(expected),
            "{value}: {err}"
        );
    }

    let artifact = compile_with_catalog(
        "state S { n: Int = 0 }\nmutation Nop on S { apply { n: $n } }\nview V on S { Card(surface: if $n == 0 then Glass else Solid) }\n",
        CARD_CATALOG,
    )
    .expect("both branches are variants");
    let args = &artifact.mir.views[0].root.props["surface"]["$expr"]["args"];
    assert_eq!(args[1], "Glass");
    assert_eq!(args[2], "Solid");

    let err = compile_with_catalog(
        "state S { n: Int = 0 }\nview V on S { Card(surface: if $n == 0 then Glass else Paper) }\n",
        CARD_CATALOG,
    )
    .unwrap_err();
    assert!(
        err.contains("found 'Paper'") && err.contains("Glass, Solid or Flat"),
        "{err}"
    );
}

#[test]
fn missing_required_prop_is_a_compile_error() {
    let err = compile_with_catalog(
        "state S { n: Int = 0 }\nview V on S { Card(elevation: 12) }\n",
        CARD_CATALOG,
    )
    .unwrap_err();
    assert!(err.contains("prop 'surface' is required"), "{err}");

    compile_with_catalog(
        "state S { n: Int = 0 }\nmutation Nop on S { apply { n: $n } }\nview V on S { Card(surface: Flat) }\n",
        CARD_CATALOG,
    )
    .expect("optional props may be omitted");
}

#[test]
fn float_prop_accepts_an_int_literal_and_an_int_field() {
    let artifact = compile_with_catalog(
        "state S { n: Int = 0 }\nmutation Nop on S { apply { n: $n } }\nview V on S { Card(surface: Glass, elevation: 12, levels: [12, 1.5]) }\n",
        CARD_CATALOG,
    )
    .expect("Int is accepted for Float");
    let props = &artifact.mir.views[0].root.props;
    assert!(
        props["elevation"].as_number().unwrap().is_i64(),
        "elevation stays the integer 12, got {}",
        props["elevation"]
    );
    assert_eq!(props["elevation"], 12);
    assert!(props["levels"][0].as_number().unwrap().is_i64());
    assert!(props["levels"][1].as_number().unwrap().is_f64());

    compile_with_catalog(
        "state S { n: Int = 0 }\nmutation Nop on S { apply { n: $n } }\nview V on S { Card(surface: Glass, elevation: $n) }\n",
        CARD_CATALOG,
    )
    .expect("an Int field is accepted for Float");

    let err = compile_with_catalog(
        "state S { n: Int = 0, label: String = \"\" }\nview V on S { Card(surface: Glass, elevation: $label) }\n",
        CARD_CATALOG,
    )
    .unwrap_err();
    assert!(
        err.contains("prop 'elevation' expects Float, found String"),
        "{err}"
    );

    let err = error(r#"view V on Counter { Column(gap: 1.5) { Text("a") } }"#);
    assert!(err.contains("prop 'gap' expects Int, found Float"), "{err}");
}

#[test]
fn list_props_check_literals_and_field_types() {
    let artifact = compile_with_catalog(
        "state S { n: Int = 0 }\nmutation Nop on S { apply { n: $n } }\nview V on S { Card(surface: Glass, tags: [\"a\", \"b\"], surfaces: [Glass, Solid]) }\n",
        CARD_CATALOG,
    )
    .expect("list literals");
    let props = &artifact.mir.views[0].root.props;
    assert_eq!(props["tags"][0], "a");
    assert_eq!(props["tags"][1], "b");
    assert_eq!(props["surfaces"][0]["$symbol"], "Glass");
    assert_eq!(props["surfaces"][1]["$symbol"], "Solid");

    let err = compile_with_catalog(
        "state S { n: Int = 0 }\nview V on S { Card(surface: Glass, tags: [1]) }\n",
        CARD_CATALOG,
    )
    .unwrap_err();
    assert!(
        err.contains("prop 'tags[0]' expects String, found Int"),
        "{err}"
    );

    let err = compile_with_catalog(
        "state S { n: Int = 0 }\nview V on S { Card(surface: Glass, surfaces: [Paper]) }\n",
        CARD_CATALOG,
    )
    .unwrap_err();
    assert!(
        err.contains("prop 'surfaces[0]' expects Glass or Solid, found 'Paper'"),
        "{err}"
    );

    compile_with_catalog(
        "state S { n: Int = 0, levels: [Int] = [] }\nmutation Nop on S { apply { n: $n } }\nview V on S { Card(surface: Glass, levels: $levels) }\n",
        CARD_CATALOG,
    )
    .expect("[Int] field is accepted for [Float]");

    let err = compile_with_catalog(
        "state S { n: Int = 0, tags: [String] = [] }\nview V on S { Card(surface: Glass, levels: $tags) }\n",
        CARD_CATALOG,
    )
    .unwrap_err();
    assert!(
        err.contains("prop 'levels' expects [Float], found [String]"),
        "{err}"
    );

    compile_with_catalog(
        "state S { n: Int = 0 }\nmutation Nop on S { apply { n: $n } }\nview V on S { Card(surface: Glass, tags: []) }\n",
        CARD_CATALOG,
    )
    .expect("an empty list has nothing to contradict");
}

#[test]
fn catalog_enum_accepts_a_source_enum_whose_members_fit() {
    let source = |body: &str| {
        format!(
            r#"
enum Finish {{ Glass, Solid }}
enum Exact {{ Glass, Solid, Flat }}
enum Wide {{ Glass, Solid, Paper }}
enum Wider {{ Glass, Paper, Gloss }}
state S {{
  n: Int = 0
  label: String = ""
  finish: Finish = Glass
  exact: Exact = Glass
  wide: Wide = Glass
  wider: Wider = Glass
  finishes: [Finish] = []
  exacts: [Exact] = []
}}
mutation Nop on S {{ apply {{ n: $n }} }}
view V on S {{ {body} }}
"#
        )
    };

    let subset = compile_with_catalog(&source("Card(surface: $finish)"), CARD_CATALOG)
        .expect("Finish is a subset of Glass, Solid, Flat");
    assert_eq!(
        subset.mir.views[0].root.props["surface"]["$var"],
        "state.finish"
    );
    compile_with_catalog(&source("Card(surface: $exact)"), CARD_CATALOG)
        .expect("Exact matches the catalog variants");
    compile_with_catalog(
        &source("Card(surface: if $n == 0 then $finish else Glass)"),
        CARD_CATALOG,
    )
    .expect("an if branch is checked the same way");

    let err = compile_with_catalog(&source("Card(surface: $wide)"), CARD_CATALOG).unwrap_err();
    assert!(
        err.contains("prop 'surface' expects Glass, Solid or Flat")
            && err.contains("enum 'Wide' member 'Paper'"),
        "{err}"
    );
    let err = compile_with_catalog(&source("Card(surface: $wider)"), CARD_CATALOG).unwrap_err();
    assert!(
        err.contains("enum 'Wider' members 'Paper' and 'Gloss'"),
        "{err}"
    );
    let err = compile_with_catalog(&source("Card(surface: $label)"), CARD_CATALOG).unwrap_err();
    assert!(
        err.contains("prop 'surface' expects Glass, Solid or Flat, found String"),
        "{err}"
    );

    compile_with_catalog(
        &source("Card(surface: Glass, surfaces: [$finish, $finish])"),
        CARD_CATALOG,
    )
    .expect("a list of fitting enum fields");
    compile_with_catalog(
        &source("Card(surface: Glass, surfaces: $finishes)"),
        CARD_CATALOG,
    )
    .expect("a [Finish] field fits [Glass or Solid]");

    let err = compile_with_catalog(
        &source("Card(surface: Glass, surfaces: [$exact])"),
        CARD_CATALOG,
    )
    .unwrap_err();
    assert!(
        err.contains("prop 'surfaces[0]' expects Glass or Solid")
            && err.contains("enum 'Exact' member 'Flat'"),
        "{err}"
    );
    let err = compile_with_catalog(
        &source("Card(surface: Glass, surfaces: $exacts)"),
        CARD_CATALOG,
    )
    .unwrap_err();
    assert!(
        err.contains("prop 'surfaces' expects [Glass or Solid]")
            && err.contains("enum 'Exact' member 'Flat'"),
        "{err}"
    );
}

#[test]
fn style_block_typechecks_sizes_roles_and_states() {
    let artifact = compile(
        r##"
view CounterView on Counter {
  Column {
    style {
      width: fill, height: hug, min: { width: 120, height: 28 }, max: { width: 400 }
      padding: { x: 16, top: 14, bottom: 10 }
      gap: if $count == 0 then 4 else 8
      align: center, justify: space_between
      fill: bg
    }
    title: Text("{$count}") { style { size: 15, weight: semibold, color: text_secondary } }
    accent: Text("mark") { style { color: accent, fill: "#009fff" } }
    save: Button(label: "Save") {
      on click: Increment
      style {
        width: full, padding: 8, fill: control_off, weight: 600
        hover { fill: hover }
        pressed { fill: press }
        focused { fill: accent }
        disabled { color: disabled }
      }
    }
    }
}
"##,
    )
    .expect("style compiles");
    let root = &artifact.mir.views[0].root.props["style"];
    assert_eq!(root["width"], "fill");
    assert_eq!(root["height"], "hug");
    assert_eq!(root["min"]["width"], 120);
    assert_eq!(root["min"]["height"], 28);
    assert_eq!(root["max"]["width"], 400);
    assert_eq!(root["padding"]["left"], 16);
    assert_eq!(root["padding"]["right"], 16);
    assert_eq!(root["padding"]["top"], 14);
    assert_eq!(root["padding"]["bottom"], 10);
    assert_eq!(root["align"], "center");
    assert_eq!(root["justify"], "space_between");
    assert_eq!(root["fill"], serde_json::json!({"$role": "bg"}));
    assert_eq!(
        root["gap"]["$expr"]["args"][1], 4,
        "gap branches stay lengths: {}",
        root["gap"]
    );
    let title = &artifact.mir.views[0].root.children[0].props["style"];
    assert_eq!(title["size"], 15);
    assert_eq!(title["weight"], "semibold");
    assert_eq!(
        title["color"],
        serde_json::json!({"$role": "text_secondary"})
    );
    let accent = &artifact.mir.views[0].root.children[1].props["style"];
    assert_eq!(accent["color"], serde_json::json!({"$role": "accent"}));
    assert_eq!(accent["fill"], "#009fff");
    let button = &artifact.mir.views[0].root.children[2].props["style"];
    assert_eq!(button["width"], "fill", "`full` canonicalizes to fill");
    assert_eq!(button["padding"]["top"], 8);
    assert_eq!(button["padding"]["left"], 8);
    assert_eq!(button["weight"], 600);
    assert_eq!(
        button["hover"]["fill"],
        serde_json::json!({"$role": "hover"})
    );
    assert_eq!(
        button["pressed"]["fill"],
        serde_json::json!({"$role": "press"})
    );
    assert_eq!(
        button["focused"]["fill"],
        serde_json::json!({"$role": "accent"})
    );
    assert_eq!(
        button["disabled"]["color"],
        serde_json::json!({"$role": "disabled"})
    );
}

#[test]
fn style_resolves_identifiers_by_expected_type() {
    for (source, expected) in [
        (
            r#"view V on Counter { Text("a") { style { width: bg } } }"#,
            "expects fill, hug, or a length in px, rem, em, vw, vh, or ch, found theme role 'bg'",
        ),
        (
            r#"view V on Counter { Text("a") { style { fill: center } } }"#,
            "found alignment 'center'",
        ),
        (
            r#"view V on Counter { Text("a") { style { align: bg } } }"#,
            "found theme role 'bg'",
        ),
        (
            r#"view V on Counter { Text("a") { style { justify: stretch } } }"#,
            "found alignment 'stretch'",
        ),
        (
            r#"view V on Counter { Text("a") { style { size: accent } } }"#,
            "found theme role 'accent'",
        ),
        (
            r#"view V on Counter { Text("a") { style { weight: fill } } }"#,
            "found size 'fill'",
        ),
        (
            r#"view V on Counter { Text("a") { style { color: "not-a-color" } } }"#,
            "found 'not-a-color'",
        ),
        (
            r#"view V on Counter { Text("a") { style { width: -4 } } }"#,
            "length >= 0",
        ),
        (
            r#"view V on Counter { Text("a") { style { blur: 3 } } }"#,
            "style has no property 'blur'",
        ),
        (
            r#"view V on Counter { Text("a") { style { hover: accent } } }"#,
            "'hover' is an interaction state",
        ),
        (
            r#"view V on Counter { Text("a") { style { width: fill, width: hug } } }"#,
            "style property 'width' is given more than once",
        ),
        (
            r#"view V on Counter { Text("a") { style { hover { fill: accent }, hover { fill: bg } } } }"#,
            "interaction state 'hover' is given more than once",
        ),
        (
            r#"view V on Counter { Column { style { gap: 1 } style { gap: 2 } Text("a") } }"#,
            "style is given more than once",
        ),
        (
            r#"view V on Counter { Column { if true { style { gap: 1 } Text("a") } } }"#,
            "if { … } may only contain elements",
        ),
    ] {
        let err = error(source);
        assert!(
            err.contains(expected),
            "{source}\nexpected '{expected}', got '{err}'"
        );
    }
}
