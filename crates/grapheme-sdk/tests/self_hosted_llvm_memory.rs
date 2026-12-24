use grapheme_sdk::GraphemeEngine;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn compile_llvm_binary(root: &Path, ll_path: &Path, bin_path: &Path) {
    let rt_c = root.join("runtime/grapheme_llvm_rt.c");
    let out = Command::new("clang")
        .args(["-O2", "-Wno-override-module"])
        .arg(ll_path)
        .arg(&rt_c)
        .arg("-o")
        .arg(bin_path)
        .output()
        .expect("invoke clang to build native LLVM binary");
    assert!(
        out.status.success(),
        "clang failed to compile LLVM IR:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn parse_mem_stats(line: &str) -> (i64, i64, i64) {
    let mut allocs = -1;
    let mut bytes = -1;
    let mut frees = -1;
    for part in line.split_whitespace() {
        if let Some(v) = part.strip_prefix("allocs=") {
            allocs = v.parse::<i64>().expect("parse allocs");
        } else if let Some(v) = part.strip_prefix("bytes=") {
            bytes = v.parse::<i64>().expect("parse bytes");
        } else if let Some(v) = part.strip_prefix("frees=") {
            frees = v.parse::<i64>().expect("parse frees");
        }
    }
    (allocs, bytes, frees)
}

#[test]
fn llvm_deterministic_arc_zero_leaks_across_all_types_and_control_flow() {
    std::thread::Builder::new()
        .name("llvm-arc-zero-leak".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let engine = GraphemeEngine::builder().build();
            let llvm_comp = engine
                .compile_file_for_eval(root.join("compiler/llvm.gr"))
                .expect("compiler/llvm.gr compiles");

            let program_src = r#"
struct Doc {
    title: String
    tags: [String]
    meta: Map<String, [String]>
}

on Doc {
    query New(title: String) -> Doc {
        return Doc {
            title: title,
            tags: ["init"],
            meta: Map { "root": ["a", "b"] }
        }
    }

    query AddTag(tag: String) on mut Self {
        self.tags = self.tags.push(tag)
    }

    query Summary() on ref Self -> String {
        return self.title + ":" + self.tags.len().to_string()
    }
}

enum Expr {
    Lit(String),
    Neg(Expr),
    Add { left: Expr, right: Expr }
}

query EvalLen(e: Expr) -> Int {
    match e {
        Expr::Lit(s) => { return s.len() },
        Expr::Neg(inner) => { return EvalLen(e: inner) + 1 },
        Expr::Add { left, right } => {
            return EvalLen(e: left) + EvalLen(e: right)
        }
    }
    return 0
}

query MaybeGreeting(flag: Bool) -> String? {
    let prefix = "hello-" + "world"
    if !flag {
        return None
    }
    return prefix + "!"
}

query PropagateLen(flag: Bool) -> Int? {
    let g = MaybeGreeting(flag: flag)
    let before = "before-" + (if flag then "yes" else "no")
    if g is None {
        return None
    }
    let extra = before + "-" + g
    return extra.len()
}

query EarlyReturnFromLoops(items: [String], table: Map<String, String>) -> String {
    for it in items {
        let local = "seen:" + it
        if it == "stop" {
            return local
        }
    }
    for (k, v) in table {
        let pair_s = k + "=" + v
        if k == "hit" {
            return pair_s
        }
    }
    return "none"
}

query MakeTuple() -> (String, [String], Int) {
    return ("keep", ["drop1", "drop2"], 42)
}

query Main() -> Int {
    // 1. Strings: concat, +=, slice_chars, for-in String, starts_with, contains, match, discards
    let mut s = "alpha,beta,gamma"
    let sliced = s.slice_chars(0, 10)
    s += "!"
    let mut ch_cnt = 0
    for ch in sliced {
        if ch == ',' {
            continue
        }
        ch_cnt += 1
    }
    let has_alpha = sliced.slice_chars(0, 5) == "alpha" && sliced.slice_chars(6, 10) == "beta"
    let _ = "discarded-" + sliced
    let m_score = match sliced.slice_chars(6, 10) {
        "alpha" => 1,
        "beta" => 20,
        _ => 0
    }

    // 2. Nested List<List<String>> & COW isolation
    let mut outer: [[String]] = []
    outer = outer.push(["x", "y"])
    outer = outer.push(["z"])
    let mut alias = outer
    alias = alias.push(["w1", "w2"])
    alias = alias.set(0, ["replaced"])
    let cow_ok = if outer.len() == 2 && alias.len() == 3 then 10 else 0

    // 3. Map<String, [String]> insert, overwrite, remove, COW clone, iteration
    let mut m: Map<String, [String]> = Map { "k1": ["v1", "v2"] }
    m = m.set("k2", ["v3"])
    m = m.set("k1", ["overwritten"])
    let m_alias = m
    m = m.remove("k2")
    let mut map_acc = 0
    for (k, vs) in m_alias {
        map_acc += k.len() + vs.len()
    }

    // 4. Set<String> ops & iteration
    let mut s1: Set<String> = Set ["a", "b", "c"]
    let s2: Set<String> = Set ["b", "c", "d"]
    s1 = s1.insert("e")
    s1 = s1.remove("a")
    let su = s1.union(s2)
    let si = s1.intersect(s2)
    let sd = s1.diff(s2)
    let mut set_acc = su.len() + si.len() + sd.len()
    for item in su {
        if item == "e" {
            continue
        }
        set_acc += item.len()
    }

    // 5. Structs with COW fields, mut/ref methods, rvalue method & field access
    let mut doc = Doc::New(title: "rfc16")
    doc.AddTag(tag: "arc")
    doc.AddTag(tag: "zero-leak")
    let sum_len = doc.Summary().len()
    let rv_len = Doc::New(title: "temp-doc").Summary().len()
    let rv_title_len = Doc::New(title: "rvalue").title.len()

    // 6. Tuples: destructuring with `_` discard & tuple index on rvalue
    let (kept, _, num) = MakeTuple()
    let ti_len = MakeTuple().0.len()

    // 7. Optionals: is None narrowing, ??, and ? propagation (both Some & None)
    let opt1 = MaybeGreeting(flag: true)
    let mut opt_len = 0
    if opt1 is None {
        opt_len = 0
    } else {
        opt_len = opt1.len()
    }
    let coal_none = MaybeGreeting(flag: false) ?? ("fallback-" + "str")
    let p_some = PropagateLen(flag: true) ?? 0
    let p_none = PropagateLen(flag: false) ?? 99

    // 8. Recursive ADT with shared boxed subtrees & reassignment
    let leaf = Expr::Lit("grapheme")
    let shared = Expr::Neg(leaf)
    let mut tree = Expr::Add { left: shared, right: shared }
    let e1 = EvalLen(e: tree)
    tree = Expr::Add { left: tree, right: Expr::Lit("ok") }
    let e2 = EvalLen(e: tree)

    // 9. Early return from loops & break/continue with nested owned locals
    let er1 = EarlyReturnFromLoops(items: ["a", "stop", "b"], table: Map { "hit": "yes" })
    let er2 = EarlyReturnFromLoops(items: ["a", "b"], table: Map { "hit": "yes", "other": "no" })
    let mut brk_acc = 0
    let mut idx = 0
    @max(20)
    while idx < 10 {
        idx += 1
        let tmp = "iter-" + idx.to_string()
        if idx == 3 {
            continue
        }
        if idx == 6 {
            break
        }
        brk_acc += tmp.len()
    }

    return (if has_alpha then 1 else 0)
        + ch_cnt
        + s.len()
        + m_score
        + cow_ok
        + map_acc
        + set_acc
        + sum_len
        + rv_len
        + rv_title_len
        + kept.len()
        + num
        + ti_len
        + opt_len
        + coal_none.len()
        + p_some
        + p_none
        + e1
        + e2
        + er1.len()
        + er2.len()
        + brk_acc
}
"#;

            let tmp_dir = std::env::temp_dir().join(format!(
                "grapheme_llvm_arc_zero_leak_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            // Reference result from Stage 0
            let gr_path = tmp_dir.join("zero_leak.gr");
            std::fs::write(&gr_path, program_src).expect("write zero_leak.gr");
            let stage0_comp = engine
                .compile_file_for_eval(&gr_path)
                .expect("Stage 0 compiles zero_leak.gr");
            let expected = engine
                .eval_statement_op(&stage0_comp, "Main", &json!({}))
                .expect("Stage 0 evaluates Main")
                .as_i64()
                .expect("Main returns Int");

            // Compile with Stage 1 LLVM backend using run_memcheck:Main
            let llvm_out = engine
                .eval_statement_op(
                    &llvm_comp,
                    "CompileSourceToLlvm",
                    &json!({ "source": program_src, "main_mode": "run_memcheck:Main" }),
                )
                .expect("CompileSourceToLlvm succeeds");
            assert!(
                llvm_out["parse_errors"].as_array().unwrap().is_empty(),
                "parse errors: {:#?}",
                llvm_out["parse_errors"]
            );
            assert!(
                llvm_out["type_errors"].as_array().unwrap().is_empty(),
                "type errors: {:#?}",
                llvm_out["type_errors"]
            );
            assert!(
                llvm_out["ownership_errors"].as_array().unwrap().is_empty(),
                "ownership errors: {:#?}",
                llvm_out["ownership_errors"]
            );

            let ir = llvm_out["llvm_ir"].as_str().expect("llvm_ir string");
            assert!(ir.contains("define internal void @gr_arc_drop_Doc("));
            assert!(ir.contains("define internal void @gr_arc_drop_Expr("));
            assert!(ir.contains("call void @gr_rt_print_mem_stats()"));

            let ll_path = tmp_dir.join("zero_leak.ll");
            let bin_path = tmp_dir.join("zero_leak_bin");
            std::fs::write(&ll_path, ir).expect("write zero_leak.ll");
            compile_llvm_binary(&root, &ll_path, &bin_path);

            let run = Command::new(&bin_path).output().expect("run zero_leak_bin");
            assert!(
                run.status.success(),
                "zero_leak_bin failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
                run.status.code(),
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr)
            );

            let stdout = String::from_utf8_lossy(&run.stdout);
            let lines: Vec<&str> = stdout.lines().collect();
            assert_eq!(lines.len(), 2, "expected 2 lines, got:\n{}", stdout);
            assert_eq!(lines[0].trim(), expected.to_string());

            let (allocs, bytes, frees) = parse_mem_stats(lines[1]);
            eprintln!(
                "[RFC-0016 zero-leak] result={} live_allocs={} live_bytes={} total_frees={}",
                expected, allocs, bytes, frees
            );
            assert_eq!(
                allocs, 0,
                "EXPECTED ZERO LIVE ALLOCS, got {} ({})",
                allocs, lines[1]
            );
            assert_eq!(
                bytes, 0,
                "EXPECTED ZERO LIVE BYTES, got {} ({})",
                bytes, lines[1]
            );
            assert!(
                frees >= 50,
                "expected significant deterministic frees, got {} ({})",
                frees,
                lines[1]
            );

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn llvm-arc-zero-leak")
        .join()
        .expect("llvm-arc-zero-leak panicked");
}

#[test]
fn llvm_bounded_memory_stress_50k_iterations() {
    std::thread::Builder::new()
        .name("llvm-arc-stress".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let engine = GraphemeEngine::builder().build();
            let llvm_comp = engine
                .compile_file_for_eval(root.join("compiler/llvm.gr"))
                .expect("compiler/llvm.gr compiles");

            let program_src = r#"
enum Node {
    Leaf(String)
    Pair { left: Node, right: Node }
}

query CountNode(n: Node) -> Int {
    match n {
        Node::Leaf(s) => { return s.len() },
        Node::Pair { left, right } => {
            return CountNode(n: left) + CountNode(n: right)
        }
    }
    return 0
}

query Main() -> Int {
    let mut total = 0
    let mut i = 0
    @max(60000)
    while i < 50000 {
        let s = "item-" + i.to_string()
        let mut xs: [String] = []
        xs = xs.push(s)
        xs = xs.push("tail")
        let mut m: Map<String, Int> = Map {}
        m = m.set(s, xs.len())
        let n = Node::Pair {
            left: Node::Leaf(s),
            right: Node::Leaf("ok")
        }
        total += CountNode(n: n) + (m.get(s) ?? 0)
        i += 1
    }
    return total
}
"#;

            let tmp_dir = std::env::temp_dir().join(format!(
                "grapheme_llvm_arc_stress_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            let llvm_out = engine
                .eval_statement_op(
                    &llvm_comp,
                    "CompileSourceToLlvm",
                    &json!({ "source": program_src, "main_mode": "run_memcheck:Main" }),
                )
                .expect("CompileSourceToLlvm succeeds");
            assert!(llvm_out["parse_errors"].as_array().unwrap().is_empty());
            assert!(llvm_out["type_errors"].as_array().unwrap().is_empty());
            assert!(llvm_out["ownership_errors"].as_array().unwrap().is_empty());

            let ll_path = tmp_dir.join("stress.ll");
            let bin_path = tmp_dir.join("stress_bin");
            std::fs::write(&ll_path, llvm_out["llvm_ir"].as_str().unwrap())
                .expect("write stress.ll");
            compile_llvm_binary(&root, &ll_path, &bin_path);

            let t0 = std::time::Instant::now();
            let run = Command::new(&bin_path).output().expect("run stress_bin");
            let elapsed_ms = t0.elapsed().as_millis();
            assert!(
                run.status.success(),
                "stress_bin failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr)
            );

            let stdout = String::from_utf8_lossy(&run.stdout);
            let lines: Vec<&str> = stdout.lines().collect();
            assert_eq!(lines.len(), 2, "expected 2 lines, got:\n{}", stdout);
            let (allocs, bytes, frees) = parse_mem_stats(lines[1]);
            eprintln!(
                "[RFC-0016 50k stress] result={} elapsed={}ms live_allocs={} live_bytes={} total_frees={}",
                lines[0].trim(),
                elapsed_ms,
                allocs,
                bytes,
                frees
            );
            assert_eq!(allocs, 0, "EXPECTED ZERO LIVE ALLOCS after 50k iterations");
            assert_eq!(bytes, 0, "EXPECTED ZERO LIVE BYTES after 50k iterations");
            assert!(
                frees >= 200_000,
                "expected >= 200,000 deterministic frees, got {}",
                frees
            );

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn llvm-arc-stress")
        .join()
        .expect("llvm-arc-stress panicked");
}
