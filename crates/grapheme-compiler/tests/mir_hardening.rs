//! RFC-0009 Native Compilation Hardening test suite:
//! 1. Multi-block CFG MIR structure (`Branch`, `Goto` loop back-edges, `Switch`, `Return`, `Unwind`).
//! 2. Independent malformed MIR rejection directly against `verify_mir` (bypassing HIR/parser).
//! 3. Adversarial ownership tests (branches, loops, nested reborrowing, nested `ref struct` views, escapes).
//! 4. Target-parameterized native memory layout & deterministic LIFO drop glue (`Native64` / `Wasm32`).

use std::collections::BTreeMap;

use grapheme_artifact::mir::{MirOwnershipMode, MirTerminator};
use grapheme_artifact::{
    CapabilityPolicy, MirBlock, MirFunction, MirFunctionKind, MirInst, MirParam, MirProgram,
};
use grapheme_compiler::ast::{ScalarKind, TypeRef};
use grapheme_compiler::layout::{DropKind, LayoutEngine, LayoutRepr, TargetAbi};
use grapheme_compiler::{compile, verifier};

fn make_param(name: &str, is_mut: bool, is_ref: bool) -> MirParam {
    MirParam {
        name: name.to_string(),
        type_name: Some("String".to_string()),
        default: None,
        required: true,
        is_mut,
        is_ref,
    }
}

fn make_program(
    name: &str,
    params: Vec<MirParam>,
    return_on: Vec<&str>,
    blocks: Vec<MirBlock>,
) -> MirProgram {
    MirProgram {
        functions: vec![MirFunction {
            name: name.to_string(),
            kind: MirFunctionKind::Query,
            params,
            retry_config: None,
            timeout_config: None,
            intent_config: None,
            loop_config: None,
            blocks,
            store: None,
            database: None,
            from_states: BTreeMap::new(),
            span: None,
            throws: Vec::new(),
            return_on: return_on.into_iter().map(str::to_string).collect(),
            body: None,
        }],
        capabilities: Vec::new(),
        stores: Vec::new(),
        views: Vec::new(),
        ui_glyphs: Vec::new(),
        errors: Vec::new(),
        consts: Vec::new(),
        themes: Vec::new(),
        named_styles: Vec::new(),
        databases: Vec::new(),
        extensions: Vec::new(),
    }
}

fn assert_mir_err(mir: &MirProgram, expected_code: &str) {
    let err = verifier::verify_mir(mir, &CapabilityPolicy::default()).expect_err(&format!(
        "expected verify_mir to reject with {expected_code}"
    ));
    let msg = err.to_string();
    assert!(
        msg.contains(expected_code),
        "expected error containing '{expected_code}', got: {msg}"
    );
}

// ── 1. Multi-Block CFG MIR Lowering Tests ─────────────────────────────

#[test]
fn cfg_mir_emits_explicit_blocks_for_if_while_match_return_and_unwind() {
    let source = r#"
enum Mode {
  Zero,
  Other
}

error ParseError {
  code: Int
}

query MayFail(flag: Bool) -> Int throws ParseError {
  let msg = "temp"
  if flag {
    fail ParseError { message: msg, code: 42 }
  }
  return 1
}

query ControlFlow(flag: Bool, n: Int, mode: Mode) -> Int throws ParseError {
  let mut acc = 0
  let mut i = 0
  while i < n {
    let v = MayFail(flag: flag)?
    acc = acc + v
    i = i + 1
  }
  if flag {
    return acc + 10
  } else {
    match mode {
      Mode::Zero => { return 0 }
      Mode::Other => { return acc }
    }
  }
}
"#;

    let compiled =
        compile(source).expect("control-flow program should compile and pass CFG MIR verification");

    let may_fail = compiled
        .mir
        .functions
        .iter()
        .find(|f| f.name == "MayFail")
        .expect("MayFail MIR");
    assert!(
        may_fail.blocks.len() >= 3,
        "MayFail should have multi-block CFG"
    );
    assert!(
        may_fail
            .blocks
            .iter()
            .any(|b| matches!(b.terminator, MirTerminator::Unwind)),
        "fail statement must lower to MirTerminator::Unwind"
    );
    assert!(
        may_fail
            .blocks
            .iter()
            .any(|b| matches!(b.terminator, MirTerminator::Return { slot: Some(_) })),
        "explicit return must lower to MirTerminator::Return"
    );

    let cf = compiled
        .mir
        .functions
        .iter()
        .find(|f| f.name == "ControlFlow")
        .expect("ControlFlow MIR");
    assert!(
        cf.blocks.len() >= 8,
        "ControlFlow should lower to multi-block CFG, got {} blocks",
        cf.blocks.len()
    );
    // Verify `while` loop emits an explicit back-edge `Goto { target }` to a lower block ID.
    let has_back_edge = cf
        .blocks
        .iter()
        .any(|b| matches!(b.terminator, MirTerminator::Goto { target } if target < b.id));
    assert!(
        has_back_edge,
        "while loop must emit explicit CFG back-edge Goto"
    );
    assert!(
        cf.blocks
            .iter()
            .any(|b| matches!(b.terminator, MirTerminator::Branch { .. })),
        "if/while/? must emit MirTerminator::Branch"
    );
    assert!(
        cf.blocks
            .iter()
            .any(|b| matches!(b.terminator, MirTerminator::Switch { .. })),
        "match must emit MirTerminator::Switch"
    );
    assert!(
        cf.blocks
            .iter()
            .any(|b| matches!(b.terminator, MirTerminator::Unwind)),
        "`?` propagation must emit an explicit cleanup Unwind block"
    );
}

// ── 2. Independent Malformed MIR Rejection Tests (Bypassing HIR) ──────

#[test]
fn malformed_mir_cfg_structure_errors_rejected() {
    // Missing entry block 0
    let missing_entry = make_program(
        "MissingEntry",
        vec![],
        vec![],
        vec![MirBlock {
            id: 1,
            instructions: vec![],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    assert_mir_err(&missing_entry, "mir_invalid_cfg");

    // Duplicate block id
    let dup_block = make_program(
        "DupBlock",
        vec![],
        vec![],
        vec![
            MirBlock {
                id: 0,
                instructions: vec![],
                terminator: MirTerminator::Return { slot: None },
            },
            MirBlock {
                id: 0,
                instructions: vec![],
                terminator: MirTerminator::Return { slot: None },
            },
        ],
    );
    assert_mir_err(&dup_block, "mir_invalid_cfg");

    // Dangling branch target
    let dangling = make_program(
        "Dangling",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![],
            terminator: MirTerminator::Branch {
                then_block: 1,
                else_block: 99,
            },
        }],
    );
    assert_mir_err(&dangling, "mir_invalid_cfg");

    // Empty Switch targets
    let empty_switch = make_program(
        "EmptySwitch",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![],
            terminator: MirTerminator::Switch { targets: vec![] },
        }],
    );
    assert_mir_err(&empty_switch, "mir_invalid_cfg");
}

#[test]
fn malformed_mir_branch_join_maybe_moved_rejected_on_use_but_allowed_on_conditional_drop() {
    // Branch moves slot 0 in `then`, leaves it live in `else`, then merge block tries to Copy slot 0!
    let bad_use_after_join = make_program(
        "UseAfterBranchMove",
        vec![],
        vec![],
        vec![
            MirBlock {
                id: 0,
                instructions: vec![MirInst::SlotInit { slot: 0 }],
                terminator: MirTerminator::Branch {
                    then_block: 1,
                    else_block: 2,
                },
            },
            MirBlock {
                id: 1,
                instructions: vec![MirInst::Move { dst: 1, src: 0 }, MirInst::Drop { slot: 1 }],
                terminator: MirTerminator::Goto { target: 3 },
            },
            MirBlock {
                id: 2,
                instructions: vec![],
                terminator: MirTerminator::Goto { target: 3 },
            },
            MirBlock {
                id: 3,
                instructions: vec![
                    MirInst::Copy { dst: 2, src: 0 }, // INVALID: slot 0 is MaybeMoved!
                    MirInst::Drop { slot: 2 },
                    MirInst::Drop { slot: 0 },
                ],
                terminator: MirTerminator::Return { slot: None },
            },
        ],
    );
    assert_mir_err(&bad_use_after_join, "mir_use_after_move");

    // Conditional Drop on MaybeMoved slot 0 at merge block IS valid (drop flag semantics).
    let valid_cond_drop = make_program(
        "ConditionalDropOnJoin",
        vec![],
        vec![],
        vec![
            MirBlock {
                id: 0,
                instructions: vec![MirInst::SlotInit { slot: 0 }],
                terminator: MirTerminator::Branch {
                    then_block: 1,
                    else_block: 2,
                },
            },
            MirBlock {
                id: 1,
                instructions: vec![MirInst::Move { dst: 1, src: 0 }, MirInst::Drop { slot: 1 }],
                terminator: MirTerminator::Goto { target: 3 },
            },
            MirBlock {
                id: 2,
                instructions: vec![],
                terminator: MirTerminator::Goto { target: 3 },
            },
            MirBlock {
                id: 3,
                instructions: vec![MirInst::Drop { slot: 0 }],
                terminator: MirTerminator::Return { slot: None },
            },
        ],
    );
    verifier::verify_mir(&valid_cond_drop, &CapabilityPolicy::default())
        .expect("conditional Drop on MaybeMoved slot at merge should be accepted");
}

#[test]
fn malformed_mir_loop_back_edge_use_after_move_rejected() {
    // Loop moves outer slot 0 in body without reinitializing it, then jumps back to header!
    let loop_uam = make_program(
        "LoopUseAfterMove",
        vec![],
        vec![],
        vec![
            MirBlock {
                id: 0,
                instructions: vec![MirInst::SlotInit { slot: 0 }],
                terminator: MirTerminator::Goto { target: 1 },
            },
            MirBlock {
                id: 1,
                instructions: vec![],
                terminator: MirTerminator::Branch {
                    then_block: 2,
                    else_block: 3,
                },
            },
            MirBlock {
                id: 2,
                instructions: vec![MirInst::Move { dst: 1, src: 0 }, MirInst::Drop { slot: 1 }],
                terminator: MirTerminator::Goto { target: 1 },
            },
            MirBlock {
                id: 3,
                instructions: vec![MirInst::Drop { slot: 0 }],
                terminator: MirTerminator::Return { slot: None },
            },
        ],
    );
    assert_mir_err(&loop_uam, "mir_use_after_move");
}

#[test]
fn malformed_mir_transitive_reborrow_and_aggregate_borrow_violations_rejected() {
    // Transitive reborrow: r1 borrows s (slot 0), r2 reborrows r1, r1 is released,
    // then Move(s) MUST still be rejected because r2 holds transitive root s!
    let transitive_move = make_program(
        "TransitiveMoveWhileBorrowed",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![
                MirInst::SlotInit { slot: 0 },
                MirInst::Borrow {
                    dst: 1,
                    src: 0,
                    mode: MirOwnershipMode::Read,
                    path: vec![],
                },
                MirInst::Borrow {
                    dst: 2,
                    src: 1,
                    mode: MirOwnershipMode::Read,
                    path: vec![],
                },
                MirInst::ReleaseBorrow { slot: 1 },
                MirInst::Move { dst: 3, src: 0 }, // INVALID: r2 still transitively borrows slot 0!
                MirInst::ReleaseBorrow { slot: 2 },
                MirInst::Drop { slot: 3 },
            ],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    assert_mir_err(&transitive_move, "mir_move_while_borrowed");

    // Transitive aliasing mut: r1 borrows s, r2 reborrows r1, r1 released, then Borrow(Mut, s) conflicts with r2!
    let transitive_mut = make_program(
        "TransitiveAliasingMut",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![
                MirInst::SlotInit { slot: 0 },
                MirInst::Borrow {
                    dst: 1,
                    src: 0,
                    mode: MirOwnershipMode::Read,
                    path: vec![],
                },
                MirInst::Borrow {
                    dst: 2,
                    src: 1,
                    mode: MirOwnershipMode::Read,
                    path: vec![],
                },
                MirInst::ReleaseBorrow { slot: 1 },
                MirInst::Borrow {
                    dst: 3,
                    src: 0,
                    mode: MirOwnershipMode::Mut,
                    path: vec![],
                },
                MirInst::ReleaseBorrow { slot: 3 },
                MirInst::ReleaseBorrow { slot: 2 },
                MirInst::Drop { slot: 0 },
            ],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    assert_mir_err(&transitive_mut, "mir_aliasing_mut");

    // Overlapping field paths (`a` vs `a.x`) conflict on Mut; disjoint (`a` vs `b`) succeed!
    let overlapping_paths = make_program(
        "OverlappingMutPath",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![
                MirInst::SlotInit { slot: 0 },
                MirInst::Borrow {
                    dst: 1,
                    src: 0,
                    mode: MirOwnershipMode::Mut,
                    path: vec!["a".to_string()],
                },
                MirInst::Borrow {
                    dst: 2,
                    src: 0,
                    mode: MirOwnershipMode::Read,
                    path: vec!["a".to_string(), "x".to_string()],
                },
                MirInst::ReleaseBorrow { slot: 2 },
                MirInst::ReleaseBorrow { slot: 1 },
                MirInst::Drop { slot: 0 },
            ],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    assert_mir_err(&overlapping_paths, "mir_aliasing_mut");

    let disjoint_paths = make_program(
        "DisjointMutPaths",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![
                MirInst::SlotInit { slot: 0 },
                MirInst::Borrow {
                    dst: 1,
                    src: 0,
                    mode: MirOwnershipMode::Mut,
                    path: vec!["a".to_string()],
                },
                MirInst::Borrow {
                    dst: 2,
                    src: 0,
                    mode: MirOwnershipMode::Mut,
                    path: vec!["b".to_string()],
                },
                MirInst::ReleaseBorrow { slot: 2 },
                MirInst::ReleaseBorrow { slot: 1 },
                MirInst::Drop { slot: 0 },
            ],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    verifier::verify_mir(&disjoint_paths, &CapabilityPolicy::default())
        .expect("disjoint Mut field paths should pass MIR verification");

    // AggregateBorrow locks ALL sources against Drop!
    let drop_under_aggregate = make_program(
        "DropUnderAggregateBorrow",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![
                MirInst::SlotInit { slot: 0 },
                MirInst::SlotInit { slot: 1 },
                MirInst::AggregateBorrow {
                    dst: 2,
                    sources: vec![0, 1],
                },
                MirInst::Drop { slot: 1 }, // INVALID: aggregate borrow 2 still borrows slot 1!
                MirInst::ReleaseBorrow { slot: 2 },
                MirInst::Drop { slot: 0 },
            ],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    assert_mir_err(&drop_under_aggregate, "mir_drop_while_borrowed");
}

#[test]
fn malformed_mir_leaks_unreleased_borrows_invalid_release_and_escapes_rejected() {
    // 1. Invalid release
    let invalid_release = make_program(
        "InvalidRelease",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![MirInst::ReleaseBorrow { slot: 7 }],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    assert_mir_err(&invalid_release, "mir_invalid_release");

    // 2. Unreleased borrow on return
    let unreleased = make_program(
        "UnreleasedBorrow",
        vec![make_param("src", false, false)],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![MirInst::Borrow {
                dst: 1,
                src: 0,
                mode: MirOwnershipMode::Read,
                path: vec![],
            }],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    assert_mir_err(&unreleased, "mir_unreleased_borrow");

    // 3. Leaked local slot on normal Return
    let leaked_normal = make_program(
        "LeakedOnReturn",
        vec![],
        vec![],
        vec![MirBlock {
            id: 0,
            instructions: vec![MirInst::SlotInit { slot: 0 }],
            terminator: MirTerminator::Return { slot: None },
        }],
    );
    assert_mir_err(&leaked_normal, "mir_leaked_slot");

    // 4. Leaked local slot on Unwind error path!
    let leaked_unwind = make_program(
        "LeakedOnUnwind",
        vec![],
        vec![],
        vec![
            MirBlock {
                id: 0,
                instructions: vec![MirInst::SlotInit { slot: 0 }],
                terminator: MirTerminator::Branch {
                    then_block: 1,
                    else_block: 2,
                },
            },
            MirBlock {
                id: 1,
                instructions: vec![MirInst::Drop { slot: 0 }],
                terminator: MirTerminator::Return { slot: None },
            },
            MirBlock {
                id: 2,
                instructions: vec![], // MISSING Drop { slot: 0 } before Unwind!
                terminator: MirTerminator::Unwind,
            },
        ],
    );
    assert_mir_err(&leaked_unwind, "mir_leaked_slot");

    // 5. Reference escape: returning a borrow of a local slot
    let escape_local = make_program(
        "EscapeLocal",
        vec![make_param("src", false, false)],
        vec!["src"],
        vec![MirBlock {
            id: 0,
            instructions: vec![
                MirInst::SlotInit { slot: 1 },
                MirInst::Borrow {
                    dst: 2,
                    src: 1,
                    mode: MirOwnershipMode::Read,
                    path: vec![],
                },
            ],
            terminator: MirTerminator::Return { slot: Some(2) },
        }],
    );
    assert_mir_err(&escape_local, "mir_ref_escape");

    // 6. Reference escape: returning a borrow of param `b` when contract only anchors `on a`
    let wrong_anchor = make_program(
        "WrongAnchor",
        vec![make_param("a", false, false), make_param("b", false, false)],
        vec!["a"],
        vec![MirBlock {
            id: 0,
            instructions: vec![MirInst::Borrow {
                dst: 2,
                src: 1, // borrows `b`, NOT `a`!
                mode: MirOwnershipMode::Read,
                path: vec![],
            }],
            terminator: MirTerminator::Return { slot: Some(2) },
        }],
    );
    assert_mir_err(&wrong_anchor, "mir_ref_escape");

    // 7. Reference escape via AggregateBorrow combining anchored param `a` + local slot `1`!
    let escape_aggregate = make_program(
        "EscapeAggregate",
        vec![make_param("a", false, false)],
        vec!["a"],
        vec![MirBlock {
            id: 0,
            instructions: vec![
                MirInst::SlotInit { slot: 1 },
                MirInst::AggregateBorrow {
                    dst: 2,
                    sources: vec![0, 1],
                },
            ],
            terminator: MirTerminator::Return { slot: Some(2) },
        }],
    );
    assert_mir_err(&escape_aggregate, "mir_ref_escape");
}

// ── 3. Adversarial End-to-End Ownership Tests ─────────────────────────

#[test]
fn adversarial_branches_loops_nested_reborrows_and_escapes() {
    // A. Valid nested reborrow & nested ref struct view anchored on parameter
    let valid_nested = r#"
ref struct InnerView {
  text: ref String
}

ref struct OuterView {
  inner: InnerView
  tag: Int
}

query MakeOuter(source: String) -> OuterView on source {
  let r1 = ref source
  let r2 = ref r1
  let inner = InnerView { text: r2 }
  return OuterView { inner: inner, tag: 1 }
}
"#;
    compile(valid_nested).expect("nested reborrow & ref struct anchored on param should compile");

    // B. Adversarial: move original binding while a transitive nested reborrow is still alive!
    let move_under_reborrow = r#"
query BadReborrowMove(source: String) -> String {
  let r1 = ref source
  let r2 = ref r1
  let moved = move source
  return r2.to_owned() + moved
}
"#;
    assert!(
        compile(move_under_reborrow).is_err(),
        "moving source while transitive reborrow r2 is active must be rejected"
    );

    // C. Adversarial: move in one branch of `if`, then use after branch join!
    let move_in_one_branch = r#"
query BadBranchMove(flag: Bool, s: String) -> String {
  if flag {
    let taken = move s
    let _ = taken
  }
  return s
}
"#;
    assert!(
        compile(move_in_one_branch).is_err(),
        "using s after it was conditionally moved in an `if` branch must be rejected"
    );

    // D. Adversarial: escaping nested ref struct rooted in a local inside a branch!
    let escape_nested_ref_struct = r#"
ref struct InnerView {
  text: ref String
}

ref struct OuterView {
  inner: InnerView
}

query BadEscape(flag: Bool, source: String) -> OuterView on source {
  if flag {
    let local = "ephemeral"
    let inner = InnerView { text: ref local }
    return OuterView { inner: inner }
  }
  return OuterView { inner: InnerView { text: ref source } }
}
"#;
    assert!(
        compile(escape_nested_ref_struct).is_err(),
        "returning nested ref struct rooted in a branch-local variable must be rejected"
    );

    // E. Adversarial: loop-carried move without reinitialization is rejected,
    //    while loop-carried move WITH reinitialization compiles and passes CFG MIR verification!
    let loop_reinit = r#"
query LoopReinit(n: Int) -> String {
  let mut cur = "start"
  let mut i = 0
  while i < n {
    let prev = move cur
    cur = prev + "!"
    i = i + 1
  }
  return cur
}
"#;
    compile(loop_reinit).expect("loop with move + reinitialization before back-edge should pass");
}

// ── 4. Native Memory Layout & Deterministic Drop Glue Tests ───────────

#[test]
fn native_layout_handles_recursive_adts_structs_views_niches_and_lifo_drops() {
    let source = r#"
struct Header {
  flag: Bool
  count: Int
  code: Char
  label: String
}

ref struct LexerView {
  source: ref String
  pos: Int
  note: String
}

enum Color {
  Red,
  Green,
  Blue
}

enum Expr {
  Lit(Int),
  Add(Expr, Expr),
  Neg { inner: Expr }
}

enum Stmt {
  Eval(Expr),
  Seq(Stmt, Stmt)
}

query Dummy() -> Int {
  return 0
}
"#;

    let compiled = compile(source).expect("layout test program should compile");

    for abi in [TargetAbi::Native64, TargetAbi::Wasm32] {
        let ptr = abi.ptr_size();
        let engine = LayoutEngine::new(&compiled.hir, abi);
        let program_layout = engine.layout_all().expect("layout_all should succeed");

        // 1. Struct alignment, field offsets, tail padding, and LIFO drop order
        let header = &program_layout.structs["Header"];
        let LayoutRepr::Struct(hs) = &header.repr else {
            panic!("Header must have Struct layout");
        };
        assert_eq!(header.align, 8);
        assert_eq!(hs.fields[0].offset, 0); // flag: Bool (1 byte)
        assert_eq!(hs.fields[1].offset, 8); // count: Int (8 bytes, aligned to 8)
        assert_eq!(hs.fields[2].offset, 16); // code: Char (4 bytes)
        let label_offset = if abi == TargetAbi::Native64 { 24 } else { 20 };
        assert_eq!(hs.fields[3].offset, label_offset); // label: String (ptr_size)
        assert_eq!(
            header.size,
            if abi == TargetAbi::Native64 { 32 } else { 24 }
        );
        assert!(header.needs_drop);
        assert_eq!(hs.drop_order, vec!["label"]);

        // 2. Borrowed view representations: fat pointer (2*ptr) for `ref String`, thin pointer (1*ptr) for `ref Header`
        let ref_str = engine
            .layout_type(&TypeRef::Ref(Box::new(TypeRef::Scalar(ScalarKind::String))))
            .unwrap();
        assert_eq!(ref_str.size, ptr * 2);
        assert_eq!(ref_str.align, ptr);
        assert!(!ref_str.needs_drop);
        assert!(ref_str.has_null_niche);
        assert!(matches!(ref_str.repr, LayoutRepr::FatRefView { .. }));

        let ref_header = engine
            .layout_type(&TypeRef::Ref(Box::new(TypeRef::Named(
                "Header".to_string(),
            ))))
            .unwrap();
        assert_eq!(ref_header.size, ptr);
        assert_eq!(ref_header.align, ptr);
        assert!(!ref_header.needs_drop);
        assert!(matches!(ref_header.repr, LayoutRepr::ThinRef { .. }));

        // 3. Optional null-pointer niche (`ref String?` uses 0 extra bytes; `Int?` uses tagged layout)
        let opt_ref_str = engine
            .layout_type(&TypeRef::Optional(Box::new(TypeRef::Ref(Box::new(
                TypeRef::Scalar(ScalarKind::String),
            )))))
            .unwrap();
        assert_eq!(opt_ref_str.size, ref_str.size);
        assert_eq!(opt_ref_str.align, ref_str.align);
        assert!(matches!(opt_ref_str.repr, LayoutRepr::OptionalNiche { .. }));

        let opt_int = engine
            .layout_type(&TypeRef::Optional(Box::new(TypeRef::Scalar(
                ScalarKind::Int,
            ))))
            .unwrap();
        assert_eq!(opt_int.size, 16);
        assert_eq!(opt_int.align, 8);
        assert!(matches!(
            opt_int.repr,
            LayoutRepr::OptionalTagged {
                payload_offset: 8,
                ..
            }
        ));

        // 4. `ref struct` drop glue skips borrowed `ref String` field and drops owned `note` field!
        let lex_drop = engine.plan_drop_glue("LexerView").unwrap();
        assert!(lex_drop.needs_drop);
        assert_eq!(lex_drop.steps.len(), 1);
        assert_eq!(lex_drop.steps[0].field_name, "note");
        assert_eq!(lex_drop.steps[0].kind, DropKind::CowRelease);

        // 5. Unit-only enum occupies 1-byte discriminant, needs_drop == false
        let color = &program_layout.enums["Color"];
        assert_eq!(color.size, 1);
        assert_eq!(color.align, 1);
        assert!(!color.needs_drop);

        // 6. Recursive ADT `Expr` has FINITE size via automatic RC boxing of recursive edges!
        let expr = &program_layout.enums["Expr"];
        let LayoutRepr::TaggedEnum(el) = &expr.repr else {
            panic!("Expr must have TaggedEnum layout");
        };
        assert_eq!(el.tag_size, 1);
        assert_eq!(el.payload_offset, 8);
        assert!(expr.needs_drop);
        // `Add(Expr, Expr)` boxes both children + `Neg { inner: Expr }` boxes `inner` -> 3 boxed edges!
        assert_eq!(el.boxed_recursive_edges.len(), 3);
        // `Add` has two boxed ptrs (`2 * ptr`): on Native64 -> payload 16 + offset 8 = 24; on Wasm32 -> payload 8 + offset 8 = 16!
        assert_eq!(expr.size, if abi == TargetAbi::Native64 { 24 } else { 16 });

        // Drop glue for `Expr::Add` drops fields in strict reverse order ("1", then "0") as CowRelease!
        let expr_drop = engine.plan_drop_glue("Expr").unwrap();
        assert!(expr_drop.needs_drop);
        let (_, _, add_drops) = expr_drop
            .variant_plans
            .iter()
            .find(|(name, _, _)| name == "Add")
            .expect("Add variant drop plan");
        assert_eq!(add_drops.len(), 2);
        assert_eq!(add_drops[0].field_name, "1");
        assert_eq!(add_drops[1].field_name, "0");
        assert_eq!(add_drops[0].kind, DropKind::CowRelease);
        assert_eq!(add_drops[1].kind, DropKind::CowRelease);

        // 7. Nested recursive ADT `Stmt` also computes finite layout with boxed `Seq` edges!
        let stmt = &program_layout.enums["Stmt"];
        let LayoutRepr::TaggedEnum(sl) = &stmt.repr else {
            panic!("Stmt must have TaggedEnum layout");
        };
        assert!(stmt.size > 0 && stmt.size < 64);
        assert_eq!(sl.boxed_recursive_edges.len(), 2);
    }
}
