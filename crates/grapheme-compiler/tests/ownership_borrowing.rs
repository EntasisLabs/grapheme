//! RFC-0009 Ownership, Borrowing, Scoped Zero-Copy Views, and MIR Verification Conformance Tests.

use grapheme_artifact::CapabilityPolicy;
use grapheme_artifact::mir::{
    MirBlock, MirFunction, MirFunctionKind, MirInst, MirOwnershipMode, MirParam, MirProgram,
    MirTerminator,
};
use grapheme_compiler::{compile, verifier::verify_mir};

fn expect_err(source: &str, code: &str) {
    let err =
        compile(source).expect_err(&format!("expected compilation failure containing {code}"));
    let msg = err.to_string();
    assert!(
        msg.contains(code),
        "expected error containing '{code}', got: {msg}"
    );
}

#[test]
fn cow_copy_by_default_and_explicit_move_state_machine() {
    // COW default copy keeps original usable.
    let ok_copy = r#"
query CopyOk(a: String) -> String {
  let b = a
  return a + b
}
"#;
    compile(ok_copy).expect("COW default copy should succeed");

    // Explicit move invalidates original binding (`use_after_move`).
    let bad_uam = r#"
query BadMove(a: String) -> String {
  let b = move a
  return a + b
}
"#;
    expect_err(bad_uam, "error[use_after_move]");

    // Conditional move joins to MaybeMoved -> use after branch is rejected.
    let bad_maybe_moved = r#"
query BadBranchMove(a: String, flag: Bool) -> String {
  if flag {
    let b = move a
  }
  return a
}
"#;
    expect_err(bad_maybe_moved, "error[use_after_move]");

    // Reassigning a moved `let mut` binding transitions it back to Owned!
    let ok_reinit = r#"
query ReinitMut(flag: Bool) -> String {
  let mut a = "first"
  if flag {
    let b = move a
  }
  a = "second"
  return a
}
"#;
    compile(ok_reinit).expect("reassigning moved let mut should restore Owned");
}

#[test]
fn move_in_while_loop_detected_unless_reinitialized() {
    let bad_loop = r#"
query MoveInLoop(n: Int) -> Int {
  let mut i = 0
  let s = "hello"
  while i < n {
    let taken = move s
    i = i + 1
  }
  return i
}
"#;
    expect_err(bad_loop, "error[move_in_loop]");

    let ok_loop_reinit = r#"
query MoveAndReinitInLoop(n: Int) -> String {
  let mut i = 0
  let mut s = "start"
  while i < n {
    let taken = move s
    s = taken + "!"
    i = i + 1
  }
  return s
}
"#;
    compile(ok_loop_reinit).expect("move followed by definite re-init in loop should succeed");
}

#[test]
fn mutability_and_law_of_exclusivity_with_disjoint_fields() {
    let bad_immut = r#"
query ImmutAssign() -> Int {
  let x = 1
  x = 2
  return x
}
"#;
    expect_err(bad_immut, "error[immutable_assign]");

    let bad_missing_mut_arg = r#"
query Inc(mut x: Int) -> Int {
  x = x + 1
  return x
}

query Caller() -> Int {
  let mut v = 1
  return Inc(x: v)
}
"#;
    expect_err(bad_missing_mut_arg, "error[missing_mut_arg]");

    let bad_alias_mut_mut = r#"
query Swap(mut a: Int, mut b: Int) -> Int {
  let tmp = a
  a = b
  b = tmp
  return a
}

query BadAlias() -> Int {
  let mut x = 1
  return Swap(a: mut x, b: mut x)
}
"#;
    expect_err(bad_alias_mut_mut, "error[aliasing_mut]");

    let bad_alias_mut_read = r#"
query AddTo(mut target: Int, delta: Int) -> Int {
  target = target + delta
  return target
}

query BadMutReadAlias() -> Int {
  let mut x = 5
  return AddTo(target: mut x, delta: x)
}
"#;
    expect_err(bad_alias_mut_read, "error[aliasing_mut]");

    // Disjoint struct fields CAN be mutably borrowed simultaneously!
    let ok_disjoint = r#"
struct Pair {
  left: Int
  right: Int
}

query Swap(mut a: Int, mut b: Int) -> Int {
  let tmp = a
  a = b
  b = tmp
  return a
}

query DisjointOk() -> Int {
  let mut pair = Pair { left: 10, right: 20 }
  let res = Swap(a: mut pair.left, b: mut pair.right)
  return res + pair.right
}
"#;
    compile(ok_disjoint).expect("disjoint field mut borrows should succeed");

    // Overlapping whole struct + field mut borrow is rejected!
    let bad_overlap_struct_field = r#"
struct Pair {
  left: Int
  right: Int
}

query Touch(mut p: Pair, mut l: Int) -> Int {
  l = l + 1
  return p.left + l
}

query BadOverlap() -> Int {
  let mut pair = Pair { left: 10, right: 20 }
  return Touch(p: mut pair, l: mut pair.left)
}
"#;
    expect_err(bad_overlap_struct_field, "error[aliasing_mut]");
}

#[test]
fn borrow_graph_readers_conflicts_and_explicit_to_owned() {
    // Multiple concurrent readers coexist freely.
    let ok_multi_readers = r#"
query MultiReaders(source: String) -> Int {
  let r1 = ref source
  let r2 = ref source
  return r1.len_bytes() + r2.len_bytes()
}
"#;
    compile(ok_multi_readers).expect("multiple concurrent Read borrows should succeed");

    // Moving while borrowed -> move_while_borrowed.
    let bad_move_borrowed = r#"
query MoveBorrowed(source: String) -> Int {
  let r = ref source
  let moved = move source
  return r.len_bytes() + moved.len_bytes()
}
"#;
    expect_err(bad_move_borrowed, "error[move_while_borrowed]");

    // Mutating while borrowed -> mutate_while_borrowed.
    let bad_mutate_borrowed = r#"
query MutateBorrowed() -> Int {
  let mut s = "hello"
  let r = ref s
  s = "world"
  return r.len_bytes()
}
"#;
    expect_err(bad_mutate_borrowed, "error[mutate_while_borrowed]");

    // Disjoint field read + sibling field mutation is allowed!
    let ok_disjoint_read_mut = r#"
struct Pair {
  left: Int
  right: String
}

query DisjointReadMut() -> Int {
  let mut pair = Pair { left: 1, right: "hello" }
  let r = ref pair.right
  pair.left = 42
  return pair.left + r.len_bytes()
}
"#;
    compile(ok_disjoint_read_mut)
        .expect("mutating disjoint field while sibling is borrowed should succeed");

    // Implicit ref -> owned is rejected; explicit .to_owned() succeeds.
    let bad_implicit_owned = r#"
query ImplicitOwned(source: String) -> String {
  let r = ref source
  return r
}
"#;
    expect_err(bad_implicit_owned, "error[type_mismatch]");

    let ok_to_owned = r#"
query ExplicitOwned(source: String) -> String {
  let r = ref source
  return r.to_owned()
}
"#;
    compile(ok_to_owned).expect("explicit .to_owned() should succeed");
}

#[test]
fn ref_quarantine_blocks_escaping_containers_and_stores() {
    expect_err(
        r#"
struct Regular {
  text: ref String
}
query Q() -> Int { return 0 }
"#,
        "error[ref_escape]",
    );

    expect_err(
        r#"
ref struct View {
  text: ref String
}
struct Regular {
  v: View
}
query Q() -> Int { return 0 }
"#,
        "error[ref_escape]",
    );

    expect_err(
        r#"
enum BadEnum {
  Borrowed(ref String)
}
query Q() -> Int { return 0 }
"#,
        "error[ref_escape]",
    );

    expect_err(
        r#"
error BadErr {
  text: ref String
}
query Q() -> Int { return 0 }
"#,
        "error[ref_escape]",
    );

    expect_err(
        r#"
state BadStore {
  text: ref String = "nope"
}
query Q() -> Int { return 0 }
"#,
        "error[ref_escape]",
    );

    expect_err(
        r#"
query BadList(s: String) -> Int {
  let r = ref s
  let xs = [r]
  return xs.len()
}
"#,
        "error[ref_escape]",
    );
}

#[test]
fn operation_on_contracts_ref_struct_provenance_and_escape_checks() {
    // Missing `on` contract when returning `ref String` or `ref struct`.
    expect_err(
        r#"
query NoOn(source: ref String) -> ref String {
  return source
}
"#,
        "error[missing_on_contract]",
    );

    expect_err(
        r#"
ref struct View {
  text: ref String
}
query NoOnStruct(source: ref String) -> View {
  return View { text: source }
}
"#,
        "error[missing_on_contract]",
    );

    // Returning local reference escapes frame -> error[ref_escape].
    expect_err(
        r#"
query Dangling(source: ref String) -> ref String on source {
  let local = "ephemeral"
  return ref local
}
"#,
        "error[ref_escape]",
    );

    // Returning parameter not listed in `on` -> error[ref_escape].
    expect_err(
        r#"
query WrongAnchor(a: ref String, b: ref String) -> ref String on a {
  return b
}
"#,
        "error[ref_escape]",
    );

    // Passing temporary or `move` to `on`-anchored parameter (even bare `source: String`) -> borrow_of_temporary.
    expect_err(
        r#"
query Lexeme(source: String) -> ref String on source {
  return ref source
}
query BadTempCall() -> Int {
  let s = Lexeme(source: "temp" + "!")
  return s.len_bytes()
}
"#,
        "error[borrow_of_temporary]",
    );

    expect_err(
        r#"
query Lexeme(source: String) -> ref String on source {
  return ref source
}
query BadMoveCall(input: String) -> Int {
  let s = Lexeme(source: move input)
  return s.len_bytes()
}
"#,
        "error[borrow_of_temporary]",
    );

    // Multi-anchor `on a | b` compiles and borrows BOTH `a` and `b` at call site!
    let ok_multi_anchor = r#"
query Pick(a: ref String, b: ref String, first: Bool) -> ref String on a | b {
  if first {
    return a
  } else {
    return b
  }
}

query UsePick(x: String, y: String) -> String {
  let chosen = Pick(a: ref x, b: ref y, first: true)
  return chosen.to_owned()
}
"#;
    compile(ok_multi_anchor).expect("multi-anchor on a | b should compile");

    // Mutating `b` while result of `Pick(a, b)` is still alive is rejected!
    let bad_multi_anchor_mutate = r#"
query Pick(a: ref String, b: ref String, first: Bool) -> ref String on a | b {
  if first {
    return a
  } else {
    return b
  }
}

query BadMultiMutate() -> Int {
  let x = "left"
  let mut y = "right"
  let chosen = Pick(a: ref x, b: ref y, first: true)
  y = "mutated"
  return chosen.len_bytes()
}
"#;
    expect_err(bad_multi_anchor_mutate, "error[mutate_while_borrowed]");
}

#[test]
fn mir_emits_explicit_ownership_instructions_and_verify_mir_enforces_safety() {
    let src = r#"
query Bump(mut x: Int) -> Int {
  x = x + 1
  return x
}

query Pipeline(a: String) -> String {
  let copied = a
  let borrowed = ref copied
  let len = borrowed.len_bytes()
  let mut n = len
  let _ = Bump(x: mut n)
  let moved = move a
  return moved
}
"#;
    let artifact = compile(src).expect("should compile and pass verify_mir");

    let bump_fn = artifact
        .mir
        .functions
        .iter()
        .find(|f| f.name == "Bump")
        .expect("Bump MIR function");
    assert!(
        bump_fn.params[0].is_mut,
        "Bump param x should have is_mut=true"
    );

    let pipe_fn = artifact
        .mir
        .functions
        .iter()
        .find(|f| f.name == "Pipeline")
        .expect("Pipeline MIR function");
    let insts = &pipe_fn.blocks[0].instructions;
    assert!(
        insts.iter().any(|i| matches!(i, MirInst::Copy { .. })),
        "MIR should emit explicit Copy: {insts:?}"
    );
    assert!(
        insts.iter().any(|i| matches!(i, MirInst::Move { .. })),
        "MIR should emit explicit Move: {insts:?}"
    );
    assert!(
        insts.iter().any(|i| matches!(
            i,
            MirInst::Borrow {
                mode: MirOwnershipMode::Read,
                ..
            }
        )),
        "MIR should emit explicit Read Borrow: {insts:?}"
    );
    assert!(
        insts.iter().any(|i| matches!(
            i,
            MirInst::Borrow {
                mode: MirOwnershipMode::Mut,
                ..
            }
        )),
        "MIR should emit explicit Mut Borrow: {insts:?}"
    );
    assert!(
        insts
            .iter()
            .any(|i| matches!(i, MirInst::ReleaseBorrow { .. })),
        "MIR should emit explicit ReleaseBorrow: {insts:?}"
    );
    assert!(
        insts.iter().any(|i| matches!(i, MirInst::Drop { .. })),
        "MIR should emit explicit Drop: {insts:?}"
    );

    // Independent `verify_mir` must reject hand-crafted unsound MIR!
    let make_mir = |instructions: Vec<MirInst>| MirProgram {
        functions: vec![MirFunction {
            name: "Synthetic".to_string(),
            kind: MirFunctionKind::Query,
            params: vec![MirParam {
                name: "x".to_string(),
                type_name: Some("String".to_string()),
                default: None,
                required: true,
                is_mut: false,
                is_ref: false,
            }],
            retry_config: None,
            timeout_config: None,
            intent_config: None,
            loop_config: None,
            blocks: vec![MirBlock {
                id: 0,
                instructions,
                terminator: MirTerminator::ReturnState,
            }],
            store: None,
            database: None,
            from_states: Default::default(),
            span: None,
            throws: vec![],
            return_on: vec![],
            body: None,
        }],
        capabilities: vec![],
        stores: vec![],
        views: vec![],
        ui_glyphs: vec![],
        errors: vec![],
        consts: vec![],
        themes: vec![],
        named_styles: vec![],
        databases: vec![],
        extensions: vec![],
    };

    let policy = CapabilityPolicy::default();

    // 1. mir_use_after_move
    let err = verify_mir(
        &make_mir(vec![
            MirInst::Move { dst: 1, src: 0 },
            MirInst::Copy { dst: 2, src: 0 },
        ]),
        &policy,
    )
    .expect_err("double-use after move in MIR must fail");
    assert!(err.to_string().contains("error[mir_use_after_move]"));

    // 2. mir_move_while_borrowed
    let err = verify_mir(
        &make_mir(vec![
            MirInst::Borrow {
                dst: 1,
                src: 0,
                mode: MirOwnershipMode::Read,
                path: vec![],
            },
            MirInst::Move { dst: 2, src: 0 },
            MirInst::ReleaseBorrow { slot: 1 },
        ]),
        &policy,
    )
    .expect_err("moving borrowed slot in MIR must fail");
    assert!(err.to_string().contains("error[mir_move_while_borrowed]"));

    // 3. mir_aliasing_mut
    let err = verify_mir(
        &make_mir(vec![
            MirInst::Borrow {
                dst: 1,
                src: 0,
                mode: MirOwnershipMode::Mut,
                path: vec!["left".to_string()],
            },
            MirInst::Borrow {
                dst: 2,
                src: 0,
                mode: MirOwnershipMode::Read,
                path: vec![],
            },
            MirInst::ReleaseBorrow { slot: 2 },
            MirInst::ReleaseBorrow { slot: 1 },
        ]),
        &policy,
    )
    .expect_err("overlapping mut+read borrow in MIR must fail");
    assert!(err.to_string().contains("error[mir_aliasing_mut]"));

    // 4. mir_drop_while_borrowed
    let err = verify_mir(
        &make_mir(vec![
            MirInst::Borrow {
                dst: 1,
                src: 0,
                mode: MirOwnershipMode::Read,
                path: vec![],
            },
            MirInst::Drop { slot: 0 },
            MirInst::ReleaseBorrow { slot: 1 },
        ]),
        &policy,
    )
    .expect_err("dropping borrowed slot in MIR must fail");
    assert!(err.to_string().contains("error[mir_drop_while_borrowed]"));

    // 5. mir_unreleased_borrow
    let err = verify_mir(
        &make_mir(vec![MirInst::Borrow {
            dst: 1,
            src: 0,
            mode: MirOwnershipMode::Read,
            path: vec![],
        }]),
        &policy,
    )
    .expect_err("unreleased borrow at block exit in MIR must fail");
    assert!(err.to_string().contains("error[mir_unreleased_borrow]"));
}
