//! `ir` stays the JSON document grapheme-ui reads. It is exported from the
//! typed tree, and those bytes match the evaluator from before that tree.

use grapheme_runtime::{Color, StyleSize};
use grapheme_sdk::GraphemeEngine;

const STYLE: &str = r##"
state Counter { count: Int = 0 }
mutation Increment on Counter { apply { count: $count + 1 } }
view Box on Counter {
  Text("footer")
}
view CounterView on Counter {
  Column {
    style {
      width: fill
      gap: if $count == 0 then 4 else 8
      fill: bg
      align: center
      padding: { top: 1, right: 2, bottom: 3, left: 4 }
      color: "#abc"
      weight: bold
      hover { color: text }
    }
    Text("{$count}") { style { color: text_secondary, size: 13.5 } }
    Button(label: "Go", enabled: true) { on click: Increment }
    footer: Box
  }
}
glyph App on Counter { CounterView }
"##;

fn mount_ir(source: &str, glyph: &str) -> grapheme_runtime::AppSnapshot {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(source)
        .expect("session");
    session.mount(Some(glyph)).expect("mount")
}

fn assert_legacy_ir(snapshot: &grapheme_runtime::AppSnapshot, legacy: &str) {
    assert_eq!(snapshot.ir, snapshot.ir_json());
    assert_eq!(snapshot.ir, snapshot.tree.to_json());
    let encoded = serde_json::to_string_pretty(&snapshot.ir).unwrap();
    assert_eq!(encoded, legacy.trim_end_matches('\n'));
}

#[test]
fn example_programs_export_the_same_ir_bytes() {
    let counter = include_str!("../../../examples/view-counter.gr");
    let feed = include_str!("../../../examples/feed-view.gr");
    assert_legacy_ir(
        &mount_ir(counter, "CounterApp"),
        include_str!("golden/view-counter-ir.json"),
    );
    assert_legacy_ir(
        &mount_ir(feed, "FeedApp"),
        include_str!("golden/feed-view-ir.json"),
    );
    let styled = mount_ir(STYLE, "App");
    assert_legacy_ir(&styled, include_str!("golden/style-view-ir.json"));

    let tree = &styled.tree;
    let root = tree.root();
    assert_eq!(root.prim(tree), Some("Column"));
    assert_eq!(root.key(tree), "CounterView");
    assert_eq!(root.read_fields(tree), ["count"]);
    let style = root
        .prop(tree, "style")
        .and_then(|value| value.as_style())
        .expect("style slots");
    assert!(matches!(style.width, Some(StyleSize::Fill)));
    assert_eq!(style.gap.expect("gap").as_f64(), 4.0);
    let Some(Color::Role(role)) = style.fill.as_ref() else {
        panic!("theme role");
    };
    assert_eq!(tree.resolve(*role), "bg");
    let Some(Color::Rgba(rgba)) = style.color.as_ref() else {
        panic!("hex color");
    };
    assert_eq!(tree.resolve(rgba.literal), "#abc");
    assert_eq!((rgba.r, rgba.g, rgba.b), (0xaa, 0xbb, 0xcc));

    let text = tree.node(root.children()[0]);
    assert_eq!(text.prop_str(tree, "content"), Some("0"));
    assert_eq!(text.read_fields(tree), ["count"]);
    let button = tree.node(root.children()[1]);
    assert_eq!(button.prop_bool(tree, "enabled"), Some(true));
    assert_eq!(
        button.event_id(tree, "click"),
        Some("CounterView/1#click@1")
    );
    let footer = tree.node(root.children()[2]);
    assert_eq!(footer.view_name(tree), Some("Box"));
    assert_eq!(
        footer.prop_display(tree, "content").as_deref(),
        Some("footer")
    );
}
