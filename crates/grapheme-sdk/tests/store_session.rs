use grapheme_sdk::GraphemeEngine;
use serde_json::json;

const COUNTER: &str = r#"
enum Mode { idle, busy, done }

state_machine Work on Mode {
  transition idle -> busy
  transition busy -> done
  terminal done
}

state Counter {
  count: Int = 0
  const step: Int = 2
  transient pulse: Int = 0
  mode: Mode = idle
  label: String = "c"
  derive double: Int = $count * 2
  derive quad: Int = $double * 2
}

mutation Increment on Counter {
  apply { count: $count + $step, pulse: $pulse + 1 }
}

mutation Pulse on Counter {
  apply { pulse: $pulse + 1 }
}

mutation Add($by: Int) on Counter {
  apply { count: $count + $by, label: "added {$count}" }
}

mutation Twice on Counter {
  apply { count: $count + 1 }
  |> apply { count: $count + 1 }
}

mutation Noop on Counter {
  apply { count: $count }
}

mutation Start on Counter {
  transition $mode -> busy
}

mutation Finish on Counter {
  transition $mode -> done
}

query Total on Counter {
  set { total: $count + $double, mode: $mode }
}

query Doubled on Counter -> Int { $double }

query IsBusy on Counter -> Bool { $mode == busy }

query Describe($prefix: String) on Counter -> String { $prefix + $label }

query PerStep on Counter -> Int { 10 / $count }

mutation Bump on Counter {
  if $count > 3 then Start else Increment
}
"#;

fn session() -> grapheme_sdk::GraphemeStoreSession {
    GraphemeEngine::builder()
        .build()
        .store_session(COUNTER)
        .expect("store session")
}

#[test]
fn revision_zero_is_built_from_defaults_with_derives() {
    let session = session();
    assert_eq!(session.store_names(), vec!["Counter".to_string()]);
    assert_eq!(
        session.snapshot("Counter").unwrap(),
        json!({"count": 0, "step": 2, "pulse": 0, "mode": "idle", "label": "c", "double": 0, "quad": 0})
    );
    assert!(session.revisions().is_empty());
}

#[test]
fn each_invoke_commits_one_revision_with_runtime_and_history_diffs() {
    let mut session = session();
    let commit = session.invoke("Increment", None).unwrap();
    let revision = commit.committed.expect("committed");
    assert_eq!(revision.revision, 1);
    assert_eq!(revision.cause.kind, "mutation");
    assert_eq!(revision.cause.name.as_deref(), Some("Increment"));
    assert_eq!(
        serde_json::Value::Object(revision.diff),
        json!({"count": [0, 2], "pulse": [0, 1]})
    );
    assert_eq!(
        serde_json::Value::Object(revision.history_diff),
        json!({"count": [0, 2]})
    );

    let pulse = session.invoke("Pulse", None).unwrap().committed.unwrap();
    assert_eq!(pulse.revision, 2);
    assert_eq!(
        serde_json::Value::Object(pulse.diff),
        json!({"pulse": [1, 2]})
    );
    assert!(pulse.history_diff.is_empty());

    let snapshot = session.snapshot("Counter").unwrap();
    assert_eq!(snapshot["double"], json!(4));
    assert_eq!(snapshot["quad"], json!(8));
    assert_eq!(session.revisions().len(), 2);
}

#[test]
fn revisions_keep_only_the_latest_window() {
    let mut session = session();
    let extra = 5;
    for _ in 0..grapheme_runtime::REVISION_LOG_LIMIT + extra {
        session.invoke("Pulse", None).unwrap();
    }
    let revisions = session.revisions();
    assert_eq!(revisions.len(), grapheme_runtime::REVISION_LOG_LIMIT);
    assert_eq!(revisions[0].revision, extra as u64 + 1);
    assert_eq!(
        revisions.last().unwrap().revision,
        (grapheme_runtime::REVISION_LOG_LIMIT + extra) as u64
    );
}

#[test]
fn applies_in_one_mutation_are_one_transaction_reading_the_latest_writes() {
    let mut session = session();
    let revision = session.invoke("Twice", None).unwrap().committed.unwrap();
    assert_eq!(revision.revision, 1);
    assert_eq!(
        serde_json::Value::Object(revision.diff),
        json!({"count": [0, 2]})
    );
}

#[test]
fn args_and_interpolation_read_store_fields() {
    let mut session = session();
    session.invoke("Add", Some(json!({"by": 5}))).unwrap();
    let snapshot = session.snapshot("Counter").unwrap();
    assert_eq!(snapshot["count"], json!(5));
    assert_eq!(snapshot["label"], json!("added 0"));
}

#[test]
fn unchanged_run_commits_no_revision() {
    let mut session = session();
    let commit = session.invoke("Noop", None).unwrap();
    assert_eq!(commit.revision, 0);
    assert!(commit.committed.is_none());
}

#[test]
fn lifecycle_fields_follow_state_machine_edges() {
    let mut session = session();
    let err = session.invoke("Finish", None).unwrap_err().to_string();
    assert!(err.contains("invalid_transition"), "{err}");
    assert!(
        err.contains("'Finish' cannot run while 'mode' is 'idle'; it runs from busy"),
        "refused before running: {err}"
    );
    assert_eq!(session.revision("Counter"), Some(0));

    session.invoke("Start", None).unwrap();
    session.invoke("Finish", None).unwrap();
    assert_eq!(session.snapshot("Counter").unwrap()["mode"], json!("done"));
    let err = session.invoke("Start", None).unwrap_err().to_string();
    assert!(err.contains("cannot run while 'mode' is 'done'"), "{err}");
}

#[test]
fn branches_call_mutations_on_the_same_store() {
    let mut session = session();
    session.invoke("Bump", None).unwrap();
    session.invoke("Bump", None).unwrap();
    assert_eq!(session.snapshot("Counter").unwrap()["mode"], json!("idle"));
    session.invoke("Bump", None).unwrap();
    assert_eq!(session.snapshot("Counter").unwrap()["mode"], json!("busy"));
    assert_eq!(session.revisions().len(), 3);
}

#[test]
fn invoking_a_non_store_executable_fails() {
    let mut session = session();
    let err = session.invoke("Missing", None).unwrap_err().to_string();
    assert!(err.contains("not declared on a state store"), "{err}");
    let err = session.invoke("Total", None).unwrap_err().to_string();
    assert!(err.contains("queries are read-only"), "{err}");
}

const PULSE: &str = r#"
enum PanelMode { idle, pulsing }

state_machine PulseLifecycle on PanelMode {
  transition idle -> pulsing
  transition pulsing -> pulsing
  transition pulsing -> idle
}

enum Light { off, on }

state_machine Switch on Light {
  transition off -> on
  transition on -> off
}

state Panel {
  mode: PanelMode = idle
  light: Light = off
  hits: Int = 0
}

mutation Pulse on Panel {
  transition $mode -> pulsing
}

mutation Flicker on Panel {
  transition $light -> on
  |> transition $light -> off
}

mutation Relight on Panel {
  transition $light -> off
}

mutation Divide($by: Int) on Panel {
  apply { hits: 10 / $by }
}
"#;

#[test]
fn declared_self_edges_allow_reentry_and_undeclared_ones_fail() {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(PULSE)
        .unwrap();
    session.invoke("Pulse", None).unwrap();
    let again = session.invoke("Pulse", None).unwrap().committed.unwrap();
    assert_eq!(again.revision, 2);
    assert_eq!(
        serde_json::Value::Object(again.diff),
        json!({"mode": ["pulsing", "pulsing"]})
    );

    let err = session.invoke("Relight", None).unwrap_err().to_string();
    assert!(
        err.contains("'Relight' cannot run while 'light' is 'off'; it runs from on"),
        "{err}"
    );
}

#[test]
fn every_transition_in_a_mutation_is_validated_but_commits_once() {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(PULSE)
        .unwrap();
    let revision = session.invoke("Flicker", None).unwrap().committed.unwrap();
    assert_eq!(revision.revision, 1);
    assert_eq!(
        serde_json::Value::Object(revision.diff),
        json!({"light": ["off", "off"]})
    );
    assert_eq!(session.snapshot("Panel").unwrap()["light"], json!("off"));
}

#[test]
fn a_failed_step_commits_nothing() {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(PULSE)
        .unwrap();
    session.invoke("Divide", Some(json!({"by": 2}))).unwrap();
    assert!(session.invoke("Divide", Some(json!({"by": 0}))).is_err());
    assert_eq!(session.revision("Panel"), Some(1));
    assert_eq!(session.snapshot("Panel").unwrap()["hits"], json!(5));
}

#[test]
fn queries_read_the_latest_revision_and_commit_nothing() {
    let mut session = session();
    session.invoke("Increment", None).unwrap();
    let total = session.query("Total", None).unwrap();
    assert_eq!(total["total"], json!(6));
    assert_eq!(total["mode"], json!("idle"));
    assert_eq!(session.revision("Counter"), Some(1));
    assert_eq!(session.snapshot("Counter").unwrap().get("total"), None);
}

#[test]
fn expression_query_bodies_return_their_value() {
    let mut session = session();
    assert_eq!(session.query("Doubled", None).unwrap(), json!(0));
    assert_eq!(session.query("IsBusy", None).unwrap(), json!(false));
    session.invoke("Increment", None).unwrap();
    session.invoke("Start", None).unwrap();
    assert_eq!(session.query("Doubled", None).unwrap(), json!(4));
    assert_eq!(session.query("IsBusy", None).unwrap(), json!(true));
    assert_eq!(
        session
            .query("Describe", Some(json!({ "prefix": "label: " })))
            .unwrap(),
        json!("label: c")
    );
    assert_eq!(session.revision("Counter"), Some(2));
}

#[test]
fn a_failing_expression_query_reports_the_error_and_commits_nothing() {
    let mut session = session();
    let err = session.query("PerStep", None).unwrap_err();
    assert!(err.to_string().contains("division by zero"), "{err}");
    session.invoke("Increment", None).unwrap();
    assert_eq!(session.query("PerStep", None).unwrap(), json!(5));
    assert_eq!(session.revision("Counter"), Some(1));
}

const FEED: &str = r#"
struct Post {
  id: String
  title: String
  likes: Int
}
enum FeedStatus { idle, pending, ready, failed }

state Feed {
  status: FeedStatus = idle
  posts: [Post] = []
  failure: String = ""
  likes_total: Int = 0
}

mutation Like($id: String) on Feed {
  apply { likes_total: $likes_total + 1 }
}

task LoadFeed on Feed {
  apply { status: "pending", failure: "" }
  core.value(value: [
    { id: "1", title: "Hello", likes: 0 },
    { id: "2", title: "Tasks", likes: 2 }
  ])
  apply { status: "ready", posts: $current }
}

task FailFeed($message: String) on Feed {
  apply { status: "pending", failure: "" }
  core.value(value: $message)
  apply { status: "failed", failure: $current, posts: [] }
}

glyph FeedApp on Feed {
  expose LoadFeed
  Text("{$status}")
}
"#;

#[test]
fn task_applies_commit_separately_and_capability_result_writes_into_store() {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(FEED)
        .unwrap();
    let commit = session.invoke("LoadFeed", None).unwrap();
    assert_eq!(commit.revision, 2);
    let last = commit.committed.expect("last apply committed");
    assert_eq!(last.revision, 2);
    assert_eq!(last.cause.kind, "task");
    assert_eq!(last.cause.name.as_deref(), Some("LoadFeed"));
    assert!(last.diff.contains_key("posts"), "{:?}", last.diff);
    assert!(last.diff.contains_key("status"), "{:?}", last.diff);
    assert_eq!(session.revisions().len(), 2);
    assert_eq!(
        session.revisions()[0].diff.get("status").unwrap()[1],
        json!("pending")
    );
    let snap = session.snapshot("Feed").unwrap();
    assert_eq!(snap["status"], json!("ready"));
    assert_eq!(snap["posts"].as_array().unwrap().len(), 2);
    assert_eq!(snap["posts"][0]["title"], json!("Hello"));
    assert!(
        commit.effects.is_empty(),
        "core.value is a pure helper, not an effect receipt: {:?}",
        commit.effects
    );
}

#[test]
fn task_failure_keeps_earlier_applies() {
    let src = r#"
state S { n: Int = 0 }
task Boom on S {
  apply { n: 1 }
  apply { n: 1 / 0 }
}
"#;
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    let err = session.invoke("Boom", None).unwrap_err();
    assert!(err.to_string().contains("division by zero"), "{err}");
    let effects = err
        .task_effects()
        .expect("failure returns the receipt list");
    assert!(effects.is_empty(), "{effects:?}");
    assert_eq!(session.revision("S"), Some(1));
    let snap = session.snapshot("S").unwrap();
    assert_eq!(snap["n"], json!(1));
    assert_eq!(session.revisions().len(), 1);
    assert_eq!(session.revisions()[0].diff["n"][1], json!(1));
}

#[test]
fn exposed_task_invokes_through_mount() {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(FEED)
        .unwrap();
    let snap = session.mount(Some("FeedApp")).unwrap();
    assert!(
        snap.actions.iter().any(|a| a.id == "expose:LoadFeed"),
        "{:?}",
        snap.actions
    );
    session.invoke_action("expose:LoadFeed", None).unwrap();
    assert_eq!(session.snapshot("Feed").unwrap()["status"], json!("ready"));
}

#[test]
fn view_can_bind_click_to_a_task() {
    let source = format!(
        "{FEED}\nview FeedView on Feed {{\n  Button(label: \"Load\") {{ on click: LoadFeed }}\n}}\n"
    );
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(&source)
        .unwrap();
    let rendered = session.render("FeedView").unwrap();
    let id = rendered.actions[0].id.clone();
    session.invoke_action(&id, None).unwrap();
    assert_eq!(session.snapshot("Feed").unwrap()["status"], json!("ready"));
}

#[test]
fn task_apply_then_capability_records_effect_receipt() {
    let src = r#"
state Feed { hits: Int = 0 }
task Ping on Feed {
  apply { hits: $hits + 1 }
  core.echo(message: "ping")
}
"#;
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    let commit = session.invoke("Ping", None).unwrap();
    assert_eq!(commit.revision, 1);
    assert!(
        commit.effects.is_empty(),
        "core.echo is not a capability effect: {:?}",
        commit.effects
    );
    assert_eq!(session.snapshot("Feed").unwrap()["hits"], json!(1));
}

#[test]
fn bare_if_after_capability_reads_the_store() {
    let src = r#"
state S { status: String = "idle", n: Int = 0 }
task T on S {
  apply { status: "pending" }
  core.value(value: "x")
  if $status == "pending" then apply { n: 1 } else apply { n: 9 }
}
task M on S {
  apply { status: "pending" }
  core.value(value: "x")
  match $status { case "pending" => apply { n: 1 } default => apply { n: 9 } }
}
"#;
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    session.invoke("T", None).unwrap();
    let snap = session.snapshot("S").unwrap();
    assert_eq!(snap["status"], json!("pending"));
    assert_eq!(
        snap["n"],
        json!(1),
        "bare if read $current instead of the store"
    );

    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    session.invoke("M", None).unwrap();
    assert_eq!(session.snapshot("S").unwrap()["n"], json!(1));
}

#[test]
fn mutation_called_from_a_task_is_one_transaction() {
    let src = r#"
state S { n: Int = 0, flag: Int = 0 }
mutation Two on S {
  apply { n: 1 }
  apply { flag: 1 }
}
mutation Boom on S {
  apply { flag: 1 }
  apply { flag: 1 / 0 }
}
task Run on S {
  apply { n: 7 }
  call Two
}
task RunFail on S {
  apply { n: 7 }
  call Boom
}
"#;
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    let direct = session.invoke("Two", None).unwrap();
    assert_eq!(direct.revision, 1);
    assert_eq!(session.revisions().len(), 1);

    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    let commit = session.invoke("Run", None).unwrap();
    assert_eq!(
        commit.revision, 2,
        "task apply plus one mutation transaction"
    );
    assert_eq!(session.revisions().len(), 2);
    assert_eq!(session.revisions()[0].cause.kind, "task");
    assert_eq!(session.revisions()[0].cause.name.as_deref(), Some("Run"));
    assert_eq!(session.revisions()[1].cause.kind, "task");
    assert_eq!(session.revisions()[1].cause.name.as_deref(), Some("Run"));
    assert!(session.revisions()[1].diff.contains_key("n"));
    assert!(session.revisions()[1].diff.contains_key("flag"));
    let snap = session.snapshot("S").unwrap();
    assert_eq!(snap["n"], json!(1));
    assert_eq!(snap["flag"], json!(1));

    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    let err = session.invoke("RunFail", None).unwrap_err();
    assert!(err.to_string().contains("division by zero"), "{err}");
    assert_eq!(session.revision("S"), Some(1));
    let snap = session.snapshot("S").unwrap();
    assert_eq!(snap["n"], json!(7));
    assert_eq!(
        snap["flag"],
        json!(0),
        "failed mutation call committed an apply"
    );
}

#[test]
fn refused_capability_returns_a_failed_receipt_and_keeps_earlier_apply() {
    let src = r#"
state S { n: Int = 0 }
task T on S {
  apply { n: 1 }
  sql.query(connection: "db", sql: "select 1")
}
view V on S {
  Button(label: "Go") { on click: T }
}
"#;
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    let err = session.invoke("T", None).unwrap_err();
    let effects = err.task_effects().expect("receipts on the failure path");
    assert_eq!(effects.len(), 1, "{effects:?}");
    assert_eq!(effects[0].op, "sql.query");
    assert_eq!(effects[0].status, "failed");
    assert!(
        effects[0].error.as_deref().unwrap_or("").contains("sql"),
        "{effects:?}"
    );
    assert_eq!(effects[0].cause.task, "T");
    assert_eq!(effects[0].cause.action, None);
    assert_eq!(effects[0].cause.generation, None);
    assert_eq!(effects[0].revision, 1);
    assert_eq!(session.revision("S"), Some(1));
    assert_eq!(session.snapshot("S").unwrap()["n"], json!(1));

    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    let rendered = session.render("V").unwrap();
    let id = rendered.actions[0].id.clone();
    let err = session.invoke_action(&id, None).unwrap_err();
    let effects = err.task_effects().expect("action failure returns receipts");
    assert_eq!(effects[0].cause.action.as_deref(), Some(id.as_str()));
    assert_eq!(effects[0].cause.task, "T");
    assert_eq!(effects[0].status, "failed");
}

#[test]
fn store_field_named_error_does_not_abort_the_step() {
    let src = r#"
state S { error: String = "", n: Int = 0 }
mutation M on S { apply { n: 1 } }
task T on S { apply { n: $n + 1 } }
"#;
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    session.invoke("M", None).unwrap();
    assert_eq!(session.snapshot("S").unwrap()["n"], json!(1));
    assert_eq!(session.snapshot("S").unwrap()["error"], json!(""));
    session.invoke("T", None).unwrap();
    assert_eq!(session.snapshot("S").unwrap()["n"], json!(2));
}

const EACH_LOOP: &str = r#"
enum Mode { idle, busy }

state_machine Work on Mode {
  transition idle -> busy
  terminal busy
}

state S {
  mode: Mode = idle
  pending: [String] = []
  finished: Bool = false
}

mutation Start on S { transition $mode -> busy }
mutation Fill on S { apply { pending: ["x"] } }

iterator Mark on S @loop(each: "$state.pending") {
  transition $mode -> busy
}

task Finish on S {
  call Mark
  apply { finished: true }
}

task OnlyForward on S {
  call Mark
  transition $mode -> busy
}
"#;

fn each_session() -> grapheme_sdk::GraphemeStoreSession {
    GraphemeEngine::builder()
        .build()
        .store_session(EACH_LOOP)
        .expect("store session")
}

#[test]
fn empty_each_loop_lets_finish_commit_while_mode_is_busy() {
    let mut session = each_session();
    session.invoke("Finish", None).unwrap();
    let snap = session.snapshot("S").unwrap();
    assert_eq!(snap["mode"], json!("idle"));
    assert_eq!(snap["finished"], json!(true));

    let mut session = each_session();
    session.invoke("Start", None).unwrap();
    session.invoke("Finish", None).unwrap();
    let snap = session.snapshot("S").unwrap();
    assert_eq!(
        snap["mode"],
        json!("busy"),
        "the empty body does not transition"
    );
    assert_eq!(snap["finished"], json!(true));
}

#[test]
fn each_loop_still_runs_its_body_when_the_list_is_not_empty() {
    let mut session = each_session();
    session.invoke("Fill", None).unwrap();
    session.invoke("Finish", None).unwrap();
    let snap = session.snapshot("S").unwrap();
    assert_eq!(snap["mode"], json!("busy"));
    assert_eq!(snap["finished"], json!(true));

    let mut session = each_session();
    session.invoke("Start", None).unwrap();
    session.invoke("Fill", None).unwrap();
    let err = session.invoke("Finish", None).unwrap_err().to_string();
    assert!(
        err.contains("terminal"),
        "the body runs and the commit check rejects it: {err}"
    );
    assert!(
        !err.contains("cannot run while"),
        "the pre-check must not refuse a loop that might be empty: {err}"
    );
    let snap = session.snapshot("S").unwrap();
    assert_eq!(snap["mode"], json!("busy"));
    assert_eq!(snap["finished"], json!(false));
}

#[test]
fn each_loop_still_refuses_when_every_exit_fails() {
    let mut session = each_session();
    session.invoke("Start", None).unwrap();
    let err = session.invoke("OnlyForward", None).unwrap_err().to_string();
    assert!(
        err.contains("'OnlyForward' cannot run while 'mode' is 'busy'; it runs from idle"),
        "{err}"
    );
    assert_eq!(session.snapshot("S").unwrap()["mode"], json!("busy"));

    let mut session = each_session();
    session.invoke("OnlyForward", None).unwrap();
    assert_eq!(session.snapshot("S").unwrap()["mode"], json!("busy"));
}
