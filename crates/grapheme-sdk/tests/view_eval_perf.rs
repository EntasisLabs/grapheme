//! View evaluation cost and a byte-level snapshot of nested `for` scopes.
//!
//! The ignored bench builds a Feed-shaped tree (header, TextField, and rows of
//! `Row { Text, Button }`) and prints release timings. Run:
//!
//! ```text
//! cargo test -p grapheme-sdk --test view_eval_perf --release -- --ignored --nocapture
//! ```

use std::time::Instant;

use grapheme_sdk::GraphemeEngine;
use serde_json::{Value as JsonValue, json};

const NESTED: &str = r#"
struct Comment { id: String body: String }
struct Post { id: String title: String name: String likes: Int comments: [Comment] }
struct Group { name: String posts: [Post] }

state Feed {
  name: String = "store-name"
  banner: String = "Hello"
  show_likes: Bool = true
  likes_total: Int = 0
  groups: [Group] = [
    {
      name: "group-a",
      posts: [
        {
          id: "p1",
          title: "First",
          name: "post-name",
          likes: 2,
          comments: [{ id: "c1", body: "Nice" }, { id: "c2", body: "Also" }]
        }
      ]
    },
    {
      name: "group-b",
      posts: [
        {
          id: "p2",
          title: "Second",
          name: "other-post",
          likes: 0,
          comments: []
        }
      ]
    }
  ]
}

mutation Like($id: String, $group: String) on Feed {
  apply { likes_total: $likes_total + 1 }
}

mutation Search($value: String) on Feed {
  apply { banner: $value }
}

view FeedView on Feed {
  Column(gap: 8) {
    header: Text("{$banner} ({$name}) {$groups.count}")
    search: TextField(value: $banner, placeholder: "Search", label: "Search") {
      on change: Search
    }
    for $group, $group_index in $groups key $group.name {
      Text("{$group_index}:{$group.name}:{$group.posts.count}")
      for $post, $index in $group.posts key $post.id {
        Row(gap: 4) {
          Text("{$group.name}/{$post.title}/{$post.name}/{$name}/{$index}")
          if $show_likes {
            like: Button(label: "Like") { on click: Like(id: $post.id, group: $group.name) }
          } else {
            Text("hidden")
          }
          if $post.likes > 0 {
            Text("{$post.likes} likes")
          }
          for $comment in $post.comments key $comment.id {
            Text("{$index}:{$comment.body}")
          }
        }
      }
    }
  }
}

glyph FeedApp on Feed {
  expose Like, Search
  FeedView
}
"#;

fn texts(node: &JsonValue) -> Vec<String> {
    let mut out = Vec::new();
    if node.get("$prim").and_then(JsonValue::as_str) == Some("Text")
        && let Some(content) = node.pointer("/props/content").and_then(JsonValue::as_str)
    {
        out.push(content.to_string());
    }
    if let Some(children) = node.get("children").and_then(JsonValue::as_array) {
        for child in children {
            out.extend(texts(child));
        }
    }
    out
}

fn count_nodes(node: &JsonValue) -> usize {
    let mut n = 1;
    if let Some(children) = node.get("children").and_then(JsonValue::as_array) {
        for child in children {
            n += count_nodes(child);
        }
    }
    n
}

#[test]
fn nested_for_scopes_do_not_shadow_store_fields_and_keep_action_ids() {
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(NESTED)
        .unwrap();
    let snap = session.mount(Some("FeedApp")).unwrap();
    let encoded = serde_json::to_string_pretty(&snap).unwrap();
    let expected = include_str!("golden/nested-for-app-snapshot.json");
    assert_eq!(
        encoded,
        expected.trim_end_matches('\n'),
        "snapshot JSON or action ids changed"
    );
    assert_eq!(snap.ir, snap.ir_json());

    let found = texts(&snap.ir["root"]);
    assert_eq!(
        found,
        vec![
            "Hello (store-name) 2".to_string(),
            "0:group-a:1".to_string(),
            "group-a/First/post-name/store-name/0".to_string(),
            "2 likes".to_string(),
            "0:Nice".to_string(),
            "0:Also".to_string(),
            "1:group-b:1".to_string(),
            "group-b/Second/other-post/store-name/0".to_string(),
        ],
        "store field `name` must not be replaced by a post or group field named name\n{encoded}"
    );

    let likes: Vec<_> = snap
        .actions
        .iter()
        .filter(|action| action.target == "Like" && action.event == "click")
        .map(|action| {
            (
                action.id.clone(),
                action.bound_args.get("id").cloned(),
                action.bound_args.get("group").cloned(),
            )
        })
        .collect();
    assert_eq!(likes.len(), 2, "{likes:?}");
    assert_eq!(likes[0].1, Some(json!("p1")));
    assert_eq!(likes[0].2, Some(json!("group-a")));
    assert_eq!(likes[1].1, Some(json!("p2")));
    assert_eq!(likes[1].2, Some(json!("group-b")));
    assert!(
        likes[0].0.contains("group-a") && likes[0].0.contains("/p1/"),
        "{}",
        likes[0].0
    );
    assert!(
        likes[1].0.contains("group-b") && likes[1].0.contains("/p2/"),
        "{}",
        likes[1].0
    );
    assert!(
        likes.iter().all(|(id, _, _)| id.ends_with("#click@1")),
        "{likes:?}"
    );

    let search = snap
        .actions
        .iter()
        .find(|action| action.target == "Search")
        .expect("search action");
    assert_eq!(search.event, "change");
    assert_eq!(search.payload_params, vec!["value".to_string()]);
    assert!(
        snap.actions.iter().any(|action| action.id == "expose:Like"),
        "{:?}",
        snap.actions
    );

    let like_ids: Vec<_> = likes.into_iter().map(|(id, _, _)| id).collect();
    session.invoke_action(&like_ids[0], None).unwrap();
    let after = session.app_snapshot().unwrap();
    assert_eq!(after.revision, snap.revision + 1);
    assert_eq!(
        after.ir["root"]["children"][0]["props"]["content"],
        "Hello (store-name) 2"
    );
    // The header reads banner, name and group count, not likes_total.
    // likes_total is asserted on the store; action ids must stay put.
    assert_eq!(session.snapshot("Feed").unwrap()["likes_total"], json!(1));
    let after_ids: Vec<_> = after
        .actions
        .iter()
        .filter(|action| action.target == "Like" && action.event == "click")
        .map(|action| action.id.clone())
        .collect();
    assert_eq!(after_ids, like_ids, "click changed for-row action ids");
}

#[test]
fn invoke_action_rejects_a_binding_removed_by_its_own_commit() {
    let src = r#"
state S { show: Bool = true }
mutation Hide on S { apply { show: false } }
view V on S {
  Column {
    if $show {
      Button(label: "Go") { on click: Hide }
    }
  }
}
glyph App on S {
  expose Hide
  V
}
"#;
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(src)
        .unwrap();
    let snap = session.mount(Some("App")).unwrap();
    let id = snap
        .actions
        .iter()
        .find(|action| action.target == "Hide" && action.event == "click")
        .expect("hide action")
        .id
        .clone();
    session.invoke_action(&id, None).unwrap();
    // No app_snapshot between the two invokes. The commit changed the store,
    // so the pre-invoke refresh must drop the button and reject the old id.
    let err = session.invoke_action(&id, None).unwrap_err().to_string();
    assert!(err.contains("stale_action"), "{err}");
    let after = session.app_snapshot().unwrap();
    assert!(
        after.actions.iter().all(|action| action.event != "click"),
        "{:?}",
        after.actions
    );
}

fn feed_source(rows: usize) -> String {
    let mut posts = String::new();
    for i in 0..rows {
        if i > 0 {
            posts.push(',');
        }
        posts.push_str(&format!(r#"{{id:"p{i}",title:"Post {i}",likes:{i}}}"#));
    }
    format!(
        r#"
struct Post {{ id: String title: String likes: Int }}
enum FeedStatus {{ idle, pending, ready, failed }}
state Feed {{
  status: FeedStatus = ready
  posts: [Post] = [{posts}]
  failure: String = ""
  likes_total: Int = 0
  query: String = ""
}}
mutation Like($id: String) on Feed {{
  apply {{ likes_total: $likes_total + 1 }}
}}
mutation Search($value: String) on Feed {{
  apply {{ query: $value }}
}}
mutation LoadFeed on Feed {{
  apply {{ status: "ready" }}
}}
view FeedView on Feed {{
  Column(gap: 8) {{
    header: Text("Feed ({{$likes_total}} likes)")
    search: TextField(value: $query, placeholder: "Search posts", label: "Search") {{
      on change: Search
    }}
    if $status == "idle" {{
      Button(label: "Load feed") {{ on click: LoadFeed }}
    }}
    if $status == "pending" {{
      Text("Loading…")
    }}
    if $status == "failed" {{
      Text($failure)
    }}
    if $status == "ready" {{
      for $post in $posts key $post.id {{
        Row(gap: 4) {{
          Text($post.title)
          like: Button(label: "Like") {{ on click: Like(id: $post.id) }}
        }}
      }}
    }}
  }}
}}
glyph FeedApp on Feed {{
  expose LoadFeed, Like, Search
  FeedView
}}
"#
    )
}

fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[samples.len() / 2]
}

fn time_feed(rows: usize) -> (f64, f64, f64, usize) {
    let source = feed_source(rows);
    let mut session = GraphemeEngine::builder()
        .build()
        .store_session(&source)
        .unwrap_or_else(|err| panic!("compile {rows} rows: {err}"));
    let mounted = session.mount(Some("FeedApp")).unwrap();
    let nodes = count_nodes(&mounted.ir["root"]);
    // Warm the allocator and the mounted snapshot stamp.
    std::hint::black_box(session.app_snapshot().unwrap());

    let mut snapshots = Vec::new();
    for _ in 0..5 {
        let start = Instant::now();
        let snap = session.app_snapshot().unwrap();
        let elapsed = start.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(count_nodes(&snap.ir["root"]), nodes);
        std::hint::black_box(snap);
        snapshots.push(elapsed);
    }

    let mut clicks = Vec::new();
    let mut invokes = Vec::new();
    for _ in 0..5 {
        let snap = session.app_snapshot().unwrap();
        let id = snap
            .actions
            .iter()
            .find(|action| action.target == "Like" && action.event == "click")
            .expect("like action")
            .id
            .clone();
        let start = Instant::now();
        session.invoke_action(&id, None).unwrap();
        let invoke_ms = start.elapsed().as_secs_f64() * 1_000.0;
        let after = session.app_snapshot().unwrap();
        let elapsed = start.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(count_nodes(&after.ir["root"]), nodes);
        std::hint::black_box(after);
        invokes.push(invoke_ms);
        clicks.push(elapsed);
    }

    (median(snapshots), median(clicks), median(invokes), nodes)
}

#[test]
#[ignore = "release bench: cargo test -p grapheme-sdk --test view_eval_perf --release -- --ignored --nocapture"]
fn bench_feed_rows() {
    let mut samples = Vec::new();
    for rows in [100, 500, 1_000] {
        let (snapshot_ms, click_ms, invoke_ms, nodes) = time_feed(rows);
        eprintln!(
            "feed rows={rows} nodes={nodes} snapshot_ms={snapshot_ms:.3} click_ms={click_ms:.3} invoke_ms={invoke_ms:.3}"
        );
        samples.push((rows, snapshot_ms, click_ms));
    }
    if cfg!(debug_assertions) {
        return;
    }
    for (rows, snapshot_ms, _) in samples {
        if rows == 100 {
            assert!(
                snapshot_ms < 2.0,
                "100 rows snapshot took {snapshot_ms:.3} ms (target < 2 ms)"
            );
        }
        if rows == 1_000 {
            assert!(
                snapshot_ms < 10.0,
                "1000 rows snapshot took {snapshot_ms:.3} ms (target < 10 ms)"
            );
        }
    }
}
