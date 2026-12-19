//! Evaluated style slots carry fluid lengths for grapheme-ui.

use grapheme_runtime::{LengthUnit, StyleSize};
use grapheme_sdk::{FluidLength, FluidMarginEdge, GraphemeEngine};

const SOURCE: &str = r#"
state Counter { count: Int = 0 }
query Ping { 1 }
view Page on Counter {
  Column {
    style {
      width: 100px
      max: { width: 60ch }
      padding: clamp(1rem, 4vw, 3rem)
      size: if $count == 0 then 40px else clamp(1.75rem, 3vw, 2.5rem)
    }
    Text("a")
  }
}
glyph App on Counter { Page }
"#;

#[test]
fn mount_carries_fluid_lengths_and_keeps_px_numbers() {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(SOURCE)
        .expect("session");
    let snap = session.mount(Some("App")).expect("mount");
    let style = snap
        .tree
        .root()
        .prop(&snap.tree, "style")
        .and_then(|value| value.as_style())
        .expect("style");

    assert!(matches!(style.width, Some(StyleSize::Px(_))));
    assert!(style.padding.is_none());
    let padding = style.fluid.padding.as_ref().expect("fluid padding");
    assert!(matches!(padding.top, Some(FluidLength::Clamp { .. })));
    assert!(matches!(
        padding.left.as_ref(),
        Some(FluidLength::Clamp { .. })
    ));

    assert!(style.max.is_none());
    match style
        .fluid
        .max
        .as_ref()
        .and_then(|edges| edges.width.as_ref())
    {
        Some(FluidLength::Unit {
            value,
            unit: LengthUnit::Ch,
        }) => assert_eq!(value.as_f64(), 60.0),
        other => panic!("expected 60ch, got {other:?}"),
    }

    // `$count` is 0, so the if resolves to the px branch. The other branch
    // stays in the compiler IR; the evaluated tree carries the chosen length.
    let Some(grapheme_runtime::StyleNumber::Int(40)) = style.size else {
        panic!("expected evaluated size 40, got {:?}", style.size);
    };
    assert!(style.fluid.size.is_none());
    assert_eq!(snap.ir["root"]["props"]["style"]["size"], 40);
    assert_eq!(
        snap.ir["root"]["props"]["style"]["padding"]["top"]["$length"]["op"],
        "clamp"
    );
    assert_eq!(
        snap.ir["root"]["props"]["style"]["max"]["width"]["$length"]["unit"],
        "ch"
    );

    let _public: Option<FluidMarginEdge> = None;
}
