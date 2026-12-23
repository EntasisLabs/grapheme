//! End-to-end runtime and SDK tests for RFC-0008 Slice 1: `None`, `T?`, `??`, `is None`, `match None`.

use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::json;

#[test]
fn store_session_none_json_roundtrip_and_coalesce_evaluation() {
    let src = r#"
state Profile {
  bio: String? = None
  count: Int? = 0
  flag: Bool? = false
  empty_text: String? = ""
  label: String = ""
  num_out: Int = 99
  flag_out: Bool = true
  text_out: String = "fallback"
  derive display_bio: String = $bio ?? "Anonymous"
}

mutation SetBio($next: String?) on Profile {
  apply { bio: $next }
}

mutation CoalesceAll on Profile {
  apply {
    label: $bio ?? "No bio",
    num_out: $count ?? 42,
    flag_out: $flag ?? true,
    text_out: $empty_text ?? "non-empty"
  }
}

mutation ShortCircuitCheck on Profile {
  apply {
    num_out: $count ?? (1 / 0)
  }
}

view ProfileView on Profile {
  Column {
    Text($bio ?? "No bio")
  }
}
"#;

    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .expect("store session compiles");

    // Initial snapshot maps None -> JSON null, derive evaluates ??
    let snap = session.snapshot("Profile").unwrap();
    assert_eq!(snap["bio"], json!(null));
    assert_eq!(snap["display_bio"], json!("Anonymous"));

    // View renders fallback text when bio is None
    let view = session.render("ProfileView").unwrap();
    assert_eq!(
        view.ir["root"]["children"][0]["props"]["content"],
        json!("No bio")
    );

    // Coalesce preserves falsy values: 0, false, "" do NOT trigger fallback; None DOES
    session.invoke("CoalesceAll", None).unwrap();
    let snap = session.snapshot("Profile").unwrap();
    assert_eq!(snap["label"], json!("No bio"));
    assert_eq!(snap["num_out"], json!(0));
    assert_eq!(snap["flag_out"], json!(false));
    assert_eq!(snap["text_out"], json!(""));

    // Short-circuit: $count is 0 (not None), so `1 / 0` on RHS is never evaluated
    session.invoke("ShortCircuitCheck", None).unwrap();
    let snap = session.snapshot("Profile").unwrap();
    assert_eq!(snap["num_out"], json!(0));

    // Updating bio to a String updates derive and rendered view
    session
        .invoke("SetBio", Some(json!({ "next": "Compiler engineer" })))
        .unwrap();
    let snap = session.snapshot("Profile").unwrap();
    assert_eq!(snap["bio"], json!("Compiler engineer"));
    assert_eq!(snap["display_bio"], json!("Compiler engineer"));
    let view = session.render("ProfileView").unwrap();
    assert_eq!(
        view.ir["root"]["children"][0]["props"]["content"],
        json!("Compiler engineer")
    );

    // Setting bio back to null/None round-trips back to None
    session
        .invoke("SetBio", Some(json!({ "next": null })))
        .unwrap();
    let snap = session.snapshot("Profile").unwrap();
    assert_eq!(snap["bio"], json!(null));
    assert_eq!(snap["display_bio"], json!("Anonymous"));
}

#[test]
fn grapheme_test_runner_executes_none_coalesce_is_none_and_match() {
    let src = r#"
error DbError { detail: String }

struct User {
  name: String
  bio?: String
}

query FindUser(id: Int) on Any throws DbError -> User? {
  if id < 0 {
    fail DbError { detail: "negative", message: "negative id" }
  }
  if id == 0 {
    return None
  }
  return User { name: "Ada", bio: None }
}

query Greet(id: Int) on Any throws DbError -> String {
  let guest = User { name: "Guest" }
  let user = FindUser(id: id)? ?? guest
  return user.bio ?? user.name
}

query NarrowEarly(x: Int?) on Any -> Int {
  if x is None {
    return -1
  }
  return x + 10
}

query MatchOptional(x: String?) on Any -> String {
  return match x {
    None => "missing",
    _ => x,
  }
}

test GreetWorks on Greet {
  let a = run(id: 1)
  assert a == "Ada"
  let b = run(id: 0)
  assert b == "Guest"
  assert throws DbError run(id: -1)
}

test NarrowWorks on NarrowEarly {
  let a = run(x: None)
  assert a == -1
  let b = run(x: 5)
  assert b == 15
}

test MatchWorks on MatchOptional {
  let a = run(x: None)
  assert a == "missing"
  let b = run(x: "present")
  assert b == "present"
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(src, &TestRunOptions::all())
        .expect("run_tests_source should succeed");
    assert!(
        report.passed,
        "expected all tests to pass, got: {report:#?}"
    );
    assert_eq!(report.tests.as_ref().unwrap().passed_count, 3);
}

#[test]
fn sql_query_params_example_compiles_and_binds_none_as_sql_null() {
    let example_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/sql-query-params.gr");
    let source = std::fs::read_to_string(&example_path).expect("read sql-query-params.gr");

    let engine = GraphemeEngine::builder()
        .with_policy_guard(grapheme_runtime::PolicyGuard {
            allowed_sql_connections: vec!["sqlite::memory:".to_string()],
            ..grapheme_runtime::PolicyGuard::default()
        })
        .build();
    let result = engine
        .execute_source(&source)
        .expect("sql-query-params.gr executes cleanly");
    let rows = result
        .final_state
        .get("current")
        .and_then(|v| v.get("rows"))
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected rows array in {:?}", result.final_state));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(7));
    assert_eq!(rows[0]["label"], json!("alpha"));
    assert_eq!(rows[0]["empty"], json!(null));
}
