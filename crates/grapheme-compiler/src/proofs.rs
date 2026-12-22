//! Pure-Rust static proof verifier for `proof <Name> on <Target> { ... }`.
//!
//! Runs during `grapheme verify` and `grapheme test` (never blocking normal
//! `grapheme compile` / `grapheme run` and carrying zero runtime overhead).
//!
//! Verification engines (all wasm32-compatible, zero native FFI):
//! 1. Transitive capability & purity analysis (`pure`, `forbids`, `allows_only`).
//! 2. Error & termination analysis (`never_throws`, `throws_only`, `terminates`).
//! 3. `state_machine` & `state` store graph proving (`reachable`, `never A -> B`,
//!    `no_dead_states`, `all_transitions_valid`).
//! 4. Symbolic interval + relational + finite-domain proving (`invariant`,
//!    `requires`, `ensures`, `=>` implication) with concrete counterexample
//!    synthesis and honest `Unprovable` reporting across opaque external ops.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use grapheme_artifact::{MirFunction, MirInst, MirMatchTarget, MirStore};
use grapheme_signatures::{SignatureEffect, find_op_spec};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::ast::{
    BinaryOp, CapRef, Cond, Definition, EnumDef, ProofClause, ProofDef, ProofExpr, SExpr,
    StateMachineDef, Stmt, StoreDef, StructDef, UnaryOp, Value, ValueExpr,
};
use crate::hir::HirExecutable;
use crate::pipeline::CompilationArtifact;

const INT_MIN: i128 = -1_000_000_000_000;
const INT_MAX: i128 = 1_000_000_000_000;

/// Outcome of verifying a single clause inside a `proof` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ClauseStatus {
    Proved { detail: String },
    Refuted { counterexample: String },
    Unprovable { reason: String },
    Error { reason: String },
}

impl ClauseStatus {
    pub fn is_proved(&self) -> bool {
        matches!(self, Self::Proved { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClauseReport {
    pub clause: String,
    pub status: ClauseStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProofReport {
    pub name: String,
    pub target: String,
    pub passed: bool,
    pub clauses: Vec<ClauseReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationReport {
    pub passed: bool,
    pub total_proofs: usize,
    pub passed_proofs: usize,
    pub total_clauses: usize,
    pub proved_clauses: usize,
    pub proofs: Vec<ProofReport>,
}

/// Verify all `proof` definitions in a compiled artifact (optionally filtered by name substring).
pub fn verify_program(artifact: &CompilationArtifact, filter: Option<&str>) -> VerificationReport {
    let mut proofs = Vec::new();
    for def in &artifact.ast.definitions {
        if let Definition::Proof(proof) = def {
            if let Some(needle) = filter
                && !proof.name.contains(needle)
                && !proof.target.contains(needle)
            {
                continue;
            }
            proofs.push(verify_single_proof(artifact, proof));
        }
    }

    let total_proofs = proofs.len();
    let passed_proofs = proofs.iter().filter(|p| p.passed).count();
    let total_clauses: usize = proofs.iter().map(|p| p.clauses.len()).sum();
    let proved_clauses: usize = proofs
        .iter()
        .flat_map(|p| &p.clauses)
        .filter(|c| c.status.is_proved())
        .count();

    VerificationReport {
        passed: passed_proofs == total_proofs,
        total_proofs,
        passed_proofs,
        total_clauses,
        proved_clauses,
        proofs,
    }
}

enum TargetKind<'a> {
    Store(&'a StoreDef, Option<&'a MirStore>),
    StateMachine(&'a StateMachineDef),
    Struct(&'a StructDef),
    Executable(&'a HirExecutable, Option<&'a MirFunction>),
}

fn resolve_target<'a>(artifact: &'a CompilationArtifact, name: &str) -> Option<TargetKind<'a>> {
    for def in &artifact.ast.definitions {
        match def {
            Definition::Store(s) if s.name == name => {
                let mir = artifact.mir.stores.iter().find(|ms| ms.name == name);
                return Some(TargetKind::Store(s, mir));
            }
            Definition::StateMachine(sm) if sm.name == name => {
                return Some(TargetKind::StateMachine(sm));
            }
            Definition::Struct(st) if st.name == name => {
                return Some(TargetKind::Struct(st));
            }
            _ => {}
        }
    }
    if let Some(exec) = artifact.hir.executable_defs.iter().find(|e| e.name == name) {
        let mir = artifact.mir.functions.iter().find(|f| f.name == name);
        return Some(TargetKind::Executable(exec, mir));
    }
    None
}

fn verify_single_proof(artifact: &CompilationArtifact, proof: &ProofDef) -> ProofReport {
    let Some(target) = resolve_target(artifact, &proof.target) else {
        return ProofReport {
            name: proof.name.clone(),
            target: proof.target.clone(),
            passed: false,
            clauses: vec![ClauseReport {
                clause: format!("on {}", proof.target),
                status: ClauseStatus::Error {
                    reason: format!("proof target '{}' not found", proof.target),
                },
            }],
        };
    };

    let requires: Vec<&ProofExpr> = proof
        .clauses
        .iter()
        .filter_map(|c| match c {
            ProofClause::Requires { expr, .. } => Some(expr),
            _ => None,
        })
        .collect();

    let mut clause_reports = Vec::new();
    for clause in &proof.clauses {
        let report = match clause {
            ProofClause::Requires { source, .. } => ClauseReport {
                clause: format!("requires {source}"),
                status: ClauseStatus::Proved {
                    detail: "precondition assumed for ensures clauses".to_string(),
                },
            },
            ProofClause::Pure { .. } => verify_pure(artifact, &target),
            ProofClause::Forbids { caps, .. } => verify_forbids(artifact, &target, caps),
            ProofClause::AllowsOnly { caps, .. } => verify_allows_only(artifact, &target, caps),
            ProofClause::NeverThrows { .. } => verify_never_throws(artifact, &target),
            ProofClause::ThrowsOnly { errors, .. } => verify_throws_only(artifact, &target, errors),
            ProofClause::Terminates { .. } => verify_terminates(artifact, &target),
            ProofClause::Reachable { state, .. } => verify_reachable(artifact, &target, state),
            ProofClause::NeverTransition { from, to, .. } => {
                verify_never_transition(artifact, &target, from, to)
            }
            ProofClause::NoDeadStates { .. } => verify_no_dead_states(artifact, &target),
            ProofClause::AllTransitionsValid { .. } => {
                verify_all_transitions_valid(artifact, &target)
            }
            ProofClause::Invariant { expr, source, .. } => {
                verify_invariant(artifact, &target, expr, source)
            }
            ProofClause::Ensures { expr, source, .. } => {
                verify_ensures(artifact, &target, &requires, expr, source)
            }
        };
        clause_reports.push(report);
    }

    let passed = clause_reports.iter().all(|c| c.status.is_proved());
    ProofReport {
        name: proof.name.clone(),
        target: proof.target.clone(),
        passed,
        clauses: clause_reports,
    }
}

// ── Engine 1: Transitive Capabilities & Purity ────────────────

struct CallObservation {
    module: String,
    op: String,
    chain: Vec<String>,
}

fn target_root_executables<'a>(
    artifact: &'a CompilationArtifact,
    target: &TargetKind<'a>,
) -> Result<Vec<&'a HirExecutable>, String> {
    match target {
        TargetKind::Executable(exec, _) => Ok(vec![*exec]),
        TargetKind::Store(store, _) => Ok(artifact
            .hir
            .executable_defs
            .iter()
            .filter(|e| e.store.as_deref() == Some(store.name.as_str()))
            .collect()),
        TargetKind::StateMachine(sm) => Err(format!(
            "clause requires an executable or state store target, found state_machine '{}'",
            sm.name
        )),
        TargetKind::Struct(st) => Err(format!(
            "clause requires an executable or state store target, found struct '{}'",
            st.name
        )),
    }
}

fn collect_transitive_calls(
    artifact: &CompilationArtifact,
    roots: &[&HirExecutable],
) -> Vec<CallObservation> {
    let hir_by_name: HashMap<&str, &HirExecutable> = artifact
        .hir
        .executable_defs
        .iter()
        .map(|e| (e.name.as_str(), e))
        .collect();
    let mir_by_name: HashMap<&str, &MirFunction> = artifact
        .mir
        .functions
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();

    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut stack: Vec<(&str, Vec<String>)> = roots
        .iter()
        .map(|r| (r.name.as_str(), vec![r.name.clone()]))
        .collect();

    while let Some((fn_name, chain)) = stack.pop() {
        if !visited.insert(fn_name.to_string()) {
            continue;
        }
        if let Some(mir_fn) = mir_by_name.get(fn_name) {
            for block in &mir_fn.blocks {
                for inst in &block.instructions {
                    match inst {
                        MirInst::Call { module, op, .. } => {
                            if module
                                .as_deref()
                                .is_some_and(|m| m.eq_ignore_ascii_case("call"))
                            {
                                let mut next_chain = chain.clone();
                                next_chain.push(op.clone());
                                stack.push((op.as_str(), next_chain));
                            } else if let Some(m) = module {
                                out.push(CallObservation {
                                    module: m.clone(),
                                    op: op.clone(),
                                    chain: chain.clone(),
                                });
                            }
                        }
                        MirInst::BranchCall {
                            then_target,
                            else_target,
                            ..
                        } => {
                            let mut tc = chain.clone();
                            tc.push(then_target.clone());
                            stack.push((then_target.as_str(), tc));
                            if let Some(et) = else_target {
                                let mut ec = chain.clone();
                                ec.push(et.clone());
                                stack.push((et.as_str(), ec));
                            }
                        }
                        MirInst::MatchCall {
                            cases,
                            default_target,
                            ..
                        } => {
                            for c in cases {
                                collect_match_target_names(&c.then_target, &chain, &mut stack);
                            }
                            collect_match_target_names(default_target, &chain, &mut stack);
                        }
                        MirInst::UsingEnter { .. } | MirInst::UsingExit { .. } => {}
                    }
                }
            }
        }
        if let Some(hir_fn) = hir_by_name.get(fn_name)
            && !hir_fn.statements.is_empty()
        {
            collect_stmt_calls(
                &hir_fn.statements,
                &hir_by_name,
                &chain,
                &mut stack,
                &mut out,
            );
        }
    }
    out
}

fn collect_match_target_names<'a>(
    target: &'a MirMatchTarget,
    chain: &[String],
    stack: &mut Vec<(&'a str, Vec<String>)>,
) {
    match target {
        MirMatchTarget::Target(name) => {
            let mut next = chain.to_vec();
            next.push(name.clone());
            stack.push((name.as_str(), next));
        }
        MirMatchTarget::Nested {
            cases,
            default_target,
            ..
        } => {
            for c in cases {
                collect_match_target_names(&c.then_target, chain, stack);
            }
            collect_match_target_names(default_target, chain, stack);
        }
    }
}

fn collect_stmt_calls<'a>(
    stmts: &'a [Stmt],
    hir_by_name: &HashMap<&'a str, &'a HirExecutable>,
    chain: &[String],
    stack: &mut Vec<(&'a str, Vec<String>)>,
    out: &mut Vec<CallObservation>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { expr, .. } | Stmt::Expr { expr, .. } => {
                collect_sexpr_calls(expr, hir_by_name, chain, stack, out);
            }
            Stmt::Assert { cond, .. } => {
                collect_sexpr_calls(cond, hir_by_name, chain, stack, out);
            }
            Stmt::Return { expr: Some(e), .. } => {
                collect_sexpr_calls(e, hir_by_name, chain, stack, out);
            }
            Stmt::Return { expr: None, .. } => {}
            Stmt::Fail { fields, .. } => {
                for (_, e) in fields {
                    collect_sexpr_calls(e, hir_by_name, chain, stack, out);
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                match cond {
                    Cond::Expr(e) | Cond::Is { expr: e, .. } => {
                        collect_sexpr_calls(e, hir_by_name, chain, stack, out);
                    }
                }
                collect_stmt_calls(then_body, hir_by_name, chain, stack, out);
                if let Some(eb) = else_body {
                    collect_stmt_calls(eb, hir_by_name, chain, stack, out);
                }
            }
            Stmt::Match {
                scrutinee, arms, ..
            } => {
                collect_sexpr_calls(scrutinee, hir_by_name, chain, stack, out);
                for arm in arms {
                    if let Some(e) = &arm.expr {
                        collect_sexpr_calls(e, hir_by_name, chain, stack, out);
                    }
                    if let Some(b) = &arm.block {
                        collect_stmt_calls(b, hir_by_name, chain, stack, out);
                    }
                }
            }
        }
    }
}

fn collect_sexpr_calls<'a>(
    expr: &'a SExpr,
    hir_by_name: &HashMap<&'a str, &'a HirExecutable>,
    chain: &[String],
    stack: &mut Vec<(&'a str, Vec<String>)>,
    out: &mut Vec<CallObservation>,
) {
    match expr {
        SExpr::Call { module, name, args } => {
            for (_, a) in args {
                collect_sexpr_calls(a, hir_by_name, chain, stack, out);
            }
            if let Some(m) = module {
                out.push(CallObservation {
                    module: m.clone(),
                    op: name.clone(),
                    chain: chain.to_vec(),
                });
            } else if hir_by_name.contains_key(name.as_str()) {
                let mut next = chain.to_vec();
                next.push(name.clone());
                stack.push((name.as_str(), next));
            }
        }
        SExpr::Field { base, .. } | SExpr::Question(base) | SExpr::Unary(_, base) => {
            collect_sexpr_calls(base, hir_by_name, chain, stack, out);
        }
        SExpr::Binary(_, l, r) => {
            collect_sexpr_calls(l, hir_by_name, chain, stack, out);
            collect_sexpr_calls(r, hir_by_name, chain, stack, out);
        }
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_sexpr_calls(cond, hir_by_name, chain, stack, out);
            collect_sexpr_calls(then_expr, hir_by_name, chain, stack, out);
            collect_sexpr_calls(else_expr, hir_by_name, chain, stack, out);
        }
        SExpr::Match { scrutinee, arms } => {
            collect_sexpr_calls(scrutinee, hir_by_name, chain, stack, out);
            for arm in arms {
                if let Some(e) = &arm.expr {
                    collect_sexpr_calls(e, hir_by_name, chain, stack, out);
                }
                if let Some(b) = &arm.block {
                    collect_stmt_calls(b, hir_by_name, chain, stack, out);
                }
            }
        }
        SExpr::Struct { fields, .. } | SExpr::Object(fields) => {
            for (_, e) in fields {
                collect_sexpr_calls(e, hir_by_name, chain, stack, out);
            }
        }
        SExpr::List(items) => {
            for e in items {
                collect_sexpr_calls(e, hir_by_name, chain, stack, out);
            }
        }
        SExpr::Value(_) | SExpr::Name(_) => {}
    }
}

fn is_pure_op(module: &str, op: &str) -> bool {
    if module == "flow" || module == "call" {
        return true;
    }
    if module == "core" && matches!(op, "assert" | "set_fields" | "value" | "echo" | "tap") {
        return true;
    }
    if let Some(spec) = find_op_spec(module, op) {
        return spec.effect == SignatureEffect::Pure;
    }
    false
}

fn cap_matches(cap: &CapRef, module: &str, op: &str) -> bool {
    if cap.module != module {
        return false;
    }
    match &cap.op {
        Some(target_op) => target_op == op,
        None => true,
    }
}

fn verify_pure(artifact: &CompilationArtifact, target: &TargetKind<'_>) -> ClauseReport {
    let roots = match target_root_executables(artifact, target) {
        Ok(r) => r,
        Err(reason) => {
            return ClauseReport {
                clause: "pure".to_string(),
                status: ClauseStatus::Error { reason },
            };
        }
    };
    let calls = collect_transitive_calls(artifact, &roots);
    for call in &calls {
        if !is_pure_op(&call.module, &call.op) {
            return ClauseReport {
                clause: "pure".to_string(),
                status: ClauseStatus::Refuted {
                    counterexample: format!(
                        "effectful call '{}.{}' reachable via {}",
                        call.module,
                        call.op,
                        call.chain.join(" -> ")
                    ),
                },
            };
        }
    }
    ClauseReport {
        clause: "pure".to_string(),
        status: ClauseStatus::Proved {
            detail: format!(
                "0 effectful calls across {} transitive step(s)",
                calls.len()
            ),
        },
    }
}

fn verify_forbids(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
    caps: &[CapRef],
) -> ClauseReport {
    let label = format!(
        "forbids {}",
        caps.iter()
            .map(CapRef::label)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let roots = match target_root_executables(artifact, target) {
        Ok(r) => r,
        Err(reason) => {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Error { reason },
            };
        }
    };
    let calls = collect_transitive_calls(artifact, &roots);
    for call in &calls {
        if caps.iter().any(|c| cap_matches(c, &call.module, &call.op)) {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Refuted {
                    counterexample: format!(
                        "forbidden call '{}.{}' reachable via {}",
                        call.module,
                        call.op,
                        call.chain.join(" -> ")
                    ),
                },
            };
        }
    }
    ClauseReport {
        clause: label,
        status: ClauseStatus::Proved {
            detail: format!(
                "verified across {} transitive capability call(s)",
                calls.len()
            ),
        },
    }
}

fn verify_allows_only(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
    caps: &[CapRef],
) -> ClauseReport {
    let label = format!(
        "allows_only {}",
        caps.iter()
            .map(CapRef::label)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let roots = match target_root_executables(artifact, target) {
        Ok(r) => r,
        Err(reason) => {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Error { reason },
            };
        }
    };
    let calls = collect_transitive_calls(artifact, &roots);
    for call in &calls {
        if call.module == "core" && matches!(call.op.as_str(), "set_fields" | "value" | "assert") {
            continue;
        }
        if !caps.iter().any(|c| cap_matches(c, &call.module, &call.op)) {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Refuted {
                    counterexample: format!(
                        "unlisted call '{}.{}' reachable via {}",
                        call.module,
                        call.op,
                        call.chain.join(" -> ")
                    ),
                },
            };
        }
    }
    ClauseReport {
        clause: label,
        status: ClauseStatus::Proved {
            detail: format!(
                "all {} transitive capability call(s) within allowed set",
                calls.len()
            ),
        },
    }
}

// ── Engine 2: Errors & Termination ────────────────────────────

fn collect_declared_throws(exec: &HirExecutable) -> BTreeSet<String> {
    exec.throws
        .iter()
        .map(|t| match t {
            crate::ast::TypeRef::Named(name, _) => name.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn verify_never_throws(artifact: &CompilationArtifact, target: &TargetKind<'_>) -> ClauseReport {
    let roots = match target_root_executables(artifact, target) {
        Ok(r) => r,
        Err(reason) => {
            return ClauseReport {
                clause: "never_throws".to_string(),
                status: ClauseStatus::Error { reason },
            };
        }
    };
    for root in &roots {
        let thrown = collect_declared_throws(root);
        if !thrown.is_empty() {
            return ClauseReport {
                clause: "never_throws".to_string(),
                status: ClauseStatus::Refuted {
                    counterexample: format!(
                        "'{}' declares throws {{ {} }}",
                        root.name,
                        thrown.into_iter().collect::<Vec<_>>().join(", ")
                    ),
                },
            };
        }
    }
    ClauseReport {
        clause: "never_throws".to_string(),
        status: ClauseStatus::Proved {
            detail: format!("0 declared error throws across {} target(s)", roots.len()),
        },
    }
}

fn verify_throws_only(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
    allowed: &[String],
) -> ClauseReport {
    let label = format!("throws_only {{ {} }}", allowed.join(", "));
    let roots = match target_root_executables(artifact, target) {
        Ok(r) => r,
        Err(reason) => {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Error { reason },
            };
        }
    };
    let allowed_set: HashSet<&str> = allowed.iter().map(String::as_str).collect();
    for root in &roots {
        for err in collect_declared_throws(root) {
            if !allowed_set.contains(err.as_str()) {
                return ClauseReport {
                    clause: label,
                    status: ClauseStatus::Refuted {
                        counterexample: format!(
                            "'{}' may throw '{}', which is not in throws_only set",
                            root.name, err
                        ),
                    },
                };
            }
        }
    }
    ClauseReport {
        clause: label,
        status: ClauseStatus::Proved {
            detail: "all declared error types contained in allowed set".to_string(),
        },
    }
}

fn verify_terminates(artifact: &CompilationArtifact, target: &TargetKind<'_>) -> ClauseReport {
    let roots = match target_root_executables(artifact, target) {
        Ok(r) => r,
        Err(reason) => {
            return ClauseReport {
                clause: "terminates".to_string(),
                status: ClauseStatus::Error { reason },
            };
        }
    };

    let hir_by_name: HashMap<&str, &HirExecutable> = artifact
        .hir
        .executable_defs
        .iter()
        .map(|e| (e.name.as_str(), e))
        .collect();
    let mir_by_name: HashMap<&str, &MirFunction> = artifact
        .mir
        .functions
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();

    // Build directed internal call graph & check @loop bounds.
    let mut visited = HashSet::new();
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut queue: VecDeque<&str> = roots.iter().map(|r| r.name.as_str()).collect();

    while let Some(name) = queue.pop_front() {
        if !visited.insert(name) {
            continue;
        }
        if let Some(mir_fn) = mir_by_name.get(name) {
            if let Some(loop_cfg) = &mir_fn.loop_config
                && loop_cfg.max.is_none()
            {
                return ClauseReport {
                    clause: "terminates".to_string(),
                    status: ClauseStatus::Refuted {
                        counterexample: format!(
                            "'{}' has an unbounded @loop (add `max: N` to guarantee termination)",
                            mir_fn.name
                        ),
                    },
                };
            }
            let mut callees = Vec::new();
            for block in &mir_fn.blocks {
                for inst in &block.instructions {
                    match inst {
                        MirInst::Call { module, op, .. }
                            if module
                                .as_deref()
                                .is_some_and(|m| m.eq_ignore_ascii_case("call")) =>
                        {
                            callees.push(op.as_str());
                            queue.push_back(op.as_str());
                        }
                        MirInst::BranchCall {
                            then_target,
                            else_target,
                            ..
                        } => {
                            callees.push(then_target.as_str());
                            queue.push_back(then_target.as_str());
                            if let Some(et) = else_target {
                                callees.push(et.as_str());
                                queue.push_back(et.as_str());
                            }
                        }
                        MirInst::MatchCall {
                            cases,
                            default_target,
                            ..
                        } => {
                            let mut targets = Vec::new();
                            for c in cases {
                                collect_flat_match_targets(&c.then_target, &mut targets);
                            }
                            collect_flat_match_targets(default_target, &mut targets);
                            for t in targets {
                                callees.push(t);
                                queue.push_back(t);
                            }
                        }
                        _ => {}
                    }
                }
            }
            adj.entry(name).or_default().extend(callees);
        }
        if let Some(hir_fn) = hir_by_name.get(name)
            && !hir_fn.statements.is_empty()
        {
            let mut stmt_callees = Vec::new();
            collect_stmt_internal_callees(&hir_fn.statements, &hir_by_name, &mut stmt_callees);
            for callee in stmt_callees {
                adj.entry(name).or_default().push(callee);
                queue.push_back(callee);
            }
        }
    }

    // Detect unbounded cycles in call graph.
    for root in &roots {
        let mut path = Vec::new();
        let mut on_stack = HashSet::new();
        let mut done = HashSet::new();
        if let Some(cycle) = find_unbounded_cycle(
            root.name.as_str(),
            &adj,
            &hir_by_name,
            &mut path,
            &mut on_stack,
            &mut done,
        ) {
            return ClauseReport {
                clause: "terminates".to_string(),
                status: ClauseStatus::Refuted {
                    counterexample: format!(
                        "unbounded recursive cycle: {} (add `@recursive(max_depth: N)`)",
                        cycle.join(" -> ")
                    ),
                },
            };
        }
    }

    ClauseReport {
        clause: "terminates".to_string(),
        status: ClauseStatus::Proved {
            detail: format!(
                "all {} reachable function(s) have bounded loops and recursion",
                visited.len()
            ),
        },
    }
}

fn collect_flat_match_targets<'a>(target: &'a MirMatchTarget, out: &mut Vec<&'a str>) {
    match target {
        MirMatchTarget::Target(n) => out.push(n.as_str()),
        MirMatchTarget::Nested {
            cases,
            default_target,
            ..
        } => {
            for c in cases {
                collect_flat_match_targets(&c.then_target, out);
            }
            collect_flat_match_targets(default_target, out);
        }
    }
}

fn collect_stmt_internal_callees<'a>(
    stmts: &'a [Stmt],
    hir_by_name: &HashMap<&'a str, &'a HirExecutable>,
    out: &mut Vec<&'a str>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { expr, .. } | Stmt::Expr { expr, .. } => {
                collect_sexpr_internal_callees(expr, hir_by_name, out);
            }
            Stmt::Assert { cond, .. } => collect_sexpr_internal_callees(cond, hir_by_name, out),
            Stmt::Return { expr: Some(e), .. } => {
                collect_sexpr_internal_callees(e, hir_by_name, out);
            }
            Stmt::Return { expr: None, .. } => {}
            Stmt::Fail { fields, .. } => {
                for (_, e) in fields {
                    collect_sexpr_internal_callees(e, hir_by_name, out);
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                match cond {
                    Cond::Expr(e) | Cond::Is { expr: e, .. } => {
                        collect_sexpr_internal_callees(e, hir_by_name, out);
                    }
                }
                collect_stmt_internal_callees(then_body, hir_by_name, out);
                if let Some(eb) = else_body {
                    collect_stmt_internal_callees(eb, hir_by_name, out);
                }
            }
            Stmt::Match {
                scrutinee, arms, ..
            } => {
                collect_sexpr_internal_callees(scrutinee, hir_by_name, out);
                for arm in arms {
                    if let Some(e) = &arm.expr {
                        collect_sexpr_internal_callees(e, hir_by_name, out);
                    }
                    if let Some(b) = &arm.block {
                        collect_stmt_internal_callees(b, hir_by_name, out);
                    }
                }
            }
        }
    }
}

fn collect_sexpr_internal_callees<'a>(
    expr: &'a SExpr,
    hir_by_name: &HashMap<&'a str, &'a HirExecutable>,
    out: &mut Vec<&'a str>,
) {
    match expr {
        SExpr::Call { module, name, args } => {
            for (_, a) in args {
                collect_sexpr_internal_callees(a, hir_by_name, out);
            }
            if module.is_none() && hir_by_name.contains_key(name.as_str()) {
                out.push(name.as_str());
            }
        }
        SExpr::Field { base, .. } | SExpr::Question(base) | SExpr::Unary(_, base) => {
            collect_sexpr_internal_callees(base, hir_by_name, out);
        }
        SExpr::Binary(_, l, r) => {
            collect_sexpr_internal_callees(l, hir_by_name, out);
            collect_sexpr_internal_callees(r, hir_by_name, out);
        }
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_sexpr_internal_callees(cond, hir_by_name, out);
            collect_sexpr_internal_callees(then_expr, hir_by_name, out);
            collect_sexpr_internal_callees(else_expr, hir_by_name, out);
        }
        SExpr::Match { scrutinee, arms } => {
            collect_sexpr_internal_callees(scrutinee, hir_by_name, out);
            for arm in arms {
                if let Some(e) = &arm.expr {
                    collect_sexpr_internal_callees(e, hir_by_name, out);
                }
                if let Some(b) = &arm.block {
                    collect_stmt_internal_callees(b, hir_by_name, out);
                }
            }
        }
        SExpr::Struct { fields, .. } | SExpr::Object(fields) => {
            for (_, e) in fields {
                collect_sexpr_internal_callees(e, hir_by_name, out);
            }
        }
        SExpr::List(items) => {
            for e in items {
                collect_sexpr_internal_callees(e, hir_by_name, out);
            }
        }
        SExpr::Value(_) | SExpr::Name(_) => {}
    }
}

fn find_unbounded_cycle<'a>(
    node: &'a str,
    adj: &HashMap<&'a str, Vec<&'a str>>,
    hir_by_name: &HashMap<&'a str, &'a HirExecutable>,
    path: &mut Vec<&'a str>,
    on_stack: &mut HashSet<&'a str>,
    done: &mut HashSet<&'a str>,
) -> Option<Vec<String>> {
    if done.contains(node) {
        return None;
    }
    path.push(node);
    on_stack.insert(node);
    if let Some(nexts) = adj.get(node) {
        for &next in nexts {
            if on_stack.contains(next) {
                let start = path.iter().position(|&n| n == next).unwrap_or(0);
                let cycle_slice = &path[start..];
                let bounded = cycle_slice.iter().any(|&n| {
                    hir_by_name
                        .get(n)
                        .is_some_and(|e| e.recursive_max_depth.is_some())
                });
                if !bounded {
                    let mut out: Vec<String> =
                        cycle_slice.iter().map(|s| (*s).to_string()).collect();
                    out.push(next.to_string());
                    return Some(out);
                }
            } else if let Some(cycle) =
                find_unbounded_cycle(next, adj, hir_by_name, path, on_stack, done)
            {
                return Some(cycle);
            }
        }
    }
    path.pop();
    on_stack.remove(node);
    done.insert(node);
    None
}

// ── Engine 3: State Machine & Store Lifecycle Graph Prover ────

struct LifecycleGraph {
    field_name: String,
    initial: String,
    states: Vec<String>,
    terminals: BTreeSet<String>,
    /// Declared legal edges in the state_machine.
    machine_edges: BTreeMap<String, BTreeSet<String>>,
    /// Active edges realized by store mutations/tasks (for a store) or machine edges (for a state_machine).
    active_edges: BTreeMap<String, BTreeSet<String>>,
}

fn extract_lifecycle_graph(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
) -> Result<LifecycleGraph, String> {
    match target {
        TargetKind::StateMachine(sm) => {
            let enum_def = find_enum(artifact, &sm.enum_name).ok_or_else(|| {
                format!(
                    "enum '{}' referenced by state_machine '{}' not found",
                    sm.enum_name, sm.name
                )
            })?;
            let states = enum_def.members.clone();
            let initial = states
                .first()
                .cloned()
                .ok_or_else(|| format!("enum '{}' has no variants", sm.enum_name))?;
            let terminals: BTreeSet<String> = sm.terminals.iter().cloned().collect();
            let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for tr in &sm.transitions {
                edges
                    .entry(tr.from.clone())
                    .or_default()
                    .insert(tr.to.clone());
            }
            Ok(LifecycleGraph {
                field_name: sm.name.clone(),
                initial,
                states,
                terminals,
                machine_edges: edges.clone(),
                active_edges: edges,
            })
        }
        TargetKind::Store(store, mir_store) => {
            let mir_store = mir_store
                .ok_or_else(|| format!("compiled store '{}' not found in MIR", store.name))?;
            let lc_field = mir_store
                .fields
                .iter()
                .find(|f| f.lifecycle.is_some())
                .ok_or_else(|| {
                    format!(
                        "state store '{}' has no lifecycle (state_machine) field",
                        store.name
                    )
                })?;
            let lc = lc_field.lifecycle.as_ref().unwrap();
            let initial = json_symbol_or_str(&lc_field.value).ok_or_else(|| {
                format!(
                    "lifecycle field '{}.{}' does not have a literal initial state",
                    store.name, lc_field.name
                )
            })?;
            let enum_def = find_enum(artifact, &lc_field.type_name).ok_or_else(|| {
                format!(
                    "enum '{}' for lifecycle field not found",
                    lc_field.type_name
                )
            })?;
            let states = enum_def.members.clone();
            let terminals: BTreeSet<String> = lc.terminals.iter().cloned().collect();
            let mut machine_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (from, to) in &lc.transitions {
                machine_edges
                    .entry(from.clone())
                    .or_default()
                    .insert(to.clone());
            }

            // Collect actual transitions realized by mutations/tasks on this store.
            let mut active_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            let store_fns: Vec<&MirFunction> = artifact
                .mir
                .functions
                .iter()
                .filter(|f| f.store.as_deref() == Some(store.name.as_str()))
                .collect();
            for f in &store_fns {
                let targets =
                    collect_literal_field_writes(f, &artifact.mir.functions, &lc_field.name);
                if targets.is_empty() {
                    continue;
                }
                let allowed_from: Vec<String> = f
                    .from_states
                    .get(&lc_field.name)
                    .cloned()
                    .unwrap_or_else(|| states.clone());
                for from in &allowed_from {
                    for to in &targets {
                        if machine_edges
                            .get(from)
                            .is_some_and(|nexts| nexts.contains(to))
                        {
                            active_edges
                                .entry(from.clone())
                                .or_default()
                                .insert(to.clone());
                        }
                    }
                }
            }

            Ok(LifecycleGraph {
                field_name: lc_field.name.clone(),
                initial,
                states,
                terminals,
                machine_edges,
                active_edges,
            })
        }
        TargetKind::Executable(exec, _) => Err(format!(
            "lifecycle clause requires a state store or state_machine target, found executable '{}'",
            exec.name
        )),
        TargetKind::Struct(st) => Err(format!(
            "lifecycle clause requires a state store or state_machine target, found struct '{}'",
            st.name
        )),
    }
}

fn json_symbol_or_str(v: &JsonValue) -> Option<String> {
    if let Some(s) = v.as_str() {
        if !s.starts_with('$') {
            return Some(s.to_string());
        }
        return None;
    }
    v.as_object()
        .and_then(|o| o.get("$symbol"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

fn find_enum<'a>(artifact: &'a CompilationArtifact, name: &str) -> Option<&'a EnumDef> {
    artifact.ast.definitions.iter().find_map(|def| match def {
        Definition::Enum(e) if e.name == name => Some(e),
        _ => None,
    })
}

fn collect_literal_field_writes(
    root: &MirFunction,
    all_fns: &[MirFunction],
    field_name: &str,
) -> BTreeSet<String> {
    let by_name: HashMap<&str, &MirFunction> =
        all_fns.iter().map(|f| (f.name.as_str(), f)).collect();
    let mut visited = HashSet::new();
    let mut stack = vec![root.name.as_str()];
    let mut writes = BTreeSet::new();
    while let Some(name) = stack.pop() {
        if !visited.insert(name) {
            continue;
        }
        let Some(f) = by_name.get(name) else { continue };
        for block in &f.blocks {
            for inst in &block.instructions {
                match inst {
                    MirInst::Call {
                        module, op, args, ..
                    } => {
                        if module.as_deref() == Some("core") && op == "set_fields" {
                            if let Some(val) = args
                                .get("fields")
                                .and_then(JsonValue::as_object)
                                .and_then(|o| o.get(field_name))
                                .and_then(json_symbol_or_str)
                            {
                                writes.insert(val);
                            }
                        } else if module
                            .as_deref()
                            .is_some_and(|m| m.eq_ignore_ascii_case("call"))
                        {
                            stack.push(op.as_str());
                        }
                    }
                    MirInst::BranchCall {
                        then_target,
                        else_target,
                        ..
                    } => {
                        stack.push(then_target.as_str());
                        if let Some(et) = else_target {
                            stack.push(et.as_str());
                        }
                    }
                    MirInst::MatchCall {
                        cases,
                        default_target,
                        ..
                    } => {
                        let mut targets = Vec::new();
                        for c in cases {
                            collect_flat_match_targets(&c.then_target, &mut targets);
                        }
                        collect_flat_match_targets(default_target, &mut targets);
                        stack.extend(targets);
                    }
                    _ => {}
                }
            }
        }
    }
    writes
}

fn bfs_path(
    edges: &BTreeMap<String, BTreeSet<String>>,
    start: &str,
    goal: &str,
    require_nonempty: bool,
) -> Option<Vec<String>> {
    if !require_nonempty && start == goal {
        return Some(vec![start.to_string()]);
    }
    let mut queue: VecDeque<Vec<String>> = VecDeque::new();
    let mut visited: HashSet<String> = HashSet::new();
    if let Some(nexts) = edges.get(start) {
        for next in nexts {
            if next == goal {
                return Some(vec![start.to_string(), next.clone()]);
            }
            if visited.insert(next.clone()) {
                queue.push_back(vec![start.to_string(), next.clone()]);
            }
        }
    }
    while let Some(path) = queue.pop_front() {
        let last = path.last().unwrap();
        if let Some(nexts) = edges.get(last) {
            for next in nexts {
                if next == goal {
                    let mut full = path.clone();
                    full.push(next.clone());
                    return Some(full);
                }
                if visited.insert(next.clone()) {
                    let mut full = path.clone();
                    full.push(next.clone());
                    queue.push_back(full);
                }
            }
        }
    }
    None
}

fn verify_reachable(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
    state: &str,
) -> ClauseReport {
    let label = format!("reachable {state}");
    let graph = match extract_lifecycle_graph(artifact, target) {
        Ok(g) => g,
        Err(reason) => {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Error { reason },
            };
        }
    };
    if !graph.states.iter().any(|s| s == state) {
        return ClauseReport {
            clause: label,
            status: ClauseStatus::Error {
                reason: format!("state '{state}' is not a variant of '{}'", graph.field_name),
            },
        };
    }
    if let Some(path) = bfs_path(&graph.active_edges, &graph.initial, state, false) {
        ClauseReport {
            clause: label,
            status: ClauseStatus::Proved {
                detail: format!("witness path: {}", path.join(" -> ")),
            },
        }
    } else {
        ClauseReport {
            clause: label,
            status: ClauseStatus::Refuted {
                counterexample: format!(
                    "no transition path from initial state '{}' reaches '{}'",
                    graph.initial, state
                ),
            },
        }
    }
}

fn verify_never_transition(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
    from: &str,
    to: &str,
) -> ClauseReport {
    let label = format!("never {from} -> {to}");
    let graph = match extract_lifecycle_graph(artifact, target) {
        Ok(g) => g,
        Err(reason) => {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Error { reason },
            };
        }
    };
    for s in [from, to] {
        if !graph.states.iter().any(|st| st == s) {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Error {
                    reason: format!("state '{s}' is not a variant of '{}'", graph.field_name),
                },
            };
        }
    }
    if let Some(path) = bfs_path(&graph.active_edges, from, to, true) {
        ClauseReport {
            clause: label,
            status: ClauseStatus::Refuted {
                counterexample: format!("transition path exists: {}", path.join(" -> ")),
            },
        }
    } else {
        ClauseReport {
            clause: label,
            status: ClauseStatus::Proved {
                detail: format!("no path from '{from}' can ever reach '{to}'"),
            },
        }
    }
}

fn verify_no_dead_states(artifact: &CompilationArtifact, target: &TargetKind<'_>) -> ClauseReport {
    let label = "no_dead_states".to_string();
    let graph = match extract_lifecycle_graph(artifact, target) {
        Ok(g) => g,
        Err(reason) => {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Error { reason },
            };
        }
    };
    for state in &graph.states {
        if bfs_path(&graph.active_edges, &graph.initial, state, false).is_none() {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Refuted {
                    counterexample: format!(
                        "unreachable dead state '{state}' (not reachable from '{}')",
                        graph.initial
                    ),
                },
            };
        }
        let has_outgoing = graph
            .active_edges
            .get(state)
            .is_some_and(|nexts| !nexts.is_empty());
        if !graph.terminals.contains(state) && !has_outgoing {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Refuted {
                    counterexample: format!(
                        "non-terminal state '{state}' has no outgoing transitions (deadlock)"
                    ),
                },
            };
        }
    }
    ClauseReport {
        clause: label,
        status: ClauseStatus::Proved {
            detail: format!(
                "all {} state(s) are reachable and non-terminal states have outgoing edges",
                graph.states.len()
            ),
        },
    }
}

fn verify_all_transitions_valid(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
) -> ClauseReport {
    let label = "all_transitions_valid".to_string();
    let TargetKind::Store(store, _) = target else {
        return ClauseReport {
            clause: label,
            status: ClauseStatus::Error {
                reason: "all_transitions_valid requires a state store target".to_string(),
            },
        };
    };
    let graph = match extract_lifecycle_graph(artifact, target) {
        Ok(g) => g,
        Err(reason) => {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Error { reason },
            };
        }
    };

    let store_fns: Vec<&MirFunction> = artifact
        .mir
        .functions
        .iter()
        .filter(|f| f.store.as_deref() == Some(store.name.as_str()))
        .collect();

    let mut checked = 0usize;
    for f in store_fns {
        let writes = collect_literal_field_writes(f, &artifact.mir.functions, &graph.field_name);
        if writes.is_empty() {
            continue;
        }
        checked += 1;
        if let Some(from_states) = f.from_states.get(&graph.field_name)
            && from_states.is_empty()
        {
            return ClauseReport {
                clause: label,
                status: ClauseStatus::Refuted {
                    counterexample: format!(
                        "action '{}' has no legal pre-state for '{}' (always refused)",
                        f.name, graph.field_name
                    ),
                },
            };
        }
        for target_state in &writes {
            let has_edge = graph
                .machine_edges
                .values()
                .any(|nexts| nexts.contains(target_state));
            if !has_edge {
                return ClauseReport {
                    clause: label,
                    status: ClauseStatus::Refuted {
                        counterexample: format!(
                            "action '{}' transitions '{}' to '{}', which has no incoming state_machine edge",
                            f.name, graph.field_name, target_state
                        ),
                    },
                };
            }
        }
    }
    ClauseReport {
        clause: label,
        status: ClauseStatus::Proved {
            detail: format!(
                "verified {checked} transitioning action(s) on '{}'",
                store.name
            ),
        },
    }
}

// ── Engine 4: Pure-Rust Symbolic Interval + Relational Prover ─

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IntInterval {
    min: i128,
    max: i128,
}

impl IntInterval {
    fn exact(v: i128) -> Self {
        Self { min: v, max: v }
    }
    fn unbounded() -> Self {
        Self {
            min: INT_MIN,
            max: INT_MAX,
        }
    }
    fn is_empty(self) -> bool {
        self.min > self.max
    }
    fn intersect(self, other: Self) -> Self {
        Self {
            min: self.min.max(other.min),
            max: self.max.min(other.max),
        }
    }
    fn join(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }
    fn add(self, other: Self) -> Self {
        Self {
            min: self.min.saturating_add(other.min).max(INT_MIN),
            max: self.max.saturating_add(other.max).min(INT_MAX),
        }
    }
    fn sub(self, other: Self) -> Self {
        Self {
            min: self.min.saturating_sub(other.max).max(INT_MIN),
            max: self.max.saturating_sub(other.min).min(INT_MAX),
        }
    }
    fn neg(self) -> Self {
        Self {
            min: (-self.max).max(INT_MIN),
            max: (-self.min).min(INT_MAX),
        }
    }
    fn mul(self, other: Self) -> Self {
        let corners = [
            self.min.saturating_mul(other.min),
            self.min.saturating_mul(other.max),
            self.max.saturating_mul(other.min),
            self.max.saturating_mul(other.max),
        ];
        Self {
            min: (*corners.iter().min().unwrap()).max(INT_MIN),
            max: (*corners.iter().max().unwrap()).min(INT_MAX),
        }
    }
    fn div(self, other: Self) -> Option<Self> {
        if other.min <= 0 && other.max >= 0 {
            return None; // could divide by zero
        }
        let corners = [
            self.min / other.min,
            self.min / other.max,
            self.max / other.min,
            self.max / other.max,
        ];
        Some(Self {
            min: *corners.iter().min().unwrap(),
            max: *corners.iter().max().unwrap(),
        })
    }
    fn rem(self, other: Self) -> Option<Self> {
        if other.min <= 0 && other.max >= 0 {
            return None;
        }
        if self.min == self.max && other.min == other.max {
            let v = self.min % other.min;
            return Some(Self::exact(v));
        }
        let max_abs = other.min.abs().max(other.max.abs()) - 1;
        let lo = if self.min >= 0 { 0 } else { -max_abs };
        let hi = if self.max <= 0 { 0 } else { max_abs };
        Some(Self { min: lo, max: hi })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StrDom {
    Exact(String),
    NonEmpty,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SymVal {
    Int(IntInterval),
    Bool(Option<bool>),
    Str(StrDom),
    Enum(BTreeSet<String>),
    Null,
    Unknown(String),
}

impl SymVal {
    fn from_json(v: &JsonValue) -> Self {
        match v {
            JsonValue::Bool(b) => Self::Bool(Some(*b)),
            JsonValue::Number(n) => n
                .as_i64()
                .map(|i| Self::Int(IntInterval::exact(i as i128)))
                .unwrap_or_else(|| Self::Unknown("float literal".to_string())),
            JsonValue::String(s) => Self::Str(StrDom::Exact(s.clone())),
            JsonValue::Null => Self::Null,
            _ => Self::Unknown("complex literal".to_string()),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Int(iv) => iv.is_empty(),
            Self::Enum(set) => set.is_empty(),
            _ => false,
        }
    }

    fn as_exact_int(&self) -> Option<i128> {
        match self {
            Self::Int(iv) if iv.min == iv.max => Some(iv.min),
            _ => None,
        }
    }
}

/// Symbolic state carrying variable domains + affine difference constraints `a - b <= c`.
#[derive(Debug, Clone)]
struct SymEnv {
    vars: BTreeMap<String, SymVal>,
    /// Difference constraints: `(a, b) -> c` meaning `a - b <= c`.
    diffs: BTreeMap<(String, String), i128>,
    /// Optional linear expression alias: `var -> (lhs, op, rhs)` so `balance' = balance - amount`
    /// can consult `diffs` like `amount - balance <= 0`!
    linear_defs: BTreeMap<String, (String, BinaryOp, String)>,
    unsat: bool,
}

impl SymEnv {
    fn new() -> Self {
        Self {
            vars: BTreeMap::new(),
            diffs: BTreeMap::new(),
            linear_defs: BTreeMap::new(),
            unsat: false,
        }
    }

    fn set(&mut self, name: impl Into<String>, val: SymVal) {
        if val.is_empty() {
            self.unsat = true;
        }
        let key = name.into();
        // Invalidate stale diff constraints mentioning `key` when reassigned.
        self.diffs.retain(|(a, b), _| a != &key && b != &key);
        self.linear_defs.remove(&key);
        self.vars.insert(key, val);
    }

    fn add_diff(&mut self, a: &str, b: &str, c: i128) {
        if a == b {
            if c < 0 {
                self.unsat = true;
            }
            return;
        }
        let key = (a.to_string(), b.to_string());
        let tightened = self.diffs.get(&key).map_or(c, |&old| old.min(c));
        self.diffs.insert(key, tightened);
        // Check contradiction with reverse constraint `b - a <= d` => `c + d < 0`.
        if let Some(&rev) = self.diffs.get(&(b.to_string(), a.to_string()))
            && tightened.saturating_add(rev) < 0
        {
            self.unsat = true;
        }
        // Propagate bounds between a and b: a <= b + c and b >= a - c.
        if let (Some(SymVal::Int(ia)), Some(SymVal::Int(ib))) =
            (self.vars.get(a).cloned(), self.vars.get(b).cloned())
        {
            let new_a = ia.intersect(IntInterval {
                min: INT_MIN,
                max: ib.max.saturating_add(tightened).min(INT_MAX),
            });
            let new_b = ib.intersect(IntInterval {
                min: ia.min.saturating_sub(tightened).max(INT_MIN),
                max: INT_MAX,
            });
            if new_a.is_empty() || new_b.is_empty() {
                self.unsat = true;
            }
            self.vars.insert(a.to_string(), SymVal::Int(new_a));
            self.vars.insert(b.to_string(), SymVal::Int(new_b));
        }
    }

    /// Check whether `a - b <= c` is entailed by intervals or difference constraints.
    fn entails_diff(&self, a: &str, b: &str, c: i128) -> Option<bool> {
        if a == b {
            return Some(0 <= c);
        }
        if let Some(&bound) = self.diffs.get(&(a.to_string(), b.to_string()))
            && bound <= c
        {
            return Some(true);
        }
        if let Some(&rev) = self.diffs.get(&(b.to_string(), a.to_string()))
            && -rev > c
        {
            return Some(false);
        }
        if let (Some(SymVal::Int(ia)), Some(SymVal::Int(ib))) = (self.vars.get(a), self.vars.get(b))
        {
            if ia.max.saturating_sub(ib.min) <= c {
                return Some(true);
            }
            if ia.min.saturating_sub(ib.max) > c {
                return Some(false);
            }
        }
        None
    }

    fn get(&self, name: &str) -> Option<&SymVal> {
        self.vars.get(name)
    }
}

/// Convert a `ProofExpr` into a normalized `Value` (except top-level `Implies` handled specially).
fn proof_expr_to_value(expr: &ProofExpr) -> Value {
    match expr {
        ProofExpr::Value(v) => v.clone(),
        ProofExpr::Implies(a, b) => Value::Expr(Box::new(ValueExpr::Binary(
            BinaryOp::Or,
            Value::Expr(Box::new(ValueExpr::Unary(
                UnaryOp::Not,
                proof_expr_to_value(a),
            ))),
            proof_expr_to_value(b),
        ))),
        ProofExpr::Unary { op, expr } => {
            Value::Expr(Box::new(ValueExpr::Unary(*op, proof_expr_to_value(expr))))
        }
        ProofExpr::Binary { op, left, right } => Value::Expr(Box::new(ValueExpr::Binary(
            *op,
            proof_expr_to_value(left),
            proof_expr_to_value(right),
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Truth {
    AlwaysTrue,
    AlwaysFalse,
    Unknown(Option<String>),
}

/// Check a `ProofExpr` under `env`, handling `a => b` with explicit assumption narrowing!
fn check_proof_expr(env: &SymEnv, expr: &ProofExpr, enums: &HashSet<String>) -> Truth {
    if env.unsat {
        return Truth::AlwaysTrue;
    }
    match expr {
        ProofExpr::Implies(ante, cons) => {
            let narrowed = assume_proof_expr(env, ante, true, enums);
            if narrowed.unsat {
                Truth::AlwaysTrue
            } else {
                check_proof_expr(&narrowed, cons, enums)
            }
        }
        ProofExpr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            let l = check_proof_expr(env, left, enums);
            let r = check_proof_expr(env, right, enums);
            match (l, r) {
                (Truth::AlwaysTrue, Truth::AlwaysTrue) => Truth::AlwaysTrue,
                (Truth::AlwaysFalse, _) | (_, Truth::AlwaysFalse) => Truth::AlwaysFalse,
                (Truth::Unknown(m), _) | (_, Truth::Unknown(m)) => Truth::Unknown(m),
            }
        }
        _ => {
            let val = proof_expr_to_value(expr);
            eval_bool_value(env, &val, enums)
        }
    }
}

fn assume_proof_expr(
    env: &SymEnv,
    expr: &ProofExpr,
    truth: bool,
    enums: &HashSet<String>,
) -> SymEnv {
    let val = proof_expr_to_value(expr);
    assume_value(env, &val, truth, enums)
}

fn var_name_of_value(val: &Value, enums: &HashSet<String>) -> Option<String> {
    match val {
        Value::Variable(v) => Some(v.strip_prefix("state.").unwrap_or(v).to_string()),
        Value::Symbol(s) if !enums.contains(s) => Some(s.clone()),
        Value::Path(path) => Some(path.clone()),
        _ => None,
    }
}

fn eval_sym_value(env: &SymEnv, val: &Value, enums: &HashSet<String>) -> SymVal {
    match val {
        Value::Int(i) => SymVal::Int(IntInterval::exact(*i as i128)),
        Value::Bool(b) => SymVal::Bool(Some(*b)),
        Value::String(s) => SymVal::Str(StrDom::Exact(s.clone())),
        Value::Null => SymVal::Null,
        Value::Float(_) => SymVal::Unknown("floating-point arithmetic".to_string()),
        Value::Variable(v) => {
            let key = v.strip_prefix("state.").unwrap_or(v);
            env.get(key)
                .cloned()
                .unwrap_or_else(|| SymVal::Unknown(format!("unbound variable '${v}'")))
        }
        Value::Symbol(s) => {
            if let Some(v) = env.get(s) {
                v.clone()
            } else if enums.contains(s) {
                let mut set = BTreeSet::new();
                set.insert(s.clone());
                SymVal::Enum(set)
            } else {
                // Treat unknown capitalized symbols as literal enum/tag values
                let mut set = BTreeSet::new();
                set.insert(s.clone());
                SymVal::Enum(set)
            }
        }
        Value::Path(key) => env
            .get(key)
            .cloned()
            .unwrap_or_else(|| SymVal::Unknown(format!("unbound path '{key}'"))),
        Value::Expr(expr) => eval_sym_value_expr(env, expr, enums),
        _ => SymVal::Unknown("non-scalar expression".to_string()),
    }
}

fn eval_sym_value_expr(env: &SymEnv, expr: &ValueExpr, enums: &HashSet<String>) -> SymVal {
    match expr {
        ValueExpr::Unary(op, expr) => {
            let v = eval_sym_value(env, expr, enums);
            match (op, v) {
                (UnaryOp::Neg, SymVal::Int(iv)) => SymVal::Int(iv.neg()),
                (UnaryOp::Not, SymVal::Bool(Some(b))) => SymVal::Bool(Some(!b)),
                (UnaryOp::Not, SymVal::Bool(None)) => SymVal::Bool(None),
                (_, SymVal::Unknown(u)) => SymVal::Unknown(u),
                _ => SymVal::Unknown("unary type mismatch".to_string()),
            }
        }
        ValueExpr::Binary(op, left, right) => {
            // Check relational shortcut for `a - b` when `a >= b` or `b <= a` is known!
            if *op == BinaryOp::Sub
                && let (Some(la), Some(rb)) = (
                    var_name_of_value(left, enums),
                    var_name_of_value(right, enums),
                )
            {
                let base_iv = match (
                    eval_sym_value(env, left, enums),
                    eval_sym_value(env, right, enums),
                ) {
                    (SymVal::Int(a), SymVal::Int(b)) => a.sub(b),
                    (SymVal::Unknown(u), _) | (_, SymVal::Unknown(u)) => {
                        return SymVal::Unknown(u);
                    }
                    _ => return SymVal::Unknown("arithmetic type mismatch".to_string()),
                };
                // If `rb - la <= c` (i.e. `la - rb >= -c`), tighten min to `-c`!
                let mut iv = base_iv;
                if let Some(&c) = env.diffs.get(&(rb.clone(), la.clone())) {
                    iv = iv.intersect(IntInterval {
                        min: (-c).max(INT_MIN),
                        max: INT_MAX,
                    });
                }
                if let Some(&c) = env.diffs.get(&(la, rb)) {
                    iv = iv.intersect(IntInterval {
                        min: INT_MIN,
                        max: c.min(INT_MAX),
                    });
                }
                return SymVal::Int(iv);
            }

            if matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
                    | BinaryOp::And
                    | BinaryOp::Or
            ) {
                return match eval_bool_value(env, &Value::Expr(Box::new(expr.clone())), enums) {
                    Truth::AlwaysTrue => SymVal::Bool(Some(true)),
                    Truth::AlwaysFalse => SymVal::Bool(Some(false)),
                    Truth::Unknown(_) => SymVal::Bool(None),
                };
            }

            let lv = eval_sym_value(env, left, enums);
            let rv = eval_sym_value(env, right, enums);
            match (op, lv, rv) {
                (BinaryOp::Add, SymVal::Int(a), SymVal::Int(b)) => SymVal::Int(a.add(b)),
                (BinaryOp::Sub, SymVal::Int(a), SymVal::Int(b)) => SymVal::Int(a.sub(b)),
                (BinaryOp::Mul, SymVal::Int(a), SymVal::Int(b)) => SymVal::Int(a.mul(b)),
                (BinaryOp::Div, SymVal::Int(a), SymVal::Int(b)) => a
                    .div(b)
                    .map(SymVal::Int)
                    .unwrap_or_else(|| SymVal::Unknown("possible division by zero".to_string())),
                (BinaryOp::Rem, SymVal::Int(a), SymVal::Int(b)) => a
                    .rem(b)
                    .map(SymVal::Int)
                    .unwrap_or_else(|| SymVal::Unknown("possible modulo by zero".to_string())),
                (_, SymVal::Unknown(u), _) | (_, _, SymVal::Unknown(u)) => SymVal::Unknown(u),
                _ => SymVal::Unknown("unsupported binary operation".to_string()),
            }
        }
        ValueExpr::If(cond, then_expr, else_expr) => {
            let t_env = assume_value(env, cond, true, enums);
            let e_env = assume_value(env, cond, false, enums);
            match (t_env.unsat, e_env.unsat) {
                (true, true) => SymVal::Unknown("unreachable if".to_string()),
                (false, true) => eval_sym_value(&t_env, then_expr, enums),
                (true, false) => eval_sym_value(&e_env, else_expr, enums),
                (false, false) => {
                    let tv = eval_sym_value(&t_env, then_expr, enums);
                    let ev = eval_sym_value(&e_env, else_expr, enums);
                    join_sym_val(&tv, &ev)
                }
            }
        }
    }
}

fn join_sym_val(a: &SymVal, b: &SymVal) -> SymVal {
    match (a, b) {
        (SymVal::Int(x), SymVal::Int(y)) => SymVal::Int(x.join(*y)),
        (SymVal::Bool(x), SymVal::Bool(y)) if x == y => SymVal::Bool(*x),
        (SymVal::Bool(_), SymVal::Bool(_)) => SymVal::Bool(None),
        (SymVal::Enum(x), SymVal::Enum(y)) => {
            let mut u = x.clone();
            u.extend(y.iter().cloned());
            SymVal::Enum(u)
        }
        (SymVal::Str(StrDom::Exact(x)), SymVal::Str(StrDom::Exact(y))) => {
            if x == y {
                SymVal::Str(StrDom::Exact(x.clone()))
            } else if !x.is_empty() && !y.is_empty() {
                SymVal::Str(StrDom::NonEmpty)
            } else {
                SymVal::Str(StrDom::Any)
            }
        }
        (SymVal::Str(StrDom::Exact(x)), SymVal::Str(StrDom::NonEmpty))
        | (SymVal::Str(StrDom::NonEmpty), SymVal::Str(StrDom::Exact(x)))
            if !x.is_empty() =>
        {
            SymVal::Str(StrDom::NonEmpty)
        }
        (SymVal::Str(StrDom::NonEmpty), SymVal::Str(StrDom::NonEmpty)) => {
            SymVal::Str(StrDom::NonEmpty)
        }
        (SymVal::Str(_), SymVal::Str(_)) => SymVal::Str(StrDom::Any),
        (SymVal::Null, SymVal::Null) => SymVal::Null,
        (SymVal::Unknown(u), _) | (_, SymVal::Unknown(u)) => SymVal::Unknown(u.clone()),
        _ => SymVal::Unknown("incompatible branch types".to_string()),
    }
}

fn eval_bool_value(env: &SymEnv, val: &Value, enums: &HashSet<String>) -> Truth {
    match val {
        Value::Bool(true) => Truth::AlwaysTrue,
        Value::Bool(false) => Truth::AlwaysFalse,
        Value::Expr(expr) => match expr.as_ref() {
            ValueExpr::Unary(UnaryOp::Not, inner) => match eval_bool_value(env, inner, enums) {
                Truth::AlwaysTrue => Truth::AlwaysFalse,
                Truth::AlwaysFalse => Truth::AlwaysTrue,
                Truth::Unknown(u) => Truth::Unknown(u),
            },
            ValueExpr::Binary(BinaryOp::And, left, right) => match (
                eval_bool_value(env, left, enums),
                eval_bool_value(env, right, enums),
            ) {
                (Truth::AlwaysTrue, Truth::AlwaysTrue) => Truth::AlwaysTrue,
                (Truth::AlwaysFalse, _) | (_, Truth::AlwaysFalse) => Truth::AlwaysFalse,
                (Truth::Unknown(u), _) | (_, Truth::Unknown(u)) => Truth::Unknown(u),
            },
            ValueExpr::Binary(BinaryOp::Or, left, right) => match (
                eval_bool_value(env, left, enums),
                eval_bool_value(env, right, enums),
            ) {
                (Truth::AlwaysTrue, _) | (_, Truth::AlwaysTrue) => Truth::AlwaysTrue,
                (Truth::AlwaysFalse, Truth::AlwaysFalse) => Truth::AlwaysFalse,
                (Truth::Unknown(u), _) | (_, Truth::Unknown(u)) => Truth::Unknown(u),
            },
            ValueExpr::Binary(op, left, right)
                if matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                ) =>
            {
                // First check relational difference constraints when both sides are variables!
                if let (Some(la), Some(rb)) = (
                    var_name_of_value(left, enums),
                    var_name_of_value(right, enums),
                ) {
                    let rel = match op {
                        BinaryOp::Le => env.entails_diff(&la, &rb, 0),
                        BinaryOp::Lt => env.entails_diff(&la, &rb, -1),
                        BinaryOp::Ge => env.entails_diff(&rb, &la, 0),
                        BinaryOp::Gt => env.entails_diff(&rb, &la, -1),
                        BinaryOp::Eq => {
                            match (env.entails_diff(&la, &rb, 0), env.entails_diff(&rb, &la, 0)) {
                                (Some(true), Some(true)) => Some(true),
                                (Some(false), _) | (_, Some(false)) => Some(false),
                                _ => None,
                            }
                        }
                        BinaryOp::Ne => match (
                            env.entails_diff(&la, &rb, -1),
                            env.entails_diff(&rb, &la, -1),
                        ) {
                            (Some(true), _) | (_, Some(true)) => Some(true),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(b) = rel {
                        return if b {
                            Truth::AlwaysTrue
                        } else {
                            Truth::AlwaysFalse
                        };
                    }
                }

                let lv = eval_sym_value(env, left, enums);
                let rv = eval_sym_value(env, right, enums);
                eval_sym_cmp(*op, &lv, &rv)
            }
            _ => match eval_sym_value(env, val, enums) {
                SymVal::Bool(Some(true)) => Truth::AlwaysTrue,
                SymVal::Bool(Some(false)) => Truth::AlwaysFalse,
                SymVal::Unknown(u) => Truth::Unknown(Some(u)),
                _ => Truth::Unknown(None),
            },
        },
        _ => match eval_sym_value(env, val, enums) {
            SymVal::Bool(Some(true)) => Truth::AlwaysTrue,
            SymVal::Bool(Some(false)) => Truth::AlwaysFalse,
            SymVal::Unknown(u) => Truth::Unknown(Some(u)),
            _ => Truth::Unknown(None),
        },
    }
}

fn eval_sym_cmp(op: BinaryOp, lv: &SymVal, rv: &SymVal) -> Truth {
    match (lv, rv) {
        (SymVal::Unknown(u), _) | (_, SymVal::Unknown(u)) => Truth::Unknown(Some(u.clone())),
        (SymVal::Int(a), SymVal::Int(b)) => match op {
            BinaryOp::Lt => {
                if a.max < b.min {
                    Truth::AlwaysTrue
                } else if a.min >= b.max {
                    Truth::AlwaysFalse
                } else {
                    Truth::Unknown(None)
                }
            }
            BinaryOp::Le => {
                if a.max <= b.min {
                    Truth::AlwaysTrue
                } else if a.min > b.max {
                    Truth::AlwaysFalse
                } else {
                    Truth::Unknown(None)
                }
            }
            BinaryOp::Gt => eval_sym_cmp(BinaryOp::Lt, rv, lv),
            BinaryOp::Ge => eval_sym_cmp(BinaryOp::Le, rv, lv),
            BinaryOp::Eq => {
                if a.min == a.max && b.min == b.max && a.min == b.min {
                    Truth::AlwaysTrue
                } else if a.max < b.min || b.max < a.min {
                    Truth::AlwaysFalse
                } else {
                    Truth::Unknown(None)
                }
            }
            BinaryOp::Ne => match eval_sym_cmp(BinaryOp::Eq, lv, rv) {
                Truth::AlwaysTrue => Truth::AlwaysFalse,
                Truth::AlwaysFalse => Truth::AlwaysTrue,
                Truth::Unknown(u) => Truth::Unknown(u),
            },
            _ => Truth::Unknown(None),
        },
        (SymVal::Bool(a), SymVal::Bool(b)) => match (op, a, b) {
            (BinaryOp::Eq, Some(x), Some(y)) => {
                if x == y {
                    Truth::AlwaysTrue
                } else {
                    Truth::AlwaysFalse
                }
            }
            (BinaryOp::Ne, Some(x), Some(y)) => {
                if x != y {
                    Truth::AlwaysTrue
                } else {
                    Truth::AlwaysFalse
                }
            }
            _ => Truth::Unknown(None),
        },
        (SymVal::Enum(a), SymVal::Enum(b)) => {
            let disjoint = a.is_disjoint(b);
            let same_singleton = a.len() == 1 && b.len() == 1 && a == b;
            match op {
                BinaryOp::Eq => {
                    if same_singleton {
                        Truth::AlwaysTrue
                    } else if disjoint {
                        Truth::AlwaysFalse
                    } else {
                        Truth::Unknown(None)
                    }
                }
                BinaryOp::Ne => {
                    if disjoint {
                        Truth::AlwaysTrue
                    } else if same_singleton {
                        Truth::AlwaysFalse
                    } else {
                        Truth::Unknown(None)
                    }
                }
                _ => Truth::Unknown(None),
            }
        }
        (SymVal::Str(a), SymVal::Str(b)) => match (op, a, b) {
            (BinaryOp::Eq, StrDom::Exact(x), StrDom::Exact(y)) => {
                if x == y {
                    Truth::AlwaysTrue
                } else {
                    Truth::AlwaysFalse
                }
            }
            (BinaryOp::Ne, StrDom::Exact(x), StrDom::Exact(y)) => {
                if x != y {
                    Truth::AlwaysTrue
                } else {
                    Truth::AlwaysFalse
                }
            }
            (BinaryOp::Ne, StrDom::NonEmpty, StrDom::Exact(y))
            | (BinaryOp::Ne, StrDom::Exact(y), StrDom::NonEmpty)
                if y.is_empty() =>
            {
                Truth::AlwaysTrue
            }
            (BinaryOp::Eq, StrDom::NonEmpty, StrDom::Exact(y))
            | (BinaryOp::Eq, StrDom::Exact(y), StrDom::NonEmpty)
                if y.is_empty() =>
            {
                Truth::AlwaysFalse
            }
            _ => Truth::Unknown(None),
        },
        // Enum compared to String literal (runtime represents enum variants as strings)
        (SymVal::Enum(a), SymVal::Str(StrDom::Exact(s)))
        | (SymVal::Str(StrDom::Exact(s)), SymVal::Enum(a)) => {
            let mut b = BTreeSet::new();
            b.insert(s.clone());
            eval_sym_cmp(op, &SymVal::Enum(a.clone()), &SymVal::Enum(b))
        }
        _ => Truth::Unknown(None),
    }
}

/// Narrow `env` by assuming `val == truth`.
fn assume_value(env: &SymEnv, val: &Value, truth: bool, enums: &HashSet<String>) -> SymEnv {
    let mut out = env.clone();
    if out.unsat {
        return out;
    }
    match val {
        Value::Bool(b) => {
            if *b != truth {
                out.unsat = true;
            }
        }
        Value::Expr(expr) => match expr.as_ref() {
            ValueExpr::Unary(UnaryOp::Not, inner) => {
                return assume_value(env, inner, !truth, enums);
            }
            ValueExpr::Binary(BinaryOp::And, left, right) if truth => {
                out = assume_value(&out, left, true, enums);
                out = assume_value(&out, right, true, enums);
            }
            ValueExpr::Binary(BinaryOp::Or, left, right) if !truth => {
                out = assume_value(&out, left, false, enums);
                out = assume_value(&out, right, false, enums);
            }
            ValueExpr::Binary(op, left, right)
                if matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                ) =>
            {
                let eff_op = if truth { *op } else { negate_cmp(*op) };
                apply_cmp_assumption(&mut out, eff_op, left, right, enums);
            }
            _ => {}
        },
        _ => {
            if let Some(name) = var_name_of_value(val, enums)
                && matches!(out.get(&name), Some(SymVal::Bool(_)))
            {
                if let Some(SymVal::Bool(Some(existing))) = out.get(&name)
                    && *existing != truth
                {
                    out.unsat = true;
                }
                out.vars.insert(name, SymVal::Bool(Some(truth)));
            }
        }
    }
    out
}

fn negate_cmp(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Eq => BinaryOp::Ne,
        BinaryOp::Ne => BinaryOp::Eq,
        BinaryOp::Lt => BinaryOp::Ge,
        BinaryOp::Le => BinaryOp::Gt,
        BinaryOp::Gt => BinaryOp::Le,
        BinaryOp::Ge => BinaryOp::Lt,
        other => other,
    }
}

fn apply_cmp_assumption(
    env: &mut SymEnv,
    op: BinaryOp,
    left: &Value,
    right: &Value,
    enums: &HashSet<String>,
) {
    // 1. Both variables -> add difference constraint
    if let (Some(la), Some(rb)) = (
        var_name_of_value(left, enums),
        var_name_of_value(right, enums),
    ) {
        match op {
            BinaryOp::Le => env.add_diff(&la, &rb, 0),
            BinaryOp::Lt => env.add_diff(&la, &rb, -1),
            BinaryOp::Ge => env.add_diff(&rb, &la, 0),
            BinaryOp::Gt => env.add_diff(&rb, &la, -1),
            BinaryOp::Eq => {
                env.add_diff(&la, &rb, 0);
                env.add_diff(&rb, &la, 0);
            }
            BinaryOp::Ne => {}
            _ => {}
        }
        return;
    }

    // 2. Variable compared against constant/symbolic value
    if let Some(name) = var_name_of_value(left, enums) {
        let rv = eval_sym_value(env, right, enums);
        narrow_var_against_val(env, &name, op, &rv);
    } else if let Some(name) = var_name_of_value(right, enums) {
        let lv = eval_sym_value(env, left, enums);
        narrow_var_against_val(env, &name, flip_cmp(op), &lv);
    }
}

fn flip_cmp(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Le => BinaryOp::Ge,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Ge => BinaryOp::Le,
        other => other,
    }
}

fn narrow_var_against_val(env: &mut SymEnv, name: &str, op: BinaryOp, rv: &SymVal) {
    let Some(cur) = env.get(name).cloned() else {
        return;
    };
    match (cur, rv) {
        (SymVal::Int(a), SymVal::Int(b)) => {
            let next = match op {
                BinaryOp::Lt => a.intersect(IntInterval {
                    min: INT_MIN,
                    max: b.max.saturating_sub(1),
                }),
                BinaryOp::Le => a.intersect(IntInterval {
                    min: INT_MIN,
                    max: b.max,
                }),
                BinaryOp::Gt => a.intersect(IntInterval {
                    min: b.min.saturating_add(1),
                    max: INT_MAX,
                }),
                BinaryOp::Ge => a.intersect(IntInterval {
                    min: b.min,
                    max: INT_MAX,
                }),
                BinaryOp::Eq => a.intersect(*b),
                BinaryOp::Ne if b.min == b.max => {
                    if a.min == b.min && a.max == b.max {
                        IntInterval { min: 1, max: 0 }
                    } else if a.min == b.min {
                        IntInterval {
                            min: a.min + 1,
                            max: a.max,
                        }
                    } else if a.max == b.max {
                        IntInterval {
                            min: a.min,
                            max: a.max - 1,
                        }
                    } else {
                        a
                    }
                }
                _ => a,
            };
            if next.is_empty() {
                env.unsat = true;
            }
            env.vars.insert(name.to_string(), SymVal::Int(next));
        }
        (SymVal::Bool(cur_b), SymVal::Bool(Some(target_b))) => {
            let want = match op {
                BinaryOp::Eq => Some(*target_b),
                BinaryOp::Ne => Some(!*target_b),
                _ => None,
            };
            if let Some(w) = want {
                if let Some(existing) = cur_b
                    && existing != w
                {
                    env.unsat = true;
                }
                env.vars.insert(name.to_string(), SymVal::Bool(Some(w)));
            }
        }
        (SymVal::Enum(mut set), SymVal::Enum(rhs)) => {
            match op {
                BinaryOp::Eq => set.retain(|s| rhs.contains(s)),
                BinaryOp::Ne if rhs.len() == 1 => set.retain(|s| !rhs.contains(s)),
                _ => {}
            }
            if set.is_empty() {
                env.unsat = true;
            }
            env.vars.insert(name.to_string(), SymVal::Enum(set));
        }
        (SymVal::Enum(mut set), SymVal::Str(StrDom::Exact(s))) => {
            match op {
                BinaryOp::Eq => set.retain(|x| x == s),
                BinaryOp::Ne => set.retain(|x| x != s),
                _ => {}
            }
            if set.is_empty() {
                env.unsat = true;
            }
            env.vars.insert(name.to_string(), SymVal::Enum(set));
        }
        (SymVal::Str(cur_s), SymVal::Str(StrDom::Exact(rhs))) => match op {
            BinaryOp::Eq => {
                if let StrDom::Exact(existing) = &cur_s
                    && existing != rhs
                {
                    env.unsat = true;
                }
                if cur_s == StrDom::NonEmpty && rhs.is_empty() {
                    env.unsat = true;
                }
                env.vars
                    .insert(name.to_string(), SymVal::Str(StrDom::Exact(rhs.clone())));
            }
            BinaryOp::Ne if rhs.is_empty() => {
                if cur_s == StrDom::Exact(String::new()) {
                    env.unsat = true;
                } else if cur_s == StrDom::Any {
                    env.vars
                        .insert(name.to_string(), SymVal::Str(StrDom::NonEmpty));
                }
            }
            _ => {}
        },
        _ => {}
    }
}

fn sym_val_for_type(artifact: &CompilationArtifact, type_ref: &crate::ast::TypeRef) -> SymVal {
    use crate::ast::{ScalarKind, TypeRef};
    match type_ref {
        TypeRef::Scalar(ScalarKind::Int, _) => SymVal::Int(IntInterval::unbounded()),
        TypeRef::Scalar(ScalarKind::Bool, _) => SymVal::Bool(None),
        TypeRef::Scalar(ScalarKind::String, _) => SymVal::Str(StrDom::Any),
        TypeRef::Named(name, _) => {
            if let Some(en) = find_enum(artifact, name) {
                SymVal::Enum(en.members.iter().cloned().collect())
            } else {
                SymVal::Unknown(format!("value of type '{name}'"))
            }
        }
        _ => SymVal::Unknown("unconstrained type".to_string()),
    }
}

fn collect_all_enum_variants(artifact: &CompilationArtifact) -> HashSet<String> {
    let mut out = HashSet::new();
    for def in &artifact.ast.definitions {
        if let Definition::Enum(e) = def {
            out.extend(e.members.iter().cloned());
        }
    }
    out
}

fn bind_param_into_env(
    artifact: &CompilationArtifact,
    env: &mut SymEnv,
    name: &str,
    type_ref: &crate::ast::TypeRef,
) {
    if let crate::ast::TypeRef::Named(st_name, _) = type_ref
        && let Some(st) = artifact.ast.definitions.iter().find_map(|d| match d {
            Definition::Struct(s) if s.name == *st_name => Some(s),
            _ => None,
        })
    {
        for field in &st.fields {
            env.set(
                format!("{name}.{}", field.name),
                sym_val_for_type(artifact, &field.type_ref),
            );
        }
        return;
    }
    env.set(name, sym_val_for_type(artifact, type_ref));
}

/// Execute a statement body symbolically, returning all normal-return `(env, Option<result_val>)` paths.
fn sym_exec_stmts(
    stmts: &[Stmt],
    env: SymEnv,
    enums: &HashSet<String>,
) -> Vec<(SymEnv, Option<SymVal>)> {
    if env.unsat {
        return Vec::new();
    }
    let mut active = vec![env];
    let mut returned = Vec::new();

    for stmt in stmts {
        let mut next_active = Vec::new();
        for cur in active {
            if cur.unsat {
                continue;
            }
            match stmt {
                Stmt::Let { name, expr, .. } => {
                    let paths = sym_eval_sexpr(expr, cur, enums);
                    for (mut p_env, val, rel_var) in paths {
                        p_env.set(name.clone(), val);
                        if let Some(src) = rel_var {
                            p_env.add_diff(name, &src, 0);
                            p_env.add_diff(&src, name, 0);
                        }
                        next_active.push(p_env);
                    }
                }
                Stmt::Assert { cond, .. } => {
                    let v = sexpr_to_value(cond);
                    if let Some(val) = v {
                        let narrowed = assume_value(&cur, &val, true, enums);
                        if !narrowed.unsat {
                            next_active.push(narrowed);
                        }
                    } else {
                        next_active.push(cur);
                    }
                }
                Stmt::Fail { .. } => {
                    // Fail exits the normal-return path (excluded from `ensures`).
                }
                Stmt::Return { expr, .. } => {
                    if let Some(e) = expr {
                        for (mut p_env, val, rel_var) in sym_eval_sexpr(e, cur, enums) {
                            p_env.set("result", val.clone());
                            if let Some(src) = rel_var {
                                p_env.add_diff("result", &src, 0);
                                p_env.add_diff(&src, "result", 0);
                            }
                            returned.push((p_env, Some(val)));
                        }
                    } else {
                        returned.push((cur, None));
                    }
                }
                Stmt::If {
                    cond,
                    then_body,
                    else_body,
                    ..
                } => {
                    let (t_env, e_env) = match cond {
                        Cond::Expr(ce) => {
                            if let Some(v) = sexpr_to_value(ce) {
                                (
                                    assume_value(&cur, &v, true, enums),
                                    assume_value(&cur, &v, false, enums),
                                )
                            } else {
                                (cur.clone(), cur.clone())
                            }
                        }
                        Cond::Is { .. } => (cur.clone(), cur.clone()),
                    };
                    if !t_env.unsat {
                        for (end_env, ret) in sym_exec_stmts(then_body, t_env, enums) {
                            if ret.is_some() {
                                returned.push((end_env, ret));
                            } else {
                                next_active.push(end_env);
                            }
                        }
                    }
                    if !e_env.unsat {
                        if let Some(eb) = else_body {
                            for (end_env, ret) in sym_exec_stmts(eb, e_env, enums) {
                                if ret.is_some() {
                                    returned.push((end_env, ret));
                                } else {
                                    next_active.push(end_env);
                                }
                            }
                        } else {
                            next_active.push(e_env);
                        }
                    }
                }
                Stmt::Match { arms, .. } => {
                    for arm in arms {
                        if let Some(b) = &arm.block {
                            for (end_env, ret) in sym_exec_stmts(b, cur.clone(), enums) {
                                if ret.is_some() {
                                    returned.push((end_env, ret));
                                } else {
                                    next_active.push(end_env);
                                }
                            }
                        } else {
                            next_active.push(cur.clone());
                        }
                    }
                }
                Stmt::Expr { expr, .. } => {
                    for (p_env, val, _) in sym_eval_sexpr(expr, cur, enums) {
                        let _ = val;
                        next_active.push(p_env);
                    }
                }
            }
        }
        active = next_active;
    }

    for env in active {
        returned.push((env, None));
    }
    returned
}

/// Evaluate an `SExpr` symbolically, splitting on `if` expressions for path precision!
fn sym_eval_sexpr(
    expr: &SExpr,
    env: SymEnv,
    enums: &HashSet<String>,
) -> Vec<(SymEnv, SymVal, Option<String>)> {
    match expr {
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            let (t_env, e_env) = if let Some(cv) = sexpr_to_value(cond) {
                (
                    assume_value(&env, &cv, true, enums),
                    assume_value(&env, &cv, false, enums),
                )
            } else {
                (env.clone(), env.clone())
            };
            let mut out = Vec::new();
            if !t_env.unsat {
                out.extend(sym_eval_sexpr(then_expr, t_env, enums));
            }
            if !e_env.unsat {
                out.extend(sym_eval_sexpr(else_expr, e_env, enums));
            }
            out
        }
        SExpr::Call { module, name, .. } => {
            let src = match module {
                Some(m) => format!("external capability '{m}.{name}'"),
                None => format!("call '{name}'"),
            };
            vec![(env, SymVal::Unknown(src), None)]
        }
        SExpr::Question(inner) => sym_eval_sexpr(inner, env, enums),
        _ => {
            if let Some(v) = sexpr_to_value(expr) {
                let rel = var_name_of_value(&v, enums);
                let sv = eval_sym_value(&env, &v, enums);
                vec![(env, sv, rel)]
            } else {
                vec![(env, SymVal::Unknown("complex expression".to_string()), None)]
            }
        }
    }
}

fn sexpr_to_value(expr: &SExpr) -> Option<Value> {
    match expr {
        SExpr::Value(v) => Some(v.clone()),
        SExpr::Name(n) => Some(Value::Symbol(n.clone())),
        SExpr::Field { base, field } => {
            let prefix = match sexpr_to_value(base)? {
                Value::Symbol(s) => s,
                Value::Path(p) => p,
                _ => return None,
            };
            Some(Value::Path(format!("{prefix}.{field}")))
        }
        SExpr::Unary(op, inner) => Some(Value::Expr(Box::new(ValueExpr::Unary(
            *op,
            sexpr_to_value(inner)?,
        )))),
        SExpr::Binary(op, l, r) => Some(Value::Expr(Box::new(ValueExpr::Binary(
            *op,
            sexpr_to_value(l)?,
            sexpr_to_value(r)?,
        )))),
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => Some(Value::Expr(Box::new(ValueExpr::If(
            sexpr_to_value(cond)?,
            sexpr_to_value(then_expr)?,
            sexpr_to_value(else_expr)?,
        )))),
        _ => None,
    }
}

/// Symbolically execute a MIR function (pipelines / store mutations) over `SymEnv`.
fn sym_exec_mir(
    artifact: &CompilationArtifact,
    func: &MirFunction,
    env: SymEnv,
    enums: &HashSet<String>,
) -> Vec<(SymEnv, Option<SymVal>)> {
    let mut paths = vec![(env, None)];
    let mir_by_name: HashMap<&str, &MirFunction> = artifact
        .mir
        .functions
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();

    for block in &func.blocks {
        for inst in &block.instructions {
            let mut next_paths = Vec::new();
            for (cur_env, cur_res) in paths {
                if cur_env.unsat {
                    continue;
                }
                match inst {
                    MirInst::Call {
                        module, op, args, ..
                    } => {
                        if module.as_deref() == Some("core") && op == "assert" {
                            if let Some(cond_val) = args.get("condition").and_then(json_to_value) {
                                let narrowed = assume_value(&cur_env, &cond_val, true, enums);
                                if !narrowed.unsat {
                                    next_paths.push((narrowed, cur_res));
                                }
                            } else {
                                next_paths.push((cur_env, cur_res));
                            }
                        } else if module.as_deref() == Some("core") && op == "value" {
                            if let Some(val_ast) = args.get("value").and_then(json_to_value) {
                                for (mut p_env, sv, rel) in
                                    sym_eval_value_split(&val_ast, cur_env, enums)
                                {
                                    p_env.set("result", sv.clone());
                                    if let Some(src) = rel {
                                        p_env.add_diff("result", &src, 0);
                                        p_env.add_diff(&src, "result", 0);
                                    }
                                    next_paths.push((p_env, Some(sv)));
                                }
                            } else {
                                next_paths.push((cur_env, cur_res));
                            }
                        } else if module.as_deref() == Some("core") && op == "set_fields" {
                            let mut next_env = cur_env.clone();
                            if let Some(fields) = args.get("fields").and_then(JsonValue::as_object)
                            {
                                // Evaluate all RHS expressions against pre-step `cur_env`!
                                let mut evaluated = Vec::new();
                                for (k, v_json) in fields {
                                    if let Some(v_ast) = json_to_value(v_json) {
                                        evaluated.push((
                                            k.clone(),
                                            eval_sym_value(&cur_env, &v_ast, enums),
                                        ));
                                    } else {
                                        evaluated.push((k.clone(), SymVal::from_json(v_json)));
                                    }
                                }
                                for (k, sv) in evaluated {
                                    next_env.set(k, sv);
                                }
                            }
                            next_paths.push((next_env, cur_res));
                        } else if module
                            .as_deref()
                            .is_some_and(|m| m.eq_ignore_ascii_case("call"))
                        {
                            if let Some(callee) = mir_by_name.get(op.as_str()) {
                                next_paths.extend(sym_exec_mir(artifact, callee, cur_env, enums));
                            } else {
                                next_paths
                                    .push((cur_env, Some(SymVal::Unknown(format!("call '{op}'")))))
                            }
                        } else {
                            let cap_name = match module {
                                Some(m) => format!("{m}.{op}"),
                                None => op.clone(),
                            };
                            let mut next_env = cur_env;
                            let unk = SymVal::Unknown(format!("external capability '{cap_name}'"));
                            next_env.set("result", unk.clone());
                            next_paths.push((next_env, Some(unk)));
                        }
                    }
                    MirInst::BranchCall {
                        field,
                        cmp,
                        value,
                        then_target,
                        else_target,
                        ..
                    } => {
                        let cond_val = branch_inst_to_value(field, cmp.clone(), value);
                        let (t_env, e_env) = if let Some(cv) = cond_val {
                            (
                                assume_value(&cur_env, &cv, true, enums),
                                assume_value(&cur_env, &cv, false, enums),
                            )
                        } else {
                            (cur_env.clone(), cur_env.clone())
                        };
                        if !t_env.unsat
                            && let Some(tf) = mir_by_name.get(then_target.as_str())
                        {
                            next_paths.extend(sym_exec_mir(artifact, tf, t_env, enums));
                        }
                        if !e_env.unsat {
                            if let Some(et) = else_target
                                && let Some(ef) = mir_by_name.get(et.as_str())
                            {
                                next_paths.extend(sym_exec_mir(artifact, ef, e_env, enums));
                            } else {
                                next_paths.push((e_env, cur_res));
                            }
                        }
                    }
                    MirInst::MatchCall {
                        field,
                        cases,
                        default_target,
                        ..
                    } => {
                        let mut default_env = cur_env.clone();
                        for case in cases {
                            if let Some(cv) = branch_inst_to_value(
                                field,
                                grapheme_artifact::mir::MirCompareOp::Eq,
                                &case.eq,
                            ) {
                                let case_env = assume_value(&cur_env, &cv, true, enums);
                                default_env = assume_value(&default_env, &cv, false, enums);
                                if !case_env.unsat
                                    && let MirMatchTarget::Target(tn) = &case.then_target
                                    && let Some(tf) = mir_by_name.get(tn.as_str())
                                {
                                    next_paths.extend(sym_exec_mir(artifact, tf, case_env, enums));
                                }
                            }
                        }
                        if !default_env.unsat
                            && let MirMatchTarget::Target(dn) = default_target
                            && let Some(df) = mir_by_name.get(dn.as_str())
                        {
                            next_paths.extend(sym_exec_mir(artifact, df, default_env, enums));
                        }
                    }
                    MirInst::UsingEnter { .. } | MirInst::UsingExit { .. } => {
                        next_paths.push((cur_env, cur_res));
                    }
                }
            }
            paths = next_paths;
        }
    }
    paths
}

fn sym_eval_value_split(
    val: &Value,
    env: SymEnv,
    enums: &HashSet<String>,
) -> Vec<(SymEnv, SymVal, Option<String>)> {
    if let Value::Expr(expr) = val
        && let ValueExpr::If(cond, then_expr, else_expr) = expr.as_ref()
    {
        let t_env = assume_value(&env, cond, true, enums);
        let e_env = assume_value(&env, cond, false, enums);
        let mut out = Vec::new();
        if !t_env.unsat {
            out.extend(sym_eval_value_split(then_expr, t_env, enums));
        }
        if !e_env.unsat {
            out.extend(sym_eval_value_split(else_expr, e_env, enums));
        }
        return out;
    }
    let rel = var_name_of_value(val, enums);
    let sv = eval_sym_value(&env, val, enums);
    vec![(env, sv, rel)]
}

fn branch_inst_to_value(
    field: &str,
    cmp: grapheme_artifact::mir::MirCompareOp,
    rhs: &JsonValue,
) -> Option<Value> {
    use grapheme_artifact::mir::MirCompareOp;
    let op = match cmp {
        MirCompareOp::Eq => BinaryOp::Eq,
        MirCompareOp::Gt => BinaryOp::Gt,
        MirCompareOp::Gte => BinaryOp::Ge,
        MirCompareOp::Lt => BinaryOp::Lt,
        MirCompareOp::Lte => BinaryOp::Le,
    };
    let lhs = Value::Variable(field.strip_prefix('$').unwrap_or(field).to_string());
    let rhs_v = json_to_value(rhs)?;
    Some(Value::Expr(Box::new(ValueExpr::Binary(op, lhs, rhs_v))))
}

/// Reconstruct a `Value` AST from a compiled MIR JSON expression envelope
/// (`{"$var": ...}`, `{"$symbol": ...}`, `{"$path": ...}`, `{"$expr": {"op": ..., "args": [...]}}`).
fn json_to_value(json: &JsonValue) -> Option<Value> {
    match json {
        JsonValue::Null => Some(Value::Null),
        JsonValue::Bool(b) => Some(Value::Bool(*b)),
        JsonValue::Number(n) => n
            .as_i64()
            .map(Value::Int)
            .or_else(|| n.as_f64().map(Value::Float)),
        JsonValue::String(s) => {
            if let Some(rest) = s.strip_prefix('$')
                && !rest.is_empty()
                && !rest.contains(' ')
            {
                Some(Value::Variable(rest.to_string()))
            } else {
                Some(Value::String(s.clone()))
            }
        }
        JsonValue::Object(map) => {
            if let Some(v) = map.get("$var").and_then(JsonValue::as_str) {
                return Some(Value::Variable(v.to_string()));
            }
            if let Some(s) = map.get("$symbol").and_then(JsonValue::as_str) {
                return Some(Value::Symbol(s.to_string()));
            }
            if let Some(p) = map.get("$path").and_then(JsonValue::as_str) {
                return Some(Value::Path(p.to_string()));
            }
            if let Some(expr) = map.get("$expr").and_then(JsonValue::as_object)
                && let Some(op_s) = expr.get("op").and_then(JsonValue::as_str)
                && let Some(args) = expr.get("args").and_then(JsonValue::as_array)
            {
                if op_s == "if" && args.len() == 3 {
                    return Some(Value::Expr(Box::new(ValueExpr::If(
                        json_to_value(&args[0])?,
                        json_to_value(&args[1])?,
                        json_to_value(&args[2])?,
                    ))));
                }
                if args.len() == 1 {
                    let op = match op_s {
                        "!" => UnaryOp::Not,
                        "neg" | "-" => UnaryOp::Neg,
                        _ => return None,
                    };
                    return Some(Value::Expr(Box::new(ValueExpr::Unary(
                        op,
                        json_to_value(&args[0])?,
                    ))));
                }
                if args.len() == 2 {
                    let op = match op_s {
                        "+" => BinaryOp::Add,
                        "-" => BinaryOp::Sub,
                        "*" => BinaryOp::Mul,
                        "/" => BinaryOp::Div,
                        "%" => BinaryOp::Rem,
                        "==" => BinaryOp::Eq,
                        "!=" => BinaryOp::Ne,
                        "<" => BinaryOp::Lt,
                        "<=" => BinaryOp::Le,
                        ">" => BinaryOp::Gt,
                        ">=" => BinaryOp::Ge,
                        "&&" => BinaryOp::And,
                        "||" => BinaryOp::Or,
                        _ => return None,
                    };
                    return Some(Value::Expr(Box::new(ValueExpr::Binary(
                        op,
                        json_to_value(&args[0])?,
                        json_to_value(&args[1])?,
                    ))));
                }
            }
            None
        }
        _ => None,
    }
}

fn format_env_witness(env: &SymEnv, filter_keys: Option<&HashSet<String>>) -> String {
    let mut parts = Vec::new();
    for (k, v) in &env.vars {
        if let Some(allowed) = filter_keys
            && !allowed.contains(k)
        {
            continue;
        }
        let s = match v {
            SymVal::Int(iv) if iv.min == iv.max => format!("{k} = {}", iv.min),
            SymVal::Int(iv) => {
                // Pick a concrete sample value inside the interval (prefer boundary 0, min, max, or 1).
                let sample = if iv.min > INT_MIN {
                    iv.min
                } else if iv.max < INT_MAX {
                    iv.max
                } else {
                    0
                };
                format!(
                    "{k} = {sample} (in [{}..{}])",
                    fmt_bound(iv.min),
                    fmt_bound(iv.max)
                )
            }
            SymVal::Bool(Some(b)) => format!("{k} = {b}"),
            SymVal::Bool(None) => format!("{k} = false"),
            SymVal::Enum(set) => {
                let first = set.iter().next().cloned().unwrap_or_default();
                format!("{k} = {first}")
            }
            SymVal::Str(StrDom::Exact(s)) => format!("{k} = \"{s}\""),
            SymVal::Str(StrDom::NonEmpty) => format!("{k} = \"x\""),
            SymVal::Str(StrDom::Any) => format!("{k} = \"\""),
            SymVal::Null => format!("{k} = null"),
            SymVal::Unknown(u) => format!("{k} = <{u}>"),
        };
        parts.push(s);
    }
    parts.join(", ")
}

fn fmt_bound(v: i128) -> String {
    if v <= INT_MIN {
        "-inf".to_string()
    } else if v >= INT_MAX {
        "+inf".to_string()
    } else {
        v.to_string()
    }
}

fn verify_invariant(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
    expr: &ProofExpr,
    source: &str,
) -> ClauseReport {
    let label = format!("invariant {source}");
    let enums = collect_all_enum_variants(artifact);

    match target {
        TargetKind::Store(store, mir_store) => {
            let Some(mir_store) = mir_store else {
                return ClauseReport {
                    clause: label,
                    status: ClauseStatus::Error {
                        reason: format!("compiled store '{}' not found in MIR", store.name),
                    },
                };
            };

            // 1. Check initial state satisfies invariant.
            let mut init_env = SymEnv::new();
            for field in &mir_store.fields {
                let sv = if find_enum(artifact, &field.type_name).is_some()
                    && let Some(s) = json_symbol_or_str(&field.value)
                {
                    let mut set = BTreeSet::new();
                    set.insert(s);
                    SymVal::Enum(set)
                } else {
                    SymVal::from_json(&field.value)
                };
                init_env.set(field.name.clone(), sv);
            }
            match check_proof_expr(&init_env, expr, &enums) {
                Truth::AlwaysTrue => {}
                Truth::AlwaysFalse => {
                    return ClauseReport {
                        clause: label,
                        status: ClauseStatus::Refuted {
                            counterexample: format!(
                                "initial state of '{}' violates invariant ({})",
                                store.name,
                                format_env_witness(&init_env, None)
                            ),
                        },
                    };
                }
                Truth::Unknown(reason) => {
                    return ClauseReport {
                        clause: label,
                        status: ClauseStatus::Unprovable {
                            reason: reason.unwrap_or_else(|| {
                                format!(
                                    "cannot statically prove initial state of '{}' satisfies invariant",
                                    store.name
                                )
                            }),
                        },
                    };
                }
            }

            // 2. Inductive step: for EVERY mutation on this store, assume invariant on pre-state
            //    and prove post-state preserves invariant across all feasible paths!
            let store_mutations: Vec<&MirFunction> = artifact
                .mir
                .functions
                .iter()
                .filter(|f| {
                    f.store.as_deref() == Some(store.name.as_str())
                        && matches!(f.kind, grapheme_artifact::MirFunctionKind::Mutation)
                })
                .collect();

            for mut_fn in &store_mutations {
                let mut pre_env = SymEnv::new();
                for field in &store.fields {
                    let mut sv = sym_val_for_type(artifact, &field.type_ref);
                    if let Some(allowed_states) = mut_fn.from_states.get(&field.name)
                        && !allowed_states.is_empty()
                    {
                        sv = SymVal::Enum(allowed_states.iter().cloned().collect());
                    }
                    pre_env.set(field.name.clone(), sv);
                }
                // Bind mutation parameters symbolically.
                if let Some(hir_fn) = artifact
                    .hir
                    .executable_defs
                    .iter()
                    .find(|e| e.name == mut_fn.name)
                {
                    for param in &hir_fn.params {
                        bind_param_into_env(artifact, &mut pre_env, &param.name, &param.type_ref);
                    }
                }
                // Assume the invariant holds in the pre-state (inductive hypothesis).
                let pre_env = assume_proof_expr(&pre_env, expr, true, &enums);

                // Split finite lifecycle enum states so state-dependent invariants are precise.
                let start_envs = split_enum_fields(pre_env, &store.fields, artifact);
                for start_env in start_envs {
                    let post_paths = sym_exec_mir(artifact, mut_fn, start_env, &enums);
                    for (post_env, _) in post_paths {
                        match check_proof_expr(&post_env, expr, &enums) {
                            Truth::AlwaysTrue => {}
                            Truth::AlwaysFalse => {
                                return ClauseReport {
                                    clause: label,
                                    status: ClauseStatus::Refuted {
                                        counterexample: format!(
                                            "mutation '{}' violates invariant ({})",
                                            mut_fn.name,
                                            format_env_witness(&post_env, None)
                                        ),
                                    },
                                };
                            }
                            Truth::Unknown(reason) => {
                                // Check if a boundary witness actually violates the invariant!
                                if let Some(witness) =
                                    try_find_counterexample(&post_env, expr, &enums)
                                {
                                    return ClauseReport {
                                        clause: label,
                                        status: ClauseStatus::Refuted {
                                            counterexample: format!(
                                                "mutation '{}' can violate invariant ({witness})",
                                                mut_fn.name
                                            ),
                                        },
                                    };
                                }
                                return ClauseReport {
                                    clause: label,
                                    status: ClauseStatus::Unprovable {
                                        reason: reason.unwrap_or_else(|| {
                                            format!(
                                                "cannot statically prove mutation '{}' preserves invariant ({})",
                                                mut_fn.name,
                                                format_env_witness(&post_env, None)
                                            )
                                        }),
                                    },
                                };
                            }
                        }
                    }
                }
            }

            ClauseReport {
                clause: label,
                status: ClauseStatus::Proved {
                    detail: format!(
                        "holds in initial state and inductively across all {} mutation(s) on '{}'",
                        store_mutations.len(),
                        store.name
                    ),
                },
            }
        }
        TargetKind::Struct(st) => {
            // Check every struct literal construction of `st` across the program.
            let mut sites = Vec::new();
            collect_struct_constructions(&artifact.ast.definitions, &st.name, &mut sites);
            for (owner, fields) in &sites {
                let mut env = SymEnv::new();
                for f in &st.fields {
                    env.set(f.name.clone(), sym_val_for_type(artifact, &f.type_ref));
                }
                for (k, v) in fields {
                    let sv = eval_sym_value(&env, v, &enums);
                    env.set(k.clone(), sv);
                }
                match check_proof_expr(&env, expr, &enums) {
                    Truth::AlwaysTrue => {}
                    Truth::AlwaysFalse => {
                        return ClauseReport {
                            clause: label,
                            status: ClauseStatus::Refuted {
                                counterexample: format!(
                                    "construction of '{}' in '{}' violates invariant ({})",
                                    st.name,
                                    owner,
                                    format_env_witness(&env, None)
                                ),
                            },
                        };
                    }
                    Truth::Unknown(reason) => {
                        return ClauseReport {
                            clause: label,
                            status: ClauseStatus::Unprovable {
                                reason: reason.unwrap_or_else(|| {
                                    format!(
                                        "cannot statically prove '{}' construction in '{}' satisfies invariant",
                                        st.name, owner
                                    )
                                }),
                            },
                        };
                    }
                }
            }
            ClauseReport {
                clause: label,
                status: ClauseStatus::Proved {
                    detail: format!(
                        "verified across {} construction site(s) of '{}'",
                        sites.len(),
                        st.name
                    ),
                },
            }
        }
        _ => ClauseReport {
            clause: label,
            status: ClauseStatus::Error {
                reason: "invariant requires a state store or struct target".to_string(),
            },
        },
    }
}

fn split_enum_fields(
    env: SymEnv,
    fields: &[crate::ast::StoreFieldDef],
    artifact: &CompilationArtifact,
) -> Vec<SymEnv> {
    let mut envs = vec![env];
    for f in fields {
        if let crate::ast::TypeRef::Named(tn, _) = &f.type_ref
            && find_enum(artifact, tn).is_some()
        {
            let mut next = Vec::new();
            for e in envs {
                if let Some(SymVal::Enum(set)) = e.get(&f.name).cloned()
                    && set.len() > 1
                    && set.len() <= 16
                {
                    for variant in set {
                        let mut branch = e.clone();
                        let mut one = BTreeSet::new();
                        one.insert(variant);
                        branch.vars.insert(f.name.clone(), SymVal::Enum(one));
                        next.push(branch);
                    }
                } else {
                    next.push(e);
                }
            }
            envs = next;
        }
    }
    envs
}

fn collect_struct_constructions(
    defs: &[Definition],
    struct_name: &str,
    out: &mut Vec<(String, Vec<(String, Value)>)>,
) {
    for def in defs {
        match def {
            Definition::Query(q) => {
                collect_struct_in_pipelines(&q.name, &q.pipelines, struct_name, out);
                collect_struct_in_stmts(&q.name, &q.statements, struct_name, out);
            }
            Definition::Mutation(m) => {
                collect_struct_in_pipelines(&m.name, &m.pipelines, struct_name, out);
                collect_struct_in_stmts(&m.name, &m.statements, struct_name, out);
            }
            Definition::Task(t) => {
                collect_struct_in_pipelines(&t.name, &t.pipelines, struct_name, out);
                collect_struct_in_stmts(&t.name, &t.statements, struct_name, out);
            }
            Definition::Iterator(i) => {
                collect_struct_in_pipelines(&i.name, &i.pipelines, struct_name, out);
                collect_struct_in_stmts(&i.name, &i.statements, struct_name, out);
            }
            _ => {}
        }
    }
}

fn collect_struct_in_pipelines(
    owner: &str,
    pipelines: &[crate::ast::Pipeline],
    struct_name: &str,
    out: &mut Vec<(String, Vec<(String, Value)>)>,
) {
    for p in pipelines {
        for step in &p.steps {
            if let crate::ast::PipelineStep::StructInit(si) = step
                && si.type_name == struct_name
            {
                out.push((owner.to_string(), si.fields.clone()));
            }
        }
    }
}

fn collect_struct_in_stmts(
    owner: &str,
    stmts: &[Stmt],
    struct_name: &str,
    out: &mut Vec<(String, Vec<(String, Value)>)>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { expr, .. } | Stmt::Expr { expr, .. } => {
                collect_struct_in_sexpr(owner, expr, struct_name, out);
            }
            Stmt::Return { expr: Some(e), .. } => {
                collect_struct_in_sexpr(owner, e, struct_name, out);
            }
            Stmt::If {
                then_body,
                else_body,
                ..
            } => {
                collect_struct_in_stmts(owner, then_body, struct_name, out);
                if let Some(eb) = else_body {
                    collect_struct_in_stmts(owner, eb, struct_name, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_struct_in_sexpr(
    owner: &str,
    expr: &SExpr,
    struct_name: &str,
    out: &mut Vec<(String, Vec<(String, Value)>)>,
) {
    if let SExpr::Struct { name, fields } = expr
        && name == struct_name
    {
        let mut vals = Vec::new();
        for (k, e) in fields {
            if let Some(v) = sexpr_to_value(e) {
                vals.push((k.clone(), v));
            }
        }
        out.push((owner.to_string(), vals));
    }
}

fn verify_ensures(
    artifact: &CompilationArtifact,
    target: &TargetKind<'_>,
    requires: &[&ProofExpr],
    expr: &ProofExpr,
    source: &str,
) -> ClauseReport {
    let label = format!("ensures {source}");
    let TargetKind::Executable(hir_fn, mir_fn) = target else {
        return ClauseReport {
            clause: label,
            status: ClauseStatus::Error {
                reason: "ensures requires an executable target (query, mutation, task, iterator)"
                    .to_string(),
            },
        };
    };

    let enums = collect_all_enum_variants(artifact);
    let mut pre_env = SymEnv::new();

    // If bound to a store, bind store fields symbolically too.
    if let Some(store_name) = &hir_fn.store
        && let Some(store) = artifact.ast.definitions.iter().find_map(|d| match d {
            Definition::Store(s) if s.name == *store_name => Some(s),
            _ => None,
        })
    {
        for field in &store.fields {
            pre_env.set(
                field.name.clone(),
                sym_val_for_type(artifact, &field.type_ref),
            );
        }
    }

    // Bind input parameters symbolically.
    for param in &hir_fn.params {
        bind_param_into_env(artifact, &mut pre_env, &param.name, &param.type_ref);
    }

    // Apply all `requires` clauses as preconditions!
    for req in requires {
        pre_env = assume_proof_expr(&pre_env, req, true, &enums);
    }

    let exit_paths = if !hir_fn.statements.is_empty() {
        sym_exec_stmts(&hir_fn.statements, pre_env, &enums)
    } else if let Some(mf) = mir_fn {
        sym_exec_mir(artifact, mf, pre_env, &enums)
    } else {
        return ClauseReport {
            clause: label,
            status: ClauseStatus::Error {
                reason: format!("executable '{}' has no analyzable body", hir_fn.name),
            },
        };
    };

    let mut checked_paths = 0usize;
    for (end_env, _) in exit_paths {
        if end_env.unsat {
            continue;
        }
        checked_paths += 1;
        match check_proof_expr(&end_env, expr, &enums) {
            Truth::AlwaysTrue => {}
            Truth::AlwaysFalse => {
                return ClauseReport {
                    clause: label,
                    status: ClauseStatus::Refuted {
                        counterexample: format!(
                            "postcondition violated in '{}' ({})",
                            hir_fn.name,
                            format_env_witness(&end_env, None)
                        ),
                    },
                };
            }
            Truth::Unknown(reason) => {
                if let Some(witness) = try_find_counterexample(&end_env, expr, &enums) {
                    return ClauseReport {
                        clause: label,
                        status: ClauseStatus::Refuted {
                            counterexample: format!(
                                "postcondition violated in '{}' ({witness})",
                                hir_fn.name
                            ),
                        },
                    };
                }
                return ClauseReport {
                    clause: label,
                    status: ClauseStatus::Unprovable {
                        reason: reason.unwrap_or_else(|| {
                            format!(
                                "cannot statically prove postcondition on '{}' ({})",
                                hir_fn.name,
                                format_env_witness(&end_env, None)
                            )
                        }),
                    },
                };
            }
        }
    }

    ClauseReport {
        clause: label,
        status: ClauseStatus::Proved {
            detail: format!("verified across {checked_paths} symbolic execution path(s)"),
        },
    }
}

/// Try sampling boundary/extreme points inside `env` to produce a genuine concrete counterexample
/// when the interval/relational domain returned `Unknown`.
fn try_find_counterexample(
    env: &SymEnv,
    expr: &ProofExpr,
    enums: &HashSet<String>,
) -> Option<String> {
    // Only synthesize when all variables have concrete-samplable domains (not Unknown).
    if env.vars.values().any(|v| matches!(v, SymVal::Unknown(_))) {
        return None;
    }

    // Try two candidate concrete environments: lower-bound corner & upper-bound corner.
    for pick_high in [false, true] {
        let mut concrete = SymEnv::new();
        for (k, v) in &env.vars {
            let cv = match v {
                SymVal::Int(iv) => {
                    let pt = if pick_high {
                        if iv.max < INT_MAX {
                            iv.max
                        } else {
                            iv.min.max(1)
                        }
                    } else if iv.min > INT_MIN {
                        iv.min
                    } else {
                        iv.max.min(-1)
                    };
                    SymVal::Int(IntInterval::exact(pt))
                }
                SymVal::Bool(Some(b)) => SymVal::Bool(Some(*b)),
                SymVal::Bool(None) => SymVal::Bool(Some(pick_high)),
                SymVal::Enum(set) => {
                    let chosen = if pick_high {
                        set.iter().next_back().cloned()
                    } else {
                        set.iter().next().cloned()
                    }?;
                    let mut one = BTreeSet::new();
                    one.insert(chosen);
                    SymVal::Enum(one)
                }
                SymVal::Str(StrDom::Exact(s)) => SymVal::Str(StrDom::Exact(s.clone())),
                SymVal::Str(StrDom::NonEmpty) => SymVal::Str(StrDom::Exact("x".to_string())),
                SymVal::Str(StrDom::Any) => SymVal::Str(StrDom::Exact(if pick_high {
                    "x".to_string()
                } else {
                    String::new()
                })),
                SymVal::Null => SymVal::Null,
                SymVal::Unknown(_) => return None,
            };
            concrete.set(k.clone(), cv);
        }
        // Verify candidate respects all difference constraints in `env`!
        let respects_diffs = env.diffs.iter().all(|((a, b), &c)| {
            match (
                concrete.get(a).and_then(SymVal::as_exact_int),
                concrete.get(b).and_then(SymVal::as_exact_int),
            ) {
                (Some(va), Some(vb)) => va - vb <= c,
                _ => true,
            }
        });
        if respects_diffs && check_proof_expr(&concrete, expr, enums) == Truth::AlwaysFalse {
            return Some(format_env_witness(&concrete, None));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile;

    #[test]
    fn proves_and_refutes_capability_purity_and_forbids() {
        let src = r#"
import core from "grapheme/core"
import http from "grapheme/http"

query PureHelper($x: Int) {
    core.echo(message: "hi {$x}")
}

query FetchData {
    http.get(url: "https://example.com")
}

query Orchestrator {
    call FetchData()
}

proof HelperIsPure on PureHelper {
    pure
    forbids http
}

proof FetchAllowsOnlyHttp on FetchData {
    forbids io.write, env
    allows_only http.get
}

proof OrchestratorFailsPure on Orchestrator {
    pure
    forbids http.get
}
"#;
        let artifact = compile(src).expect("should compile");
        let report = verify_program(&artifact, None);
        assert_eq!(report.total_proofs, 3);
        assert!(report.proofs[0].passed, "{:?}", report.proofs[0]);
        assert!(report.proofs[1].passed, "{:?}", report.proofs[1]);
        assert!(!report.proofs[2].passed);
        assert!(matches!(
            &report.proofs[2].clauses[0].status,
            ClauseStatus::Refuted { counterexample } if counterexample.contains("http.get")
        ));
        assert!(matches!(
            &report.proofs[2].clauses[1].status,
            ClauseStatus::Refuted { counterexample } if counterexample.contains("Orchestrator -> FetchData")
        ));
    }

    #[test]
    fn proves_state_machine_lifecycle_and_catches_invalid_transitions() {
        let src = r#"
enum OrderStatus { Draft, Paid, Shipped, Cancelled }

state_machine OrderLifecycle on OrderStatus {
    transition Draft -> Paid
    transition Draft -> Cancelled
    transition Paid -> Shipped
    transition Paid -> Cancelled
    terminal Shipped
    terminal Cancelled
}

state OrderStore {
    status: OrderStatus = Draft
    total: Int = 0
}

mutation Pay($amount: Int) on OrderStore {
    assert $amount >= 0
    transition $status -> Paid
    apply { total: $total + $amount }
}

mutation Ship on OrderStore {
    transition $status -> Shipped
}

mutation Cancel on OrderStore {
    transition $status -> Cancelled
}

proof OrderSafety on OrderStore {
    pure
    terminates
    reachable Shipped
    never Cancelled -> Shipped
    never Shipped -> Draft
    no_dead_states
    all_transitions_valid
    invariant total >= 0
}
"#;
        let artifact = compile(src).expect("should compile");
        let report = verify_program(&artifact, None);
        assert!(report.passed, "expected all clauses proved: {report:#?}");
    }

    #[test]
    fn refutes_store_invariant_with_counterexample_when_mutation_breaks_it() {
        let src = r#"
state Account {
    balance: Int = 100
}

mutation UnsafeWithdraw($amount: Int) on Account {
    assert $amount > 0
    apply { balance: $balance - $amount }
}

proof AccountSafe on Account {
    invariant balance >= 0
}
"#;
        let artifact = compile(src).expect("should compile");
        let report = verify_program(&artifact, None);
        assert!(!report.passed);
        assert!(
            matches!(
                &report.proofs[0].clauses[0].status,
                ClauseStatus::Refuted { counterexample } if counterexample.contains("UnsafeWithdraw")
            ),
            "expected Refuted with UnsafeWithdraw counterexample, got: {:?}",
            report.proofs[0]
        );
    }

    #[test]
    fn proves_relational_guarded_withdraw_and_statement_contracts() {
        let src = r#"
error NegativeInput {}

state Account {
    balance: Int = 100
}

mutation SafeWithdraw($amount: Int) on Account {
    assert $amount > 0
    assert $amount <= $balance
    apply { balance: $balance - $amount }
}

query ClampScore(x: Int) on Any throws NegativeInput -> Int {
    if x < 0 {
        fail NegativeInput { message: "must be non-negative" }
    }
    let capped = if x > 100 then 100 else x
    return capped
}

proof AccountSafe on Account {
    invariant balance >= 0
}

proof ClampContract on ClampScore {
    pure
    terminates
    throws_only { NegativeInput }
    ensures result >= 0 && result <= 100
}
"#;
        let artifact = compile(src).expect("should compile");
        let report = verify_program(&artifact, None);
        assert!(report.passed, "expected all proofs to pass: {report:#?}");
    }

    #[test]
    fn refuses_to_claim_proved_across_external_http_capability() {
        let src = r#"
import http from "grapheme/http"

query RemotePrice {
    http.get(url: "https://api.example.com/price")
}

proof PriceAlwaysPositive on RemotePrice {
    ensures result >= 0
}
"#;
        let artifact = compile(src).expect("should compile");
        let report = verify_program(&artifact, None);
        assert!(!report.passed);
        assert!(
            matches!(
                &report.proofs[0].clauses[0].status,
                ClauseStatus::Unprovable { reason } if reason.contains("http.get")
            ),
            "expected honest Unprovable diagnostic, got: {:?}",
            report.proofs[0]
        );
    }
}
