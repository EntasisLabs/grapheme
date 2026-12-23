//! End-to-end runtime and SDK tests for RFC-0008 Slice 2:
//! Typed Collections (`Map<K, V>`, `Set<T>`) and Collection Ops (`Map`, `Set`, `List`).

use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::json;

#[test]
fn store_session_collections_deterministic_json_and_mutations() {
    let src = r#"
state Registry {
  ports: Map<String, Int> = Map { "https": 443, "http": 80 }
  codes: Map<Int, String> = Map { 404: "not_found", 200: "ok" }
  opt_scores: Map<String, Int?> = Map { "alice": 10, "bob": None }
  tags: Set<String> = Set ["zeta", "alpha", "alpha"]
  nums: [Int] = [10, 20, 30]

  derive http_port: Int = $ports.get("http") ?? 8080
  derive missing_port: Int = $ports.get("ftp") ?? 21
  derive has_bob: Bool = $opt_scores.has("bob")
  derive has_charlie: Bool = $opt_scores.has("charlie")
  derive bob_score: Int? = $opt_scores.get("bob")
  derive tag_count: Int = $tags.len()
  derive first_num: Int = $nums.first() ?? -1
  derive last_num: Int = $nums.last() ?? -1
}

mutation AddPort($name: String, $port: Int) on Registry {
  apply {
    ports: $ports.set($name, $port)
  }
}

mutation RemovePort($name: String) on Registry {
  apply {
    ports: $ports.remove($name)
  }
}

mutation AddCode($code: Int, $label: String) on Registry {
  apply {
    codes: $codes.set($code, $label)
  }
}

mutation UpdateTags on Registry {
  apply {
    tags: $tags.insert("mid").union(Set ["beta", "alpha"]).diff(Set ["zeta"])
  }
}

mutation IntersectTags on Registry {
  apply {
    tags: $tags.intersect(Set ["alpha", "beta", "other"])
  }
}

mutation MutateNums on Registry {
  apply {
    nums: $nums.push(40).set(1, 99)
  }
}

view RegistryView on Registry {
  Column {
    Text($codes.get(200) ?? "unknown")
  }
}
"#;

    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .expect("store session with collections compiles");

    // 1. Initial snapshot: deterministic sorted serialization
    let snap = session.snapshot("Registry").unwrap();

    // Map<String, Int> -> JSON object with deterministically sorted keys
    let port_keys: Vec<&String> = snap["ports"].as_object().unwrap().keys().collect();
    assert_eq!(port_keys, vec!["http", "https"]);
    assert_eq!(snap["ports"], json!({ "http": 80, "https": 443 }));

    // Map<Int, String> -> sorted [[k, v], ...] pair array
    assert_eq!(snap["codes"], json!([[200, "ok"], [404, "not_found"]]));

    // Set<String> -> deduplicated, deterministically sorted JSON array
    assert_eq!(snap["tags"], json!(["alpha", "zeta"]));

    // Derives evaluate Map/Set/List methods & Optional distinction
    assert_eq!(snap["http_port"], json!(80));
    assert_eq!(snap["missing_port"], json!(21));
    // `bob` is present with value None, `charlie` is absent
    assert_eq!(snap["has_bob"], json!(true));
    assert_eq!(snap["has_charlie"], json!(false));
    assert_eq!(snap["bob_score"], json!(null));
    assert_eq!(snap["tag_count"], json!(2));
    assert_eq!(snap["first_num"], json!(10));
    assert_eq!(snap["last_num"], json!(30));

    // View evaluates `$codes.get(200) ?? "unknown"`
    let view = session.render("RegistryView").unwrap();
    assert_eq!(
        view.ir["root"]["children"][0]["props"]["content"],
        json!("ok")
    );

    // 2. Mutations update Map<String, Int>, Map<Int, String>, Set<String>, and [Int]
    session
        .invoke("AddPort", Some(json!({ "name": "ssh", "port": 22 })))
        .unwrap();
    session
        .invoke("RemovePort", Some(json!({ "name": "http" })))
        .unwrap();
    session
        .invoke("AddCode", Some(json!({ "code": 201, "label": "created" })))
        .unwrap();
    session.invoke("UpdateTags", None).unwrap();
    session.invoke("MutateNums", None).unwrap();

    let snap = session.snapshot("Registry").unwrap();
    assert_eq!(snap["ports"], json!({ "https": 443, "ssh": 22 }));
    assert_eq!(snap["http_port"], json!(8080));
    assert_eq!(
        snap["codes"],
        json!([[200, "ok"], [201, "created"], [404, "not_found"]])
    );
    assert_eq!(snap["tags"], json!(["alpha", "beta", "mid"]));
    assert_eq!(snap["tag_count"], json!(3));
    assert_eq!(snap["nums"], json!([10, 99, 30, 40]));
    assert_eq!(snap["last_num"], json!(40));

    // 3. Set intersection
    session.invoke("IntersectTags", None).unwrap();
    let snap = session.snapshot("Registry").unwrap();
    assert_eq!(snap["tags"], json!(["alpha", "beta"]));
}

#[test]
fn grapheme_test_runner_executes_map_set_list_ops_end_to_end() {
    let src = r#"
enum TokenKind { Ident, Number, Eof }

query MapStringOps() on Any -> Int {
  let empty: Map<String, Int> = Map {}
  let m = empty.set("z", 3).set("a", 1).set("m", 2).set("a", 10)
  let m2 = m.remove("m")
  let keys = m2.keys()
  let vals = m2.values()
  let first_val = vals.first() ?? 0
  let last_val = vals.last() ?? 0
  if m2.has("a") && !m2.has("m") && keys.len() == 2 && !m2.is_empty() && empty.is_empty() {
    return first_val + last_val + (m2.get("missing") ?? 100)
  }
  return -1
}

query MapIntOps() on Any -> [Int] {
  let empty = Map<Int, String> {}
  let missing = empty.get(99)
  let had = empty.has(99)
  let still_empty = empty.remove(99)
  let m = still_empty.set(30, "thirty").set(10, "ten").set(20, "twenty")
  let m2 = m.remove(20)
  if missing == None && !had && m2.len() == 2 && (m2.get(10) ?? "") == "ten" {
    return m2.keys()
  }
  return []
}

query MapOptionalValueDistinction() on Any -> Bool {
  let m: Map<String, Int?> = Map { "present_none": None, "present_val": 7 }
  let a = m.has("present_none")
  let b = m.get("present_none") == None
  let c = !m.has("absent")
  let d = m.get("absent") == None
  let e = (m.get("present_val") ?? 0) == 7
  return a && b && c && d && e
}

query SetOps() on Any -> [String] {
  let a = Set ["c", "a", "b", "a"]
  let b = Set ["b", "d"]
  let u = a.union(b)
  let i = a.intersect(b)
  let d = u.diff(i)
  let d2 = d.insert("e").remove("c")
  if a.len() == 3 && i.has("b") && !i.has("a") && !d2.is_empty() {
    return d2.to_list()
  }
  return []
}

query ListOps(xs: [Int]) on Any -> Int {
  let neg = xs.get(-1) ?? 100
  let oob = xs.get(99) ?? 200
  let mid = xs.get(1) ?? 0
  let updated = xs.push(40).set(0, 5)
  let first = updated.first() ?? 0
  let last = updated.last() ?? 0
  return neg + oob + mid + first + last + updated.len()
}

query EmptyListOps() on Any -> Bool {
  let xs: [Int] = []
  return xs.is_empty() && xs.len() == 0 && xs.first() == None && xs.last() == None && xs.get(0) == None
}

query EnumKeyedCollections() on Any -> Int {
  let counts: Map<TokenKind, Int> = Map {}
  let c2 = counts.set(TokenKind.Ident, 4).set(TokenKind.Number, 2)
  let seen: Set<TokenKind> = Set [TokenKind.Ident, TokenKind.Eof]
  if seen.has(TokenKind.Ident) && !seen.has(TokenKind.Number) {
    return (c2.get(TokenKind.Ident) ?? 0) + (c2.get(TokenKind.Number) ?? 0)
  }
  return -1
}

test MapStringWorks on MapStringOps {
  let out = run()
  // keys sorted: ["a", "z"], vals: [10, 3], missing fallback: 100 => 113
  assert out == 113
}

test MapIntWorks on MapIntOps {
  let out = run()
  assert out == [10, 30]
}

test MapOptionalDistinctionWorks on MapOptionalValueDistinction {
  let out = run()
  assert out == true
}

test SetWorks on SetOps {
  let out = run()
  // u = {a,b,c,d}, i = {b}, d = {a,c,d}, d2 = {a,d,e}
  assert out == ["a", "d", "e"]
}

test ListWorks on ListOps {
  let out = run(xs: [10, 20, 30])
  // neg(100) + oob(200) + mid(20) + first(5) + last(40) + len(4) = 369
  assert out == 369
}

test EmptyListWorks on EmptyListOps {
  let out = run()
  assert out == true
}

test EnumKeysWork on EnumKeyedCollections {
  let out = run()
  assert out == 6
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(src, &TestRunOptions::all())
        .expect("run_tests_source should succeed");
    assert!(
        report.passed,
        "expected all collection tests to pass, got: {report:#?}"
    );
    assert_eq!(report.tests.as_ref().unwrap().passed_count, 7);
}
