//! Host fuel stops a runaway eval and leaves the session usable.

use std::time::Duration;

use grapheme_sdk::{FuelBudget, FuelStop, GraphemeEngine, GraphemeSdkError};

const SPIN: &str = r#"
state Counter {
  n: Int = 0
}

mutation Inc on Counter {
  apply { n: $n + 1 }
}

task Spin on Counter {
  call Loop
}

iterator Loop on Counter @loop(merge: "replace") {
  apply { n: $n }
}
"#;

const DIVE: &str = r#"
query Run {
  Dive
}

iterator Dive on Any @recursive(max_depth: 80) {
  call Dive
}
"#;

const LIST: &str = r#"
state Items {
  rows: [String] = ["a", "b", "c", "d", "e", "f", "g", "h"]
}

mutation Touch on Items {
  apply { rows: $rows }
}

view List on Items {
  Column {
    for $item in $rows key $item {
      Text("{$item}")
    }
  }
}
"#;

fn fuel(err: GraphemeSdkError) -> grapheme_sdk::FuelExhausted {
    err.fuel_exhausted()
        .cloned()
        .unwrap_or_else(|| panic!("expected fuel exhaustion, got {err}"))
}

#[test]
fn infinite_loop_stops_with_the_step_budget_and_a_span() {
    let err = GraphemeEngine::builder()
        .with_fuel(FuelBudget::steps(20))
        .build()
        .store_session(SPIN)
        .unwrap()
        .invoke("Spin", None)
        .unwrap_err();
    let exhausted = fuel(err);
    assert_eq!(exhausted.stop, FuelStop::Steps);
    assert_eq!(exhausted.steps, 20);
    assert_eq!(exhausted.max_steps, Some(20));
    assert_eq!(exhausted.timeout, None);
    let span = exhausted.span.expect("iterator span");
    assert_eq!(span.line, 14);
    assert!(span.column >= 1);
    assert!(exhausted.to_string().contains("step budget of 20"));
    assert!(exhausted.to_string().contains(&format!("at {}", span)));
}

#[test]
fn deep_recursion_stops_before_the_call_depth_limit() {
    let err = GraphemeEngine::builder()
        .with_fuel(FuelBudget::steps(20))
        .with_max_call_depth(Some(80))
        .build()
        .execute_source(DIVE)
        .unwrap_err();
    let exhausted = fuel(err);
    assert_eq!(exhausted.stop, FuelStop::Steps);
    assert_eq!(exhausted.steps, 20);
    assert!(exhausted.steps < 80);
    let span = exhausted.span.expect("iterator span");
    assert_eq!(span.line, 6);
}

#[test]
fn zero_deadline_stops_at_the_first_boundary() {
    let err = GraphemeEngine::builder()
        .with_fuel(FuelBudget::timeout(Duration::ZERO))
        .build()
        .store_session(SPIN)
        .unwrap()
        .invoke("Spin", None)
        .unwrap_err();
    let exhausted = fuel(err);
    assert_eq!(exhausted.stop, FuelStop::Deadline);
    assert_eq!(exhausted.steps, 0);
    assert_eq!(exhausted.timeout, Some(Duration::ZERO));
    assert!(exhausted.elapsed.is_some());
}

#[test]
fn session_is_reusable_after_exhaustion() {
    let mut session = GraphemeEngine::builder()
        .with_fuel(FuelBudget::steps(20))
        .build()
        .store_session(SPIN)
        .unwrap();

    let first = fuel(session.invoke("Spin", None).unwrap_err());
    assert_eq!(first.stop, FuelStop::Steps);
    assert_eq!(session.revision("Counter"), Some(0));

    let commit = session.invoke("Inc", None).unwrap();
    assert_eq!(commit.revision, 1);
    assert_eq!(session.snapshot("Counter").unwrap()["n"], 1);

    let second = fuel(session.invoke("Spin", None).unwrap_err());
    assert_eq!(second.stop, FuelStop::Steps);
    assert_eq!(second.steps, 20);
    assert_eq!(session.snapshot("Counter").unwrap()["n"], 1);

    session.set_fuel(FuelBudget::unset());
    assert!(session.fuel().is_unset());
    session.invoke("Inc", None).unwrap();
    assert_eq!(session.snapshot("Counter").unwrap()["n"], 2);
}

#[test]
fn normal_programs_match_with_fuel_unset_and_set() {
    let source = r#"
state Counter {
  n: Int = 0
}
mutation Inc on Counter {
  apply { n: $n + 1 }
}
"#;
    let mut plain = GraphemeEngine::builder()
        .build()
        .store_session(source)
        .unwrap();
    assert!(plain.fuel().is_unset());
    plain.invoke("Inc", None).unwrap();
    let mut budgeted = GraphemeEngine::builder()
        .with_fuel(FuelBudget::steps(1_000).with_timeout(Duration::from_secs(5)))
        .build()
        .store_session(source)
        .unwrap();
    budgeted.invoke("Inc", None).unwrap();
    assert_eq!(
        plain.snapshot("Counter").unwrap(),
        budgeted.snapshot("Counter").unwrap()
    );
}

#[test]
fn view_loop_stops_and_a_later_render_succeeds() {
    let mut session = GraphemeEngine::builder()
        .with_fuel(FuelBudget::steps(3))
        .build()
        .store_session(LIST)
        .unwrap();
    let err = session.render("List").unwrap_err();
    let exhausted = fuel(err);
    assert_eq!(exhausted.stop, FuelStop::Steps);
    assert_eq!(exhausted.steps, 3);
    let span = exhausted.span.expect("for span");
    assert_eq!(span.line, 12);

    session.set_fuel(FuelBudget::unset());
    let snapshot = session.render("List").unwrap();
    assert!(snapshot.tree.len() > 3);
}
