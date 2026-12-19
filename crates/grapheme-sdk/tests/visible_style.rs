//! `visible` is a bool on the evaluated style. `below(px)` overrides it.
//! The SDK reads that bool back off the tree; it does not turn it into a
//! display mode.

use grapheme_runtime::EvalTree;
use grapheme_sdk::GraphemeEngine;
use serde_json::{Value as JsonValue, json};

const MENU: &str = r#"
query Ping { 1 }
state Site { page: Int = 1 }

style MobileMenu {
  visible: false
}

style DesktopBar {
  visible: true
}

view Menu on Site {
  Column {
    mobile: Row {
      style MobileMenu
      style { below(720) { visible: true } }
      Text("mobile")
    }
    desktop: Row {
      style DesktopBar
      style { below(720) { visible: false } }
      Text("desktop")
    }
  }
}

glyph App on Site { Menu }
"#;

fn mount() -> grapheme_runtime::AppSnapshot {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(MENU)
        .expect("session");
    session.mount(Some("App")).expect("mount")
}

fn style_of<'a>(ir: &'a JsonValue, key: &str) -> &'a JsonValue {
    let child = ir["root"]["children"]
        .as_array()
        .expect("children")
        .iter()
        .find(|child| child["key"] == key)
        .unwrap_or_else(|| panic!("missing {key}"));
    &child["props"]["style"]
}

#[test]
fn sdk_deserializes_visible_and_below_overrides() {
    let snapshot = mount();
    assert_eq!(snapshot.ir, snapshot.ir_json());
    assert_eq!(snapshot.ir, snapshot.tree.to_json());

    let mobile = style_of(&snapshot.ir, "Menu/mobile");
    assert_eq!(mobile["visible"], json!(false));
    assert_eq!(mobile["below"][0]["px"], json!(720));
    assert_eq!(mobile["below"][0]["visible"], json!(true));

    let desktop = style_of(&snapshot.ir, "Menu/desktop");
    assert_eq!(desktop["visible"], json!(true));
    assert_eq!(desktop["below"][0]["px"], json!(720));
    assert_eq!(desktop["below"][0]["visible"], json!(false));

    let tree = &snapshot.tree;
    let root = tree.root();
    for (key, top, below) in [
        ("Menu/mobile", Some(false), Some(true)),
        ("Menu/desktop", Some(true), Some(false)),
    ] {
        let node = root
            .children()
            .iter()
            .map(|id| tree.node(*id))
            .find(|node| node.key(tree) == key)
            .unwrap_or_else(|| panic!("missing {key}"));
        let style = node
            .prop(tree, "style")
            .and_then(|value| value.as_style())
            .unwrap_or_else(|| panic!("{key} style slots"));
        assert_eq!(style.visible, top, "{key}");
        assert_eq!(style.below.len(), 1, "{key}");
        assert_eq!(style.below[0].px, 720, "{key}");
        assert_eq!(style.below[0].style.visible, below, "{key}");
    }

    let document = json!({
        "$ir": "grapheme-ui/1",
        "root": {
            "$prim": "Column",
            "key": "Menu",
            "children": [
                {
                    "$prim": "Row",
                    "key": "Menu/mobile",
                    "props": {
                        "style": {
                            "visible": false,
                            "below": [{ "px": 720, "visible": true }]
                        }
                    }
                },
                {
                    "$prim": "Row",
                    "key": "Menu/desktop",
                    "props": {
                        "style": {
                            "visible": true,
                            "below": [{ "px": 720, "visible": false }]
                        }
                    }
                }
            ]
        }
    });
    let decoded = EvalTree::from_json(&document).expect("decode");
    assert_eq!(decoded.to_json(), document);
    let decoded_root = decoded.root();
    let mobile = decoded.node(decoded_root.children()[0]);
    let style = mobile
        .prop(&decoded, "style")
        .and_then(|value| value.as_style())
        .expect("decoded style");
    assert_eq!(style.visible, Some(false));
    assert_eq!(style.below[0].style.visible, Some(true));
    let desktop = decoded.node(decoded_root.children()[1]);
    let style = desktop
        .prop(&decoded, "style")
        .and_then(|value| value.as_style())
        .expect("decoded desktop style");
    assert_eq!(style.visible, Some(true));
    assert_eq!(style.below[0].style.visible, Some(false));
}
