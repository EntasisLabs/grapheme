//! Test runner and proof verification entrypoints for `grapheme test` and `grapheme verify`.
//!
//! Executes `test <Name> [on <Target>] { ... }` blocks with scoped capability
//! mocking (`mock`), denials (`deny`), call spies (`called`), store scenario
//! driving (`given`, `run`, `refused`), and statement/pipeline execution.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use grapheme_artifact::{ExecutionOutcome, build_artifact_from_mir};
use grapheme_compiler::ast::{
    BinaryOp, CapRef, Cond, Definition, ForBinding, ForIterable, MatchPattern, SExpr, ScalarKind,
    Stmt, TestDef, TestExpr, TestForallBinding, TestForallDomain, TestMockOutcome, TestRunCall,
    TestStmt, TypeRef, UnaryOp, Value, ValueExpr,
};
use grapheme_compiler::hir::{HirExecutable, HirExecutableKind};
use grapheme_compiler::{CompilationArtifact, VerificationReport, verify_program};
use grapheme_runtime::{
    CapabilityCall, CapabilityHost, CowList, CowRecord, CowString, CowValue, DataSession,
    HostCallError, MemoryDataStore, MockRule, MockingCapabilityHost, ModuleRegistry, PolicyGuard,
    RecordedCall, RuntimeEngine, SizedIntKind, StoreSession, record_drop, record_move,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};

use crate::{GraphemeEngine, GraphemeSdkError};

/// Options controlling `grapheme test` execution.
#[derive(Debug, Clone, Default)]
pub struct TestRunOptions {
    /// Optional substring filter matching test/proof names or target names.
    pub filter: Option<String>,
    /// Run `test` blocks (default: true).
    pub run_tests: bool,
    /// Run `proof` verification blocks (default: true).
    pub run_proofs: bool,
}

impl TestRunOptions {
    pub fn all() -> Self {
        Self {
            filter: None,
            run_tests: true,
            run_proofs: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestCaseResult {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub passed: bool,
    pub assertions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    pub duration_ms: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestReport {
    pub passed: bool,
    pub total: usize,
    pub passed_count: usize,
    pub failed_count: usize,
    pub cases: Vec<TestCaseResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestSuiteReport {
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proofs: Option<VerificationReport>,
}

/// Run `test` blocks and/or `proof` verification over a compiled program.
pub fn run_test_suite(
    engine: &GraphemeEngine,
    compilation: &CompilationArtifact,
    options: &TestRunOptions,
) -> TestSuiteReport {
    let tests = if options.run_tests {
        Some(run_tests_on_artifact(
            engine,
            compilation,
            options.filter.as_deref(),
        ))
    } else {
        None
    };

    let proofs = if options.run_proofs {
        Some(verify_program(compilation, options.filter.as_deref()))
    } else {
        None
    };

    let tests_ok = tests.as_ref().is_none_or(|t| t.passed);
    let proofs_ok = proofs.as_ref().is_none_or(|p| p.passed);

    TestSuiteReport {
        passed: tests_ok && proofs_ok,
        tests,
        proofs,
    }
}

fn run_tests_on_artifact(
    engine: &GraphemeEngine,
    compilation: &CompilationArtifact,
    filter: Option<&str>,
) -> TestReport {
    let mut cases = Vec::new();
    for def in &compilation.ast.definitions {
        if let Definition::Test(test) = def {
            if let Some(needle) = filter {
                let target_match = test.target.as_deref().is_some_and(|t| t.contains(needle));
                if !test.name.contains(needle) && !target_match {
                    continue;
                }
            }
            cases.push(run_single_test(engine, compilation, test));
        }
    }
    let total = cases.len();
    let passed_count = cases.iter().filter(|c| c.passed).count();
    let failed_count = total - passed_count;
    TestReport {
        passed: failed_count == 0,
        total,
        passed_count,
        failed_count,
        cases,
    }
}

enum TargetMode {
    Standalone,
    Store(String),
    Database(String),
    Executable(String),
}

struct ForallSnapshot<'a> {
    locals: &'a HashMap<String, JsonValue>,
    given: &'a Option<JsonValue>,
    store: Option<&'a Map<String, JsonValue>>,
    data: Option<&'a MemoryDataStore>,
}

struct TestCtx<'a> {
    engine: &'a GraphemeEngine,
    compilation: &'a CompilationArtifact,
    mode: TargetMode,
    locals: HashMap<String, JsonValue>,
    last_result: JsonValue,
    given_state: Option<JsonValue>,
    store_session: Option<StoreSession>,
    data_session: Option<DataSession>,
    mock_rules: Vec<(String, Option<String>, MockRule)>,
    recorded_calls: Arc<Mutex<Vec<RecordedCall>>>,
    assertions: usize,
}

#[derive(Debug, Clone)]
enum ExecOutcome {
    Ok(JsonValue),
    Failed {
        error_type: Option<String>,
        message: String,
    },
}

fn run_single_test(
    engine: &GraphemeEngine,
    compilation: &CompilationArtifact,
    test: &TestDef,
) -> TestCaseResult {
    let start = Instant::now();

    let mode = match &test.target {
        None => TargetMode::Standalone,
        Some(target) => {
            if compilation.mir.stores.iter().any(|s| s.name == *target) {
                TargetMode::Store(target.clone())
            } else if compilation
                .mir
                .databases
                .iter()
                .any(|db| db.name == *target)
            {
                TargetMode::Database(target.clone())
            } else if compilation
                .hir
                .executable_defs
                .iter()
                .any(|e| e.name == *target)
            {
                TargetMode::Executable(target.clone())
            } else {
                return TestCaseResult {
                    name: test.name.clone(),
                    target: test.target.clone(),
                    passed: false,
                    assertions: 0,
                    failure: Some(format!("test target '{target}' not found")),
                    duration_ms: start.elapsed().as_millis(),
                };
            }
        }
    };

    let store_session = match &mode {
        TargetMode::Store(_) => {
            let entry = compilation.mir.functions.first().map(|f| f.name.as_str());
            let artifact = match build_artifact_from_mir(&compilation.mir, entry) {
                Ok(a) => a,
                Err(err) => {
                    return TestCaseResult {
                        name: test.name.clone(),
                        target: test.target.clone(),
                        passed: false,
                        assertions: 0,
                        failure: Some(format!("failed to build store artifact: {err}")),
                        duration_ms: start.elapsed().as_millis(),
                    };
                }
            };
            match StoreSession::new(artifact) {
                Ok(session) => Some(session),
                Err(err) => {
                    return TestCaseResult {
                        name: test.name.clone(),
                        target: test.target.clone(),
                        passed: false,
                        assertions: 0,
                        failure: Some(format!("failed to initialize store session: {err}")),
                        duration_ms: start.elapsed().as_millis(),
                    };
                }
            }
        }
        _ => None,
    };

    let data_session = if compilation.mir.databases.is_empty() {
        None
    } else if let Some(session) = &store_session {
        Some(session.data_session().clone())
    } else {
        Some(DataSession::in_memory(&compilation.mir.databases))
    };

    let mut ctx = TestCtx {
        engine,
        compilation,
        mode,
        locals: HashMap::new(),
        last_result: JsonValue::Null,
        given_state: None,
        store_session,
        data_session,
        mock_rules: Vec::new(),
        recorded_calls: Arc::new(Mutex::new(Vec::new())),
        assertions: 0,
    };

    for stmt in &test.body {
        if let Err(failure) = ctx.exec_stmt(stmt) {
            return TestCaseResult {
                name: test.name.clone(),
                target: test.target.clone(),
                passed: false,
                assertions: ctx.assertions,
                failure: Some(failure),
                duration_ms: start.elapsed().as_millis(),
            };
        }
    }

    TestCaseResult {
        name: test.name.clone(),
        target: test.target.clone(),
        passed: true,
        assertions: ctx.assertions,
        failure: None,
        duration_ms: start.elapsed().as_millis(),
    }
}

impl TestCtx<'_> {
    fn exec_stmt(&mut self, stmt: &TestStmt) -> Result<(), String> {
        match stmt {
            TestStmt::Mock { cap, outcome, .. } => {
                let rule = match outcome {
                    TestMockOutcome::Return(expr) => {
                        let val = self.eval_expr(expr)?;
                        MockRule::Return(val)
                    }
                    TestMockOutcome::Fail(msg) => MockRule::Fail(msg.clone()),
                };
                self.mock_rules
                    .push((cap.module.clone(), cap.op.clone(), rule));
                Ok(())
            }
            TestStmt::Deny { cap, .. } => {
                self.mock_rules
                    .push((cap.module.clone(), cap.op.clone(), MockRule::Deny));
                Ok(())
            }
            TestStmt::Given { fields, .. } => {
                let mut map = Map::new();
                for (k, v_expr) in fields {
                    map.insert(k.clone(), self.eval_expr(v_expr)?);
                }
                if let TargetMode::Store(store_name) = &self.mode {
                    let store_name = store_name.clone();
                    if given_keys_are_tables(self.compilation, &map) {
                        self.seed_given_tables(&map)?;
                    } else if let Some(session) = self.store_session.as_mut() {
                        session
                            .hydrate_state(&store_name, &map)
                            .map_err(|e| format!("given failed: {e}"))?;
                    }
                } else if let TargetMode::Database(database) = &self.mode {
                    let database = database.clone();
                    self.data_session
                        .as_ref()
                        .ok_or_else(|| "given failed: no data session".to_string())?
                        .seed_tables(&database, &map)
                        .map_err(|e| format!("given failed: {e}"))?;
                } else if given_keys_are_tables(self.compilation, &map) {
                    self.seed_given_tables(&map)?;
                } else {
                    self.given_state = Some(JsonValue::Object(map));
                }
                Ok(())
            }
            TestStmt::Let {
                name,
                run_call,
                expr,
                ..
            } => {
                let val = if let Some(call) = run_call {
                    match self.exec_run_call(call)? {
                        ExecOutcome::Ok(v) => v,
                        ExecOutcome::Failed { message, .. } => {
                            return Err(format!("run failed in `let {name}`: {message}"));
                        }
                    }
                } else if let Some(e) = expr {
                    self.eval_expr(e)?
                } else {
                    JsonValue::Null
                };
                self.locals.insert(name.clone(), val);
                Ok(())
            }
            TestStmt::Run { call, .. } => match self.exec_run_call(call)? {
                ExecOutcome::Ok(_) => Ok(()),
                ExecOutcome::Failed { message, .. } => Err(format!("run failed: {message}")),
            },
            TestStmt::Assert {
                expr,
                message,
                source,
                ..
            } => {
                self.assertions += 1;
                let val = self.eval_expr(expr)?;
                if val == JsonValue::Bool(true) {
                    Ok(())
                } else {
                    let label = if let Some(msg) = message {
                        format!("assertion failed: {msg} (`{source}` evaluated to {val})")
                    } else {
                        format!("assertion failed: `{source}` evaluated to {val}")
                    };
                    Err(label)
                }
            }
            TestStmt::Forall {
                bindings,
                cases,
                seed,
                body,
                ..
            } => self.exec_forall(bindings, *cases, *seed, body),
            TestStmt::Fuzz {
                steps, seed, body, ..
            } => self.exec_fuzz(*steps, *seed, body),
        }
    }

    fn exec_forall(
        &mut self,
        bindings: &[TestForallBinding],
        cases: Option<usize>,
        seed: Option<u64>,
        body: &[TestStmt],
    ) -> Result<(), String> {
        let mut domains = Vec::with_capacity(bindings.len());
        for b in bindings {
            let dom = self.resolve_forall_domain(&b.domain)?;
            domains.push((b.name.clone(), dom));
        }
        if domains.is_empty() {
            return Ok(());
        }

        // Compute Cartesian product size to choose exhaustive vs deterministic sampling.
        let mut total_combos: usize = 1;
        for (_, dom) in &domains {
            let sz = dom.len();
            if sz == 0 {
                return Err("forall domain is empty".to_string());
            }
            total_combos = total_combos.saturating_mul(sz);
        }

        let seed_val = seed.unwrap_or(0x9E37_79B9_7F4A_7C15);
        let mut rng = SplitMix64::new(seed_val);

        let candidates: Vec<Vec<JsonValue>> = if cases.is_none() && total_combos <= 256 {
            // Exhaustive Cartesian product for small domains.
            let mut combos = vec![Vec::with_capacity(domains.len())];
            for (_, dom) in &domains {
                let all_vals = dom.all_values();
                let mut next = Vec::with_capacity(combos.len() * all_vals.len());
                for prefix in &combos {
                    for v in &all_vals {
                        let mut row = prefix.clone();
                        row.push(v.clone());
                        next.push(row);
                    }
                }
                combos = next;
            }
            combos
        } else {
            let num_cases = cases.unwrap_or(64).max(1);
            let mut samples = Vec::with_capacity(num_cases);
            // Always probe boundary corners first (all-min, all-max, zero-if-in-range).
            samples.push(domains.iter().map(|(_, d)| d.min_value()).collect());
            if num_cases >= 2 {
                samples.push(domains.iter().map(|(_, d)| d.max_value()).collect());
            }
            if num_cases >= 3 {
                samples.push(domains.iter().map(|(_, d)| d.zero_or_min_value()).collect());
            }
            while samples.len() < num_cases {
                samples.push(domains.iter().map(|(_, d)| d.sample(&mut rng)).collect());
            }
            samples
        };

        let saved_locals = self.locals.clone();
        let saved_given = self.given_state.clone();
        let saved_store_snap = self.snapshot_store_state();
        let saved_data = self.snapshot_data_state();
        let saved = ForallSnapshot {
            locals: &saved_locals,
            given: &saved_given,
            store: saved_store_snap.as_ref(),
            data: saved_data.as_ref(),
        };

        for assignment in candidates {
            if let Err(initial_err) = self.run_forall_case(&domains, &assignment, body, &saved) {
                // Automatic shrinking toward simpler/smaller counterexample!
                let mut best = assignment;
                let mut best_err = initial_err;
                let mut shrink_steps = 0usize;

                'shrink: for _round in 0..64 {
                    for idx in 0..domains.len() {
                        let (_, ref dom) = domains[idx];
                        for smaller in dom.shrink_candidates(&best[idx]) {
                            let mut trial = best.clone();
                            trial[idx] = smaller;
                            if let Err(err) = self.run_forall_case(&domains, &trial, body, &saved) {
                                best = trial;
                                best_err = err;
                                shrink_steps += 1;
                                continue 'shrink;
                            }
                        }
                    }
                    break;
                }

                // Restore outer test state before returning failure.
                self.restore_state(&saved);
                let formatted_ce = domains
                    .iter()
                    .zip(best.iter())
                    .map(|((name, _), val)| format!("{name} = {val}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "forall failed (minimal counterexample: {formatted_ce}; shrunk in {shrink_steps} step(s), seed {seed_val}): {best_err}"
                ));
            }
        }

        self.restore_state(&saved);
        Ok(())
    }

    fn run_forall_case(
        &mut self,
        domains: &[(String, ResolvedDomain)],
        assignment: &[JsonValue],
        body: &[TestStmt],
        saved: &ForallSnapshot<'_>,
    ) -> Result<(), String> {
        self.restore_state(saved);
        for ((name, _), val) in domains.iter().zip(assignment.iter()) {
            self.locals.insert(name.clone(), val.clone());
        }
        for stmt in body {
            self.exec_stmt(stmt)?;
        }
        Ok(())
    }

    fn snapshot_store_state(&self) -> Option<Map<String, JsonValue>> {
        if let TargetMode::Store(store_name) = &self.mode
            && let Some(session) = self.store_session.as_ref()
            && let Ok(JsonValue::Object(map)) = session.snapshot(store_name)
        {
            return Some(map);
        }
        None
    }

    fn snapshot_data_state(&self) -> Option<MemoryDataStore> {
        self.data_session.as_ref().map(DataSession::snapshot_store)
    }

    fn restore_state(&mut self, saved: &ForallSnapshot<'_>) {
        self.locals = saved.locals.clone();
        self.given_state = saved.given.clone();
        if let (TargetMode::Store(store_name), Some(map)) = (&self.mode, saved.store)
            && let Some(session) = self.store_session.as_mut()
        {
            let _ = session.hydrate_state(store_name, map);
        }
        if let (Some(session), Some(store)) = (&self.data_session, saved.data) {
            session.restore_store(store.clone());
        }
    }

    fn resolve_forall_domain(
        &mut self,
        domain: &TestForallDomain,
    ) -> Result<ResolvedDomain, String> {
        match domain {
            TestForallDomain::IntRange {
                start,
                end,
                inclusive,
            } => {
                let lo = self
                    .eval_expr(start)?
                    .as_i64()
                    .ok_or_else(|| "forall range start must evaluate to Int".to_string())?;
                let hi_raw = self
                    .eval_expr(end)?
                    .as_i64()
                    .ok_or_else(|| "forall range end must evaluate to Int".to_string())?;
                let hi = if *inclusive { hi_raw } else { hi_raw - 1 };
                if lo > hi {
                    return Err(format!(
                        "forall Int range {lo}..{} is empty",
                        if *inclusive {
                            format!("={hi_raw}")
                        } else {
                            hi_raw.to_string()
                        }
                    ));
                }
                Ok(ResolvedDomain::IntRange { lo, hi })
            }
            TestForallDomain::Bool => Ok(ResolvedDomain::Values(vec![
                JsonValue::Bool(false),
                JsonValue::Bool(true),
            ])),
            TestForallDomain::Enum(name) => {
                let def = self
                    .compilation
                    .ast
                    .definitions
                    .iter()
                    .find_map(|d| match d {
                        Definition::Enum(e) if e.name == *name => Some(e),
                        _ => None,
                    })
                    .ok_or_else(|| format!("forall enum domain '{name}' not found"))?;
                let vals = def
                    .members
                    .iter()
                    .map(|m| JsonValue::String(m.clone()))
                    .collect();
                Ok(ResolvedDomain::Values(vals))
            }
            TestForallDomain::Values(exprs) => {
                let mut vals = Vec::with_capacity(exprs.len());
                for e in exprs {
                    vals.push(self.eval_expr(e)?);
                }
                Ok(ResolvedDomain::Values(vals))
            }
        }
    }

    fn exec_fuzz(
        &mut self,
        steps: usize,
        seed: Option<u64>,
        body: &[TestStmt],
    ) -> Result<(), String> {
        let store_name = match &self.mode {
            TargetMode::Store(name) => name.clone(),
            _ => {
                return Err("fuzz requires a state store target (`test Name on Store`)".to_string());
            }
        };

        let mutations: Vec<&HirExecutable> = self
            .compilation
            .hir
            .executable_defs
            .iter()
            .filter(|e| {
                e.store.as_deref() == Some(store_name.as_str())
                    && matches!(e.kind, HirExecutableKind::Mutation)
            })
            .collect();
        if mutations.is_empty() {
            return Err(format!(
                "fuzz found no mutations targeting store '{store_name}'"
            ));
        }

        let seed_val = seed.unwrap_or(0x5EED_F022_1234_5678);
        let mut rng = SplitMix64::new(seed_val);
        let mut trace: Vec<String> = Vec::new();

        // Check body invariants on initial state (step 0) before any mutation runs.
        for stmt in body {
            if let Err(err) = self.exec_stmt(stmt) {
                return Err(format!(
                    "fuzz failed on initial state (step 0, seed {seed_val}): {err}"
                ));
            }
        }

        for step in 1..=steps {
            let mut committed_step: Option<String> = None;
            // Try up to 8 random argument draws across shuffled mutations before concluding
            // the store is in a terminal state (guards on numeric params may reject some draws).
            'attempt: for _attempt in 0..8 {
                let mut order: Vec<usize> = (0..mutations.len()).collect();
                for i in (1..order.len()).rev() {
                    let j = rng.gen_usize(i + 1);
                    order.swap(i, j);
                }

                for idx in order {
                    let mut_fn = mutations[idx];
                    let mut args_map = Map::new();
                    let mut arg_parts = Vec::new();
                    for param in &mut_fn.params {
                        let val = synth_fuzz_value(&param.type_ref, self.compilation, &mut rng);
                        arg_parts.push(format!("{}: {val}", param.name));
                        args_map.insert(param.name.clone(), val);
                    }
                    let args_opt = if args_map.is_empty() {
                        None
                    } else {
                        Some(JsonValue::Object(args_map))
                    };

                    let mut base_host = self.make_base_host();
                    let mut mock_host = MockingCapabilityHost::new(
                        base_host.as_mut(),
                        self.mock_rules.clone(),
                        Arc::clone(&self.recorded_calls),
                    );
                    let mut opts = self.engine.runtime_options.clone();
                    opts.policy_guard = self.test_policy_guard();

                    let session = self
                        .store_session
                        .as_mut()
                        .ok_or_else(|| "missing store session".to_string())?;
                    if session
                        .invoke(&mut_fn.name, args_opt, opts, &mut mock_host)
                        .is_ok()
                    {
                        let label = if arg_parts.is_empty() {
                            mut_fn.name.clone()
                        } else {
                            format!("{}({})", mut_fn.name, arg_parts.join(", "))
                        };
                        committed_step = Some(label);
                        break 'attempt;
                    }
                }
            }

            let Some(step_label) = committed_step else {
                // Reached a terminal/dead state where every mutation refused; walk ends cleanly.
                break;
            };
            trace.push(step_label);

            for stmt in body {
                if let Err(err) = self.exec_stmt(stmt) {
                    let formatted_trace = trace
                        .iter()
                        .enumerate()
                        .map(|(i, s)| format!("  {}. {s}", i + 1))
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Err(format!(
                        "fuzz failed at step {step} (seed {seed_val}): {err}\ntrace:\n{formatted_trace}"
                    ));
                }
            }
        }

        Ok(())
    }

    fn exec_run_call(&mut self, call: &TestRunCall) -> Result<ExecOutcome, String> {
        let mut arg_map = Map::new();
        for (k, v_expr) in &call.args {
            arg_map.insert(k.clone(), self.eval_expr(v_expr)?);
        }
        let args_json = JsonValue::Object(arg_map);

        match &self.mode {
            TargetMode::Store(store_name) => {
                let store_name = store_name.clone();
                let action = call.target.clone().ok_or_else(|| {
                    format!("`run` inside test on store '{store_name}' requires an action name (e.g. `run Pay`)")
                })?;
                // Check if action is a read-only query or a store mutation/task.
                let is_store_query = self.compilation.hir.executable_defs.iter().any(|e| {
                    e.name == action
                        && e.store.as_deref() == Some(store_name.as_str())
                        && matches!(e.kind, grapheme_compiler::hir::HirExecutableKind::Query)
                });
                if is_store_query {
                    let snap = self
                        .store_session
                        .as_ref()
                        .unwrap()
                        .snapshot(&store_name)
                        .map_err(|e| e.to_string())?;
                    let outcome = self.exec_executable(&action, args_json, Some(snap))?;
                    if let ExecOutcome::Ok(ref v) = outcome {
                        self.last_result = v.clone();
                    }
                    return Ok(outcome);
                }

                let mut base_host = self.make_base_host();
                let mut mock_host = MockingCapabilityHost::new(
                    base_host.as_mut(),
                    self.mock_rules.clone(),
                    Arc::clone(&self.recorded_calls),
                );
                let mut opts = self.engine.runtime_options.clone();
                opts.policy_guard = self.test_policy_guard();
                let res = self.store_session.as_mut().unwrap().invoke(
                    &action,
                    if args_json.as_object().is_some_and(|m| m.is_empty()) {
                        None
                    } else {
                        Some(args_json)
                    },
                    opts,
                    &mut mock_host,
                );
                match res {
                    Ok(_) => {
                        let snap = self
                            .store_session
                            .as_ref()
                            .unwrap()
                            .snapshot(&store_name)
                            .map_err(|e| e.to_string())?;
                        self.last_result = snap.clone();
                        Ok(ExecOutcome::Ok(snap))
                    }
                    Err(err) => Ok(ExecOutcome::Failed {
                        error_type: None,
                        message: err.to_string(),
                    }),
                }
            }
            TargetMode::Database(_) => {
                let target_name = call.target.clone().ok_or_else(|| {
                    "test on database `run` requires a query or mutation name (e.g. `run Pending(...)`)"
                        .to_string()
                })?;
                let outcome = self.exec_executable(&target_name, args_json, None)?;
                if let ExecOutcome::Ok(ref v) = outcome {
                    self.last_result = v.clone();
                }
                Ok(outcome)
            }
            TargetMode::Executable(default_target) => {
                let target_name = call
                    .target
                    .clone()
                    .unwrap_or_else(|| default_target.clone());
                let initial = self.given_state.clone();
                let outcome = self.exec_executable(&target_name, args_json, initial)?;
                if let ExecOutcome::Ok(ref v) = outcome {
                    self.last_result = v.clone();
                }
                Ok(outcome)
            }
            TargetMode::Standalone => {
                let target_name = call.target.clone().ok_or_else(|| {
                    "standalone test `run` requires a target name (e.g. `run MyQuery(...)`)"
                        .to_string()
                })?;
                let initial = self.given_state.clone();
                let outcome = self.exec_executable(&target_name, args_json, initial)?;
                if let ExecOutcome::Ok(ref v) = outcome {
                    self.last_result = v.clone();
                }
                Ok(outcome)
            }
        }
    }

    fn seed_given_tables(&self, tables: &Map<String, JsonValue>) -> Result<(), String> {
        let session = self
            .data_session
            .as_ref()
            .ok_or_else(|| "given failed: no data session".to_string())?;
        let database = database_for_tables(self.compilation, tables).ok_or_else(|| {
            "given failed: table names do not match a declared database".to_string()
        })?;
        session
            .seed_tables(&database, tables)
            .map_err(|e| format!("given failed: {e}"))
    }

    fn make_base_host(&self) -> Box<dyn CapabilityHost + Send> {
        if let Some(factory) = &self.engine.host_factory {
            factory()
        } else {
            Box::new(crate::StdlibHost {
                capability_observer: self.engine.capability_observer.clone(),
                capability_interceptor: self.engine.capability_interceptor.clone(),
            })
        }
    }

    /// Build a PolicyGuard for test execution: keeps unmocked real capabilities fail-closed
    /// while admitting only capabilities explicitly mocked in this test so they reach
    /// `MockingCapabilityHost` (which intercepts them before any real host I/O runs).
    fn test_policy_guard(&self) -> PolicyGuard {
        let mut guard = self.engine.runtime_options.policy_guard.clone();
        for (module, op, rule) in &self.mock_rules {
            if matches!(rule, MockRule::Deny) {
                continue;
            }
            guard.mocked_ops.push((module.clone(), op.clone()));
        }
        // `test` blocks use the in-memory driver; grant relational scopes so
        // fail-closed production policy does not break existing data tests.
        if guard.allowed_db_read.is_empty() {
            guard.allowed_db_read.push("*".to_string());
        }
        if guard.allowed_db_write.is_empty() {
            guard.allowed_db_write.push("*".to_string());
        }
        guard
    }

    fn exec_executable(
        &mut self,
        name: &str,
        args: JsonValue,
        initial_state: Option<JsonValue>,
    ) -> Result<ExecOutcome, String> {
        // Statement-body executables execute through our built-in statement interpreter.
        if let Some(hir_fn) = self
            .compilation
            .hir
            .executable_defs
            .iter()
            .find(|e| e.name == name)
            && !hir_fn.statements.is_empty()
        {
            return self.exec_statement_fn(hir_fn, &args);
        }

        let artifact = build_artifact_from_mir(&self.compilation.mir, Some(name))
            .map_err(|e| format!("failed to build artifact for '{name}': {e}"))?;
        let mut runtime_options = self.engine.runtime_options.clone();
        runtime_options.policy_guard = self.test_policy_guard();
        runtime_options.initial_state_current = initial_state;
        runtime_options.entrypoint_args = Some(args);
        runtime_options.data_session = self.data_session.clone();

        let runtime = RuntimeEngine::new(runtime_options);
        let mut base_host = self.make_base_host();
        let mut mock_host = MockingCapabilityHost::new(
            base_host.as_mut(),
            self.mock_rules.clone(),
            Arc::clone(&self.recorded_calls),
        );

        let (state, exec_result) = runtime
            .execute_artifact(&artifact, &mut mock_host)
            .map_err(|e| format!("runtime error executing '{name}': {e}"))?;

        if matches!(exec_result.outcome, ExecutionOutcome::Succeeded) {
            Ok(ExecOutcome::Ok(state.current))
        } else {
            let msg = exec_result
                .message
                .unwrap_or_else(|| format!("{:?}", exec_result.outcome));
            Ok(ExecOutcome::Failed {
                error_type: None,
                message: msg,
            })
        }
    }

    fn exec_statement_fn(
        &mut self,
        hir_fn: &HirExecutable,
        args: &JsonValue,
    ) -> Result<ExecOutcome, String> {
        let mut env: HashMap<String, CowValue> = HashMap::new();
        let arg_obj = args.as_object();
        for param in &hir_fn.params {
            let val = arg_obj
                .and_then(|m| m.get(&param.name))
                .cloned()
                .or_else(|| param.default.clone())
                .ok_or_else(|| {
                    format!(
                        "missing required argument '{}' for '{}'",
                        param.name, hir_fn.name
                    )
                })?;
            env.insert(
                param.name.clone(),
                coerce_cow_to_type(CowValue::from_json(&val), &param.type_ref),
            );
        }

        let mut base_host = self.make_base_host();
        let mut policy_host = PolicyCapabilityHost {
            inner: base_host.as_mut(),
            guard: self.engine.runtime_options.policy_guard.clone(),
            registry: self.engine.runtime_options.module_registry.clone(),
        };
        let mut mock_host = MockingCapabilityHost::new(
            &mut policy_host,
            self.mock_rules.clone(),
            Arc::clone(&self.recorded_calls),
        );

        match eval_stmt_block(
            &hir_fn.statements,
            &mut env,
            self.compilation,
            &mut mock_host,
        ) {
            StmtFlow::Next | StmtFlow::Break | StmtFlow::Continue => {
                Ok(ExecOutcome::Ok(JsonValue::Null))
            }
            StmtFlow::Return(v) => Ok(ExecOutcome::Ok(v.to_json())),
            StmtFlow::Fail {
                error_type,
                message,
            } => Ok(ExecOutcome::Failed {
                error_type,
                message,
            }),
        }
    }

    fn eval_expr(&mut self, expr: &TestExpr) -> Result<JsonValue, String> {
        match expr {
            TestExpr::Value(v) => self.eval_value(v),
            TestExpr::Called(cap) => {
                let count = self
                    .recorded_calls
                    .lock()
                    .map(|log| {
                        log.iter()
                            .filter(|c| cap_ref_matches(cap, c.module.as_deref(), &c.op))
                            .count()
                    })
                    .unwrap_or(0);
                Ok(JsonValue::from(count as i64))
            }
            TestExpr::Refused { action, args } => {
                let call = TestRunCall {
                    target: Some(action.clone()),
                    type_args: Vec::new(),
                    args: args.clone(),
                };
                match self.exec_run_call(&call)? {
                    ExecOutcome::Ok(_) => Ok(JsonValue::Bool(false)),
                    ExecOutcome::Failed { .. } => Ok(JsonValue::Bool(true)),
                }
            }
            TestExpr::Fails(call) => match self.exec_run_call(call)? {
                ExecOutcome::Ok(_) => Ok(JsonValue::Bool(false)),
                ExecOutcome::Failed { .. } => Ok(JsonValue::Bool(true)),
            },
            TestExpr::Throws { error_type, call } => match self.exec_run_call(call)? {
                ExecOutcome::Ok(_) => Ok(JsonValue::Bool(false)),
                ExecOutcome::Failed {
                    error_type: got,
                    message,
                } => match error_type {
                    None => Ok(JsonValue::Bool(true)),
                    Some(want) => Ok(JsonValue::Bool(
                        got.as_deref() == Some(want.as_str()) || message.contains(want.as_str()),
                    )),
                },
            },
            TestExpr::StructLit { fields, .. } | TestExpr::Object(fields) => {
                let mut map = Map::new();
                for (k, v) in fields {
                    map.insert(k.clone(), self.eval_expr(v)?);
                }
                Ok(JsonValue::Object(map))
            }
            TestExpr::List(items) | TestExpr::Tuple(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.eval_expr(item)?);
                }
                Ok(JsonValue::Array(out))
            }
            TestExpr::TupleIndex { tuple, index } => {
                let tv = self.eval_expr(tuple)?;
                let Some(items) = tv.as_array() else {
                    return Err(format!(
                        "tuple index '.{index}' requires a tuple, found {tv}"
                    ));
                };
                items.get(*index).cloned().ok_or_else(|| {
                    format!("tuple index '.{index}' out of bounds (len {})", items.len())
                })
            }
            TestExpr::VariantTuple { variant, args, .. } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval_expr(a)?);
                }
                Ok(serde_json::json!({ "$variant": variant, "$values": vals }))
            }
            TestExpr::VariantRecord {
                variant, fields, ..
            } => {
                let mut map = Map::new();
                map.insert("$variant".to_string(), JsonValue::String(variant.clone()));
                for (k, v) in fields {
                    map.insert(k.clone(), self.eval_expr(v)?);
                }
                Ok(JsonValue::Object(map))
            }
            TestExpr::Map(entries) => {
                let mut pairs = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    pairs.push((self.eval_expr(k)?, self.eval_expr(v)?));
                }
                Ok(build_test_map(pairs))
            }
            TestExpr::Set(items) => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    vals.push(self.eval_expr(item)?);
                }
                Ok(build_test_set(vals))
            }
            TestExpr::MethodCall {
                receiver,
                method,
                args,
            } => {
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(self.eval_expr(a)?);
                }
                if let TestExpr::Value(Value::Symbol(ns)) = receiver.as_ref()
                    && self.lookup_name(ns).is_none()
                    && matches!(ns.as_str(), "char" | "bytes" | "str")
                {
                    return eval_test_builtin(ns, method, &arg_vals);
                }
                let recv = self.eval_expr(receiver)?;
                eval_test_method(&recv, method, &arg_vals)
            }
            TestExpr::Unary { op, expr } => {
                let v = self.eval_expr(expr)?;
                eval_unary_json(*op, &v)
            }
            TestExpr::Cast { expr, target_ty } => {
                let v = self.eval_expr(expr)?;
                eval_json_cast(&v, target_ty)
            }
            TestExpr::Binary { op, left, right } => {
                let l = self.eval_expr(left)?;
                if *op == BinaryOp::And && l == JsonValue::Bool(false) {
                    return Ok(JsonValue::Bool(false));
                }
                if *op == BinaryOp::Or && l == JsonValue::Bool(true) {
                    return Ok(JsonValue::Bool(true));
                }
                if *op == BinaryOp::Coalesce {
                    return if l.is_null() {
                        self.eval_expr(right)
                    } else {
                        Ok(l)
                    };
                }
                let r = self.eval_expr(right)?;
                eval_binary_json(*op, &l, &r)
            }
            TestExpr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                let c = self.eval_expr(cond)?;
                if c == JsonValue::Bool(true) {
                    self.eval_expr(then_expr)
                } else {
                    self.eval_expr(else_expr)
                }
            }
        }
    }

    fn lookup_name(&self, name: &str) -> Option<JsonValue> {
        if let Some(v) = self.locals.get(name) {
            return Some(v.clone());
        }
        if name == "result" {
            return Some(self.last_result.clone());
        }
        if let TargetMode::Store(store_name) = &self.mode
            && let Some(session) = &self.store_session
            && let Ok(JsonValue::Object(map)) = session.snapshot(store_name)
            && let Some(v) = map.get(name)
        {
            return Some(v.clone());
        }
        None
    }

    fn lookup_path(&self, path: &str) -> Option<JsonValue> {
        let mut segments = path.split('.');
        let head = segments.next()?;
        let mut cur = if head == "state" {
            if let TargetMode::Store(store_name) = &self.mode {
                self.store_session
                    .as_ref()
                    .and_then(|s| s.snapshot(store_name).ok())?
            } else {
                self.last_result.clone()
            }
        } else {
            self.lookup_name(head)?
        };
        for seg in segments {
            cur = cur.get(seg)?.clone();
        }
        Some(cur)
    }

    fn eval_value(&self, val: &Value) -> Result<JsonValue, String> {
        match val {
            Value::None => Ok(JsonValue::Null),
            Value::Bool(b) => Ok(JsonValue::Bool(*b)),
            Value::Int(i) => Ok(JsonValue::from(*i)),
            Value::UInt(u) => Ok(JsonValue::from(*u)),
            Value::SizedInt { bits, kind } => {
                if kind.is_unsigned_int() {
                    Ok(JsonValue::from(kind.normalize_bits(*bits)))
                } else {
                    Ok(JsonValue::from(kind.normalize_bits(*bits) as i64))
                }
            }
            Value::Float(f) => Ok(JsonValue::from(*f)),
            Value::SizedFloat { value, .. } => Ok(JsonValue::from(*value)),
            Value::String(s) => Ok(JsonValue::String(s.clone())),
            Value::Char(c) => Ok(JsonValue::String(c.to_string())),
            Value::Variable(name) => self
                .lookup_path(name)
                .ok_or_else(|| format!("undefined variable '${name}' in test")),
            Value::Symbol(sym) => Ok(self
                .lookup_name(sym)
                .unwrap_or_else(|| JsonValue::String(sym.clone()))),
            Value::Path(path) => self
                .lookup_path(path)
                .ok_or_else(|| format!("undefined path '{path}' in test")),
            Value::List(items) | Value::Tuple(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.eval_value(item)?);
                }
                Ok(JsonValue::Array(out))
            }
            Value::Variant {
                enum_name,
                variant,
                payload,
            } => match payload {
                grapheme_compiler::ast::ValueVariantPayload::Unit => {
                    if is_unit_only_enum(self.compilation, enum_name) {
                        Ok(JsonValue::String(variant.clone()))
                    } else {
                        Ok(serde_json::json!({ "$variant": variant }))
                    }
                }
                grapheme_compiler::ast::ValueVariantPayload::Tuple(elems) => {
                    let mut vals = Vec::with_capacity(elems.len());
                    for elem in elems {
                        vals.push(self.eval_value(elem)?);
                    }
                    Ok(serde_json::json!({ "$variant": variant, "$values": vals }))
                }
                grapheme_compiler::ast::ValueVariantPayload::Record(fields) => {
                    let mut map = Map::new();
                    map.insert("$variant".to_string(), JsonValue::String(variant.clone()));
                    for (k, v) in fields {
                        map.insert(k.clone(), self.eval_value(v)?);
                    }
                    Ok(JsonValue::Object(map))
                }
            },
            Value::Map { entries, .. } => {
                let mut pairs = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    pairs.push((self.eval_value(k)?, self.eval_value(v)?));
                }
                Ok(build_test_map(pairs))
            }
            Value::Set { items, .. } => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    vals.push(self.eval_value(item)?);
                }
                Ok(build_test_set(vals))
            }
            Value::Object(fields) => {
                let mut map = Map::new();
                for (k, v) in fields {
                    map.insert(k.clone(), self.eval_value(v)?);
                }
                Ok(JsonValue::Object(map))
            }
            Value::Expr(expr) => match expr.as_ref() {
                ValueExpr::Unary(op, inner) => {
                    let v = self.eval_value(inner)?;
                    eval_unary_json(*op, &v)
                }
                ValueExpr::Binary(op, l, r) => {
                    let lv = self.eval_value(l)?;
                    let rv = self.eval_value(r)?;
                    eval_binary_json(*op, &lv, &rv)
                }
                ValueExpr::Cast { expr, target_ty } => {
                    let v = self.eval_value(expr)?;
                    eval_json_cast(&v, target_ty)
                }
                ValueExpr::If(c, t, e) => {
                    if self.eval_value(c)? == JsonValue::Bool(true) {
                        self.eval_value(t)
                    } else {
                        self.eval_value(e)
                    }
                }
                ValueExpr::TupleIndex { tuple, index } => {
                    let tv = self.eval_value(tuple)?;
                    let Some(items) = tv.as_array() else {
                        return Err(format!(
                            "tuple index '.{index}' requires a tuple, found {tv}"
                        ));
                    };
                    items.get(*index).cloned().ok_or_else(|| {
                        format!("tuple index '.{index}' out of bounds (len {})", items.len())
                    })
                }
                ValueExpr::MethodCall {
                    receiver,
                    method,
                    args,
                } => {
                    let mut arg_vals = Vec::with_capacity(args.len());
                    for a in args {
                        arg_vals.push(self.eval_value(a)?);
                    }
                    if let Value::Symbol(ns) = receiver.as_ref()
                        && self.lookup_name(ns).is_none()
                        && matches!(ns.as_str(), "char" | "bytes" | "str")
                    {
                        return eval_test_builtin(ns, method, &arg_vals);
                    }
                    let recv = self.eval_value(receiver)?;
                    eval_test_method(&recv, method, &arg_vals)
                }
            },
            Value::Length(_) => Err("style length is not a runtime test value".to_string()),
        }
    }
}

fn cap_ref_matches(cap: &CapRef, module: Option<&str>, op: &str) -> bool {
    if module != Some(cap.module.as_str()) {
        return false;
    }
    match &cap.op {
        Some(target_op) => target_op == op,
        None => true,
    }
}

// ── Lightweight Statement-Body Interpreter (for `test`) ───────

enum StmtFlow {
    Next,
    Break,
    Continue,
    Return(CowValue),
    Fail {
        error_type: Option<String>,
        message: String,
    },
}

fn given_keys_are_tables(
    compilation: &CompilationArtifact,
    tables: &Map<String, JsonValue>,
) -> bool {
    !tables.is_empty() && database_for_tables(compilation, tables).is_some()
}

fn database_for_tables(
    compilation: &CompilationArtifact,
    tables: &Map<String, JsonValue>,
) -> Option<String> {
    compilation.mir.databases.iter().find_map(|db| {
        if tables
            .keys()
            .all(|key| db.tables.iter().any(|table| table.name == *key))
        {
            Some(db.name.clone())
        } else {
            None
        }
    })
}

fn is_unit_only_enum(compilation: &CompilationArtifact, enum_name: &str) -> bool {
    compilation
        .hir
        .enum_defs
        .iter()
        .find(|e| e.name == enum_name)
        .is_none_or(|e| e.is_unit_only())
}

fn match_pattern_arm(
    pattern: &MatchPattern,
    res: &Result<CowValue, StmtFlow>,
    arm_env: &mut HashMap<String, CowValue>,
    compilation: &CompilationArtifact,
) -> bool {
    match (pattern, res) {
        (MatchPattern::Wildcard, _) => true,
        (MatchPattern::None, Ok(CowValue::None)) => true,
        (MatchPattern::None, Ok(_)) => false,
        (MatchPattern::Literal(val), Ok(v)) => match (val, v) {
            (Value::Char(expected), CowValue::Char(actual)) => expected == actual,
            (Value::Int(expected), actual) if actual.as_i128().is_some() => {
                Some(*expected as i128) == actual.as_i128()
            }
            (Value::UInt(expected), actual) if actual.as_i128().is_some() => {
                Some(*expected as i128) == actual.as_i128()
            }
            (Value::SizedInt { bits, kind }, actual) if actual.as_i128().is_some() => {
                Some(kind.bits_to_i128(*bits)) == actual.as_i128()
            }
            (Value::Bool(expected), CowValue::Bool(actual)) => expected == actual,
            (Value::String(expected), actual) => actual.as_str() == Some(expected.as_str()),
            _ => false,
        },
        (MatchPattern::Or(alts), _) => alts
            .iter()
            .any(|alt| match_pattern_arm(alt, res, arm_env, compilation)),
        (
            MatchPattern::Type { name, binding },
            Err(StmtFlow::Fail {
                error_type,
                message,
            }),
        ) if error_type.as_deref() == Some(name.as_str()) => {
            if binding != "_" {
                let mut fields = BTreeMap::new();
                fields.insert(
                    "message".to_string(),
                    CowValue::String(CowString::new(message.clone())),
                );
                arm_env.insert(binding.clone(), CowValue::Record(CowRecord::new(fields)));
            }
            true
        }
        (MatchPattern::Type { binding, .. }, Ok(v)) => {
            if binding != "_" {
                arm_env.insert(binding.clone(), v.clone());
            }
            true
        }
        (MatchPattern::VariantUnit { variant, .. }, Ok(v))
            if v.as_str() == Some(variant.as_str()) =>
        {
            true
        }
        (MatchPattern::VariantUnit { variant, .. }, Ok(CowValue::Record(rec))) => {
            rec.get("$variant").and_then(CowValue::as_str) == Some(variant.as_str())
        }
        (
            MatchPattern::VariantTuple {
                enum_name,
                variant,
                bindings,
            },
            res,
        ) => {
            if bindings.len() == 1
                && !compilation
                    .hir
                    .enum_defs
                    .iter()
                    .any(|e| e.name == *enum_name)
            {
                let full = format!("{enum_name}::{variant}");
                let fallback = MatchPattern::Type {
                    name: full,
                    binding: bindings[0].clone(),
                };
                return match_pattern_arm(&fallback, res, arm_env, compilation);
            }
            let Ok(CowValue::Record(rec)) = res else {
                return false;
            };
            if rec.get("$variant").and_then(CowValue::as_str) != Some(variant.as_str()) {
                return false;
            }
            let vals: &[CowValue] = match rec.get("$values") {
                Some(CowValue::List(l)) => l.as_slice(),
                Some(CowValue::Tuple(t)) => t.as_slice(),
                _ => return false,
            };
            if vals.len() != bindings.len() {
                return false;
            }
            for (b, val) in bindings.iter().zip(vals.iter()) {
                if b != "_" {
                    arm_env.insert(b.clone(), val.clone());
                }
            }
            true
        }
        (
            MatchPattern::VariantRecord {
                variant, fields, ..
            },
            Ok(CowValue::Record(rec)),
        ) => {
            if rec.get("$variant").and_then(CowValue::as_str) != Some(variant.as_str()) {
                return false;
            }
            for (field_name, binding) in fields {
                if binding != "_" {
                    arm_env.insert(
                        binding.clone(),
                        rec.get(field_name).cloned().unwrap_or(CowValue::None),
                    );
                }
            }
            true
        }
        _ => false,
    }
}

fn drop_added_locals(env: &mut HashMap<String, CowValue>, outer_keys: &HashSet<String>) {
    let added: Vec<String> = env
        .keys()
        .filter(|k| !outer_keys.contains(*k))
        .cloned()
        .collect();
    for k in added {
        if env.remove(&k).is_some() {
            record_drop();
        }
    }
}

fn eval_stmt_block(
    stmts: &[Stmt],
    env: &mut HashMap<String, CowValue>,
    compilation: &CompilationArtifact,
    host: &mut dyn CapabilityHost,
) -> StmtFlow {
    for stmt in stmts {
        match stmt {
            Stmt::Let { name, ty, expr, .. } => match eval_sexpr(expr, env, compilation, host) {
                Ok(v) => {
                    let coerced = match ty {
                        Some(ty_ref) => coerce_cow_to_type(v, ty_ref),
                        None => v,
                    };
                    env.insert(name.clone(), coerced);
                }
                Err(fail) => return fail,
            },
            Stmt::LetTuple { names, expr, .. } => match eval_sexpr(expr, env, compilation, host) {
                Ok(CowValue::Tuple(items)) => {
                    if items.len() != names.len() {
                        return StmtFlow::Fail {
                            error_type: None,
                            message: format!(
                                "tuple destructuring expected {} elements, found {}",
                                names.len(),
                                items.len()
                            ),
                        };
                    }
                    for (name, val) in names.iter().zip(items.iter()) {
                        if name != "_" {
                            env.insert(name.clone(), val.clone());
                        }
                    }
                }
                Ok(CowValue::List(items)) => {
                    if items.len() != names.len() {
                        return StmtFlow::Fail {
                            error_type: None,
                            message: format!(
                                "tuple destructuring expected {} elements, found {}",
                                names.len(),
                                items.len()
                            ),
                        };
                    }
                    for (name, val) in names.iter().zip(items.as_slice().iter()) {
                        if name != "_" {
                            env.insert(name.clone(), val.clone());
                        }
                    }
                }
                Ok(other) => {
                    return StmtFlow::Fail {
                        error_type: None,
                        message: format!(
                            "cannot destructure non-tuple value {:?}",
                            other.to_json()
                        ),
                    };
                }
                Err(fail) => return fail,
            },
            Stmt::Assign {
                target,
                fields,
                expr,
                ..
            } => {
                // In-place COW reuse: for `x = x.method(args)` (e.g. `tokens = tokens.push(v)`),
                // evaluate `args` first, then move `x` out of `env` so `RC == 1` stays unique
                // and mutates in place without a spurious COW detach (while still detaching if aliased).
                let val_res = if fields.is_empty()
                    && let SExpr::MethodCall {
                        receiver,
                        method,
                        args,
                    } = expr
                    && matches!(receiver.as_ref(), SExpr::Name(n) if n == target)
                    && env.contains_key(target)
                {
                    let mut arg_vals = Vec::with_capacity(args.len());
                    let mut arg_err = None;
                    for (_, e) in args {
                        match eval_sexpr(e, env, compilation, host) {
                            Ok(v) => arg_vals.push(v),
                            Err(fail) => {
                                arg_err = Some(fail);
                                break;
                            }
                        }
                    }
                    if let Some(fail) = arg_err {
                        Err(fail)
                    } else if let Some(recv) = env.remove(target) {
                        eval_cow_method(recv, method, &arg_vals).map_err(|m| StmtFlow::Fail {
                            error_type: None,
                            message: m,
                        })
                    } else {
                        eval_sexpr(expr, env, compilation, host)
                    }
                } else {
                    eval_sexpr(expr, env, compilation, host)
                };
                match val_res {
                    Ok(v) => {
                        if let Err(msg) = assign_env_place(env, target, fields, v) {
                            return StmtFlow::Fail {
                                error_type: None,
                                message: msg,
                            };
                        }
                    }
                    Err(fail) => return fail,
                }
            }
            Stmt::While {
                cond, max, body, ..
            } => {
                const MAX_WHILE_ITERS: usize = 1_000_000;
                let max_cap: Option<usize> = if let Some(max_expr) = max {
                    match eval_sexpr(max_expr, env, compilation, host) {
                        Ok(CowValue::Int(n)) => Some(n.max(0) as usize),
                        Ok(other) => {
                            return StmtFlow::Fail {
                                error_type: None,
                                message: format!(
                                    "@max(...) bound evaluated to non-Int {:?}",
                                    other.to_json()
                                ),
                            };
                        }
                        Err(fail) => return fail,
                    }
                } else {
                    None
                };
                let mut iters = 0usize;
                loop {
                    if let Some(limit) = max_cap
                        && iters >= limit
                    {
                        break;
                    }
                    match eval_sexpr(cond, env, compilation, host) {
                        Ok(CowValue::Bool(true)) => {}
                        Ok(CowValue::Bool(false)) => break,
                        Ok(other) => {
                            return StmtFlow::Fail {
                                error_type: None,
                                message: format!(
                                    "while condition evaluated to non-Bool {:?}",
                                    other.to_json()
                                ),
                            };
                        }
                        Err(fail) => return fail,
                    }
                    iters += 1;
                    if max_cap.is_none() && iters > MAX_WHILE_ITERS {
                        return StmtFlow::Fail {
                            error_type: None,
                            message: format!(
                                "while loop exceeded iteration limit ({MAX_WHILE_ITERS})"
                            ),
                        };
                    }
                    let outer_keys: HashSet<String> = env.keys().cloned().collect();
                    let flow = eval_stmt_block(body, env, compilation, host);
                    drop_added_locals(env, &outer_keys);
                    match flow {
                        StmtFlow::Next | StmtFlow::Continue => {}
                        StmtFlow::Break => break,
                        other => return other,
                    }
                }
            }
            Stmt::Loop { max, body, .. } => {
                const MAX_LOOP_ITERS: usize = 1_000_000;
                let max_cap: Option<usize> = if let Some(max_expr) = max {
                    match eval_sexpr(max_expr, env, compilation, host) {
                        Ok(CowValue::Int(n)) => Some(n.max(0) as usize),
                        Ok(other) => {
                            return StmtFlow::Fail {
                                error_type: None,
                                message: format!(
                                    "@max(...) bound evaluated to non-Int {:?}",
                                    other.to_json()
                                ),
                            };
                        }
                        Err(fail) => return fail,
                    }
                } else {
                    None
                };
                let mut iters = 0usize;
                loop {
                    if let Some(limit) = max_cap
                        && iters >= limit
                    {
                        break;
                    }
                    iters += 1;
                    if max_cap.is_none() && iters > MAX_LOOP_ITERS {
                        return StmtFlow::Fail {
                            error_type: None,
                            message: format!("loop exceeded iteration limit ({MAX_LOOP_ITERS})"),
                        };
                    }
                    let outer_keys: HashSet<String> = env.keys().cloned().collect();
                    let flow = eval_stmt_block(body, env, compilation, host);
                    drop_added_locals(env, &outer_keys);
                    match flow {
                        StmtFlow::Next | StmtFlow::Continue => {}
                        StmtFlow::Break => break,
                        other => return other,
                    }
                }
            }
            Stmt::For {
                binding,
                iterable,
                body,
                ..
            } => {
                let items: Vec<CowValue> = match iterable {
                    ForIterable::Range {
                        start,
                        end,
                        inclusive,
                    } => {
                        let s = match eval_sexpr(start, env, compilation, host) {
                            Ok(CowValue::Int(i)) => i,
                            Ok(other) => {
                                return StmtFlow::Fail {
                                    error_type: None,
                                    message: format!(
                                        "for range start evaluated to non-Int {:?}",
                                        other.to_json()
                                    ),
                                };
                            }
                            Err(fail) => return fail,
                        };
                        let e = match eval_sexpr(end, env, compilation, host) {
                            Ok(CowValue::Int(i)) => i,
                            Ok(other) => {
                                return StmtFlow::Fail {
                                    error_type: None,
                                    message: format!(
                                        "for range end evaluated to non-Int {:?}",
                                        other.to_json()
                                    ),
                                };
                            }
                            Err(fail) => return fail,
                        };
                        if *inclusive {
                            (s..=e).map(CowValue::Int).collect()
                        } else {
                            (s..e).map(CowValue::Int).collect()
                        }
                    }
                    ForIterable::Collection(expr) => match eval_sexpr(expr, env, compilation, host)
                    {
                        Ok(CowValue::List(list)) => list.as_slice().to_vec(),
                        Ok(CowValue::Set(set)) => set.as_slice().to_vec(),
                        Ok(CowValue::Map(map)) => map
                            .iter()
                            .map(|(k, v)| CowValue::Tuple(Arc::new(vec![k.clone(), v.clone()])))
                            .collect(),
                        Ok(CowValue::Record(rec)) => {
                            if rec.fields().len() == 1
                                && let Some(CowValue::List(pairs)) = rec.get("$map")
                            {
                                pairs
                                    .as_slice()
                                    .iter()
                                    .filter_map(|p| match p {
                                        CowValue::List(kv) if kv.len() == 2 => {
                                            Some(CowValue::Tuple(Arc::new(kv.as_slice().to_vec())))
                                        }
                                        CowValue::Tuple(kv) if kv.len() == 2 => {
                                            Some(CowValue::Tuple(Arc::clone(kv)))
                                        }
                                        _ => None,
                                    })
                                    .collect()
                            } else {
                                rec.fields()
                                    .iter()
                                    .map(|(k, v)| {
                                        CowValue::Tuple(Arc::new(vec![
                                            CowValue::String(CowString::new(k.clone())),
                                            v.clone(),
                                        ]))
                                    })
                                    .collect()
                            }
                        }
                        Ok(CowValue::String(s)) => s.as_str().chars().map(CowValue::Char).collect(),
                        Ok(CowValue::StrSlice(s)) => {
                            s.as_str().chars().map(CowValue::Char).collect()
                        }
                        Ok(CowValue::Bytes(b)) => b
                            .as_slice()
                            .iter()
                            .map(|byte| CowValue::Int(*byte as i64))
                            .collect(),
                        Ok(CowValue::BytesSlice(b)) => b
                            .as_slice()
                            .iter()
                            .map(|byte| CowValue::Int(*byte as i64))
                            .collect(),
                        Ok(other) => {
                            return StmtFlow::Fail {
                                error_type: None,
                                message: format!(
                                    "cannot iterate over non-iterable value {:?}",
                                    other.to_json()
                                ),
                            };
                        }
                        Err(fail) => return fail,
                    },
                };

                for (idx, item) in items.into_iter().enumerate() {
                    let outer_keys: HashSet<String> = env.keys().cloned().collect();
                    match binding {
                        ForBinding::Single(name) => {
                            if name != "_" {
                                env.insert(name.clone(), item);
                            }
                        }
                        ForBinding::Ref(name) => {
                            if name != "_" {
                                env.insert(name.clone(), item.borrow_ref());
                            }
                        }
                        ForBinding::Indexed { item: name, index } => {
                            if name != "_" {
                                env.insert(name.clone(), item);
                            }
                            if index != "_" {
                                env.insert(index.clone(), CowValue::Int(idx as i64));
                            }
                        }
                        ForBinding::Tuple(names) => match item {
                            CowValue::Tuple(elems) if elems.len() == names.len() => {
                                for (name, val) in names.iter().zip(elems.iter()) {
                                    if name != "_" {
                                        env.insert(name.clone(), val.clone());
                                    }
                                }
                            }
                            other => {
                                drop_added_locals(env, &outer_keys);
                                return StmtFlow::Fail {
                                    error_type: None,
                                    message: format!(
                                        "cannot destructure tuple binding from {:?}",
                                        other.to_json()
                                    ),
                                };
                            }
                        },
                    }
                    let flow = eval_stmt_block(body, env, compilation, host);
                    drop_added_locals(env, &outer_keys);
                    match flow {
                        StmtFlow::Next | StmtFlow::Continue => {}
                        StmtFlow::Break => break,
                        other => return other,
                    }
                }
            }
            Stmt::Break { .. } => return StmtFlow::Break,
            Stmt::Continue { .. } => return StmtFlow::Continue,
            Stmt::Assert { cond, message, .. } => match eval_sexpr(cond, env, compilation, host) {
                Ok(CowValue::Bool(true)) => {}
                Ok(other) => {
                    let msg = message
                        .as_deref()
                        .map(|m| format!("assertion failed: {m}"))
                        .unwrap_or_else(|| format!("assertion failed (got {})", other.to_json()));
                    return StmtFlow::Fail {
                        error_type: Some("AssertionError".to_string()),
                        message: msg,
                    };
                }
                Err(fail) => return fail,
            },
            Stmt::Fail { name, fields, .. } => {
                let mut msg = name.clone();
                for (k, e) in fields {
                    if let Ok(v) = eval_sexpr(e, env, compilation, host)
                        && k == "message"
                        && let Some(s) = v.as_str()
                    {
                        msg = s.to_string();
                    }
                }
                return StmtFlow::Fail {
                    error_type: Some(name.clone()),
                    message: msg,
                };
            }
            Stmt::Return { expr, .. } => {
                let val = match expr {
                    Some(e) => match eval_sexpr(e, env, compilation, host) {
                        Ok(v) => v,
                        Err(fail) => return fail,
                    },
                    None => CowValue::None,
                };
                return StmtFlow::Return(val);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                let branch = match cond {
                    Cond::Expr(ce) => match eval_sexpr(ce, env, compilation, host) {
                        Ok(v) => v == CowValue::Bool(true),
                        Err(fail) => return fail,
                    },
                    Cond::IsNone { expr } => match eval_sexpr(expr, env, compilation, host) {
                        Ok(v) => matches!(v, CowValue::None),
                        Err(fail) => return fail,
                    },
                    Cond::Is {
                        expr,
                        ty_name,
                        binding,
                    } => match eval_sexpr(expr, env, compilation, host) {
                        Ok(v) => {
                            let matched = match &v {
                                CowValue::Record(rec) => {
                                    rec.get("__error_type").and_then(CowValue::as_str)
                                        == Some(ty_name.as_str())
                                }
                                _ => false,
                            };
                            if matched {
                                env.insert(binding.clone(), v);
                            }
                            matched
                        }
                        Err(StmtFlow::Fail {
                            error_type,
                            message,
                        }) if error_type.as_deref() == Some(ty_name.as_str()) => {
                            let mut fields = BTreeMap::new();
                            fields.insert(
                                "message".to_string(),
                                CowValue::String(CowString::new(message)),
                            );
                            env.insert(binding.clone(), CowValue::Record(CowRecord::new(fields)));
                            true
                        }
                        Err(fail) => return fail,
                    },
                };
                if branch {
                    match eval_stmt_block(then_body, env, compilation, host) {
                        StmtFlow::Next => {}
                        other => return other,
                    }
                } else if let Some(eb) = else_body {
                    match eval_stmt_block(eb, env, compilation, host) {
                        StmtFlow::Next => {}
                        other => return other,
                    }
                }
            }
            Stmt::Match {
                scrutinee, arms, ..
            } => {
                let res = eval_sexpr(scrutinee, env, compilation, host);
                for arm in arms {
                    let mut arm_env = env.clone();
                    if match_pattern_arm(&arm.pattern, &res, &mut arm_env, compilation) {
                        let flow = if let Some(b) = &arm.block {
                            eval_stmt_block(b, &mut arm_env, compilation, host)
                        } else if let Some(e) = &arm.expr {
                            match eval_sexpr(e, &mut arm_env, compilation, host) {
                                Ok(_) => StmtFlow::Next,
                                Err(fail) => fail,
                            }
                        } else {
                            StmtFlow::Next
                        };
                        for (k, v) in env.iter_mut() {
                            if let Some(updated) = arm_env.remove(k) {
                                *v = updated;
                            }
                        }
                        match flow {
                            StmtFlow::Next => break,
                            other => return other,
                        }
                    }
                }
            }
            Stmt::Expr { expr, .. } => {
                if let Err(fail) = eval_sexpr(expr, env, compilation, host) {
                    return fail;
                }
            }
        }
    }
    StmtFlow::Next
}

/// Enforce [`PolicyGuard`] on statement-body capability calls so typed
/// `std::http` / `std::io` / `std::sql` wrappers cannot bypass host policy.
struct PolicyCapabilityHost<'a> {
    inner: &'a mut dyn CapabilityHost,
    guard: PolicyGuard,
    registry: ModuleRegistry,
}

impl CapabilityHost for PolicyCapabilityHost<'_> {
    fn call(&mut self, call: &CapabilityCall) -> Result<JsonValue, HostCallError> {
        if let Some(resolved) =
            self.registry
                .resolve_call(call.module.as_deref(), &call.op, &call.capability)
            && let Err(err) = self.guard.check(&resolved, &call.args)
        {
            return Err(HostCallError::Fatal(err.to_string()));
        }
        self.inner.call(call)
    }

    fn enter_call(&mut self, name: &str, kind: &grapheme_artifact::MirFunctionKind) {
        self.inner.enter_call(name, kind);
    }

    fn leave_call(&mut self, name: &str, failed: bool) -> Result<(), HostCallError> {
        self.inner.leave_call(name, failed)
    }

    fn refuse_call(&mut self, module: Option<&str>, op: &str, args: &JsonValue, message: &str) {
        self.inner.refuse_call(module, op, args, message);
    }
}

fn eval_sexpr(
    expr: &SExpr,
    env: &mut HashMap<String, CowValue>,
    compilation: &CompilationArtifact,
    host: &mut dyn CapabilityHost,
) -> Result<CowValue, StmtFlow> {
    match expr {
        SExpr::Value(v) => eval_plain_cow_value(v, env, compilation).map_err(|m| StmtFlow::Fail {
            error_type: None,
            message: m,
        }),
        SExpr::Name(name) => {
            if let Some(v) = env.get(name) {
                return Ok(v.clone());
            }
            if let Some((enum_name, variant)) = name.split_once("::")
                && let Some(edef) = compilation
                    .hir
                    .enum_defs
                    .iter()
                    .find(|e| e.name == enum_name)
            {
                if edef.is_unit_only() {
                    return Ok(CowValue::String(CowString::new(variant.to_string())));
                }
                let mut fields = BTreeMap::new();
                fields.insert(
                    "$variant".to_string(),
                    CowValue::String(CowString::new(variant.to_string())),
                );
                return Ok(CowValue::Record(CowRecord::new(fields)));
            }
            Ok(CowValue::String(CowString::new(name.clone())))
        }
        SExpr::Field { base, field } => {
            if let SExpr::Name(enum_name) = base.as_ref()
                && !env.contains_key(enum_name)
                && let Some(edef) = compilation
                    .hir
                    .enum_defs
                    .iter()
                    .find(|e| e.name == *enum_name && e.members.iter().any(|v| v == field))
            {
                if edef.is_unit_only() {
                    return Ok(CowValue::String(CowString::new(field.clone())));
                }
                let mut fields = BTreeMap::new();
                fields.insert(
                    "$variant".to_string(),
                    CowValue::String(CowString::new(field.clone())),
                );
                return Ok(CowValue::Record(CowRecord::new(fields)));
            }
            let bv = eval_sexpr(base, env, compilation, host)?;
            match &bv {
                CowValue::Record(rec) => Ok(rec.get(field).cloned().unwrap_or(CowValue::None)),
                _ => Ok(CowValue::None),
            }
        }
        SExpr::Struct { name, fields, .. } => {
            let mut map = BTreeMap::new();
            if let Some((enum_name, variant)) = name.split_once("::")
                && compilation
                    .hir
                    .enum_defs
                    .iter()
                    .any(|e| e.name == enum_name)
            {
                map.insert(
                    "$variant".to_string(),
                    CowValue::String(CowString::new(variant.to_string())),
                );
            }
            for (k, e) in fields {
                map.insert(k.clone(), eval_sexpr(e, env, compilation, host)?);
            }
            Ok(CowValue::Record(CowRecord::new(map)))
        }
        SExpr::Object(fields) => {
            let mut map = BTreeMap::new();
            for (k, e) in fields {
                map.insert(k.clone(), eval_sexpr(e, env, compilation, host)?);
            }
            Ok(CowValue::Record(CowRecord::new(map)))
        }
        SExpr::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(eval_sexpr(item, env, compilation, host)?);
            }
            Ok(CowValue::List(CowList::new(out)))
        }
        SExpr::Tuple(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(eval_sexpr(item, env, compilation, host)?);
            }
            Ok(CowValue::Tuple(Arc::new(out)))
        }
        SExpr::TupleIndex { tuple, index } => {
            let tv = eval_sexpr(tuple, env, compilation, host)?;
            let slice: &[CowValue] = match &tv {
                CowValue::Tuple(items) => items.as_slice(),
                CowValue::List(items) => items.as_slice(),
                other => {
                    return Err(StmtFlow::Fail {
                        error_type: None,
                        message: format!(
                            "tuple index '.{index}' requires a tuple, found {}",
                            other.to_json()
                        ),
                    });
                }
            };
            slice.get(*index).cloned().ok_or_else(|| StmtFlow::Fail {
                error_type: None,
                message: format!("tuple index '.{index}' out of bounds (len {})", slice.len()),
            })
        }
        SExpr::VariantUnit {
            enum_name, variant, ..
        } => {
            if let Some(edef) = compilation
                .hir
                .enum_defs
                .iter()
                .find(|e| e.name == *enum_name)
                && edef.is_unit_only()
            {
                return Ok(CowValue::String(CowString::new(variant.clone())));
            }
            let mut map = BTreeMap::new();
            map.insert(
                "$variant".to_string(),
                CowValue::String(CowString::new(variant.clone())),
            );
            Ok(CowValue::Record(CowRecord::new(map)))
        }
        SExpr::VariantTuple { variant, args, .. } => {
            let mut vals = Vec::with_capacity(args.len());
            for arg in args {
                vals.push(eval_sexpr(arg, env, compilation, host)?);
            }
            let mut map = BTreeMap::new();
            map.insert(
                "$variant".to_string(),
                CowValue::String(CowString::new(variant.clone())),
            );
            map.insert("$values".to_string(), CowValue::List(CowList::new(vals)));
            Ok(CowValue::Record(CowRecord::new(map)))
        }
        SExpr::Map { entries, .. } => {
            let mut pairs = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                pairs.push((
                    eval_sexpr(k, env, compilation, host)?.to_json(),
                    eval_sexpr(v, env, compilation, host)?.to_json(),
                ));
            }
            Ok(CowValue::from_json(&build_test_map(pairs)))
        }
        SExpr::Set { items, .. } => {
            let mut vals = Vec::with_capacity(items.len());
            for item in items {
                vals.push(eval_sexpr(item, env, compilation, host)?.to_json());
            }
            Ok(CowValue::from_json(&build_test_set(vals)))
        }
        SExpr::MethodCall {
            receiver,
            method,
            args,
        } => {
            if let SExpr::Name(mod_name) = receiver.as_ref()
                && !env.contains_key(mod_name)
                && matches!(mod_name.as_str(), "char" | "bytes" | "str")
            {
                let mut evaluated = Vec::with_capacity(args.len());
                for (name_opt, e) in args {
                    evaluated.push((
                        name_opt.clone(),
                        eval_sexpr(e, env, compilation, host)?.to_json(),
                    ));
                }
                let ordered = order_builtin_args(mod_name, method, &evaluated);
                let out =
                    eval_test_builtin(mod_name, method, &ordered).map_err(|m| StmtFlow::Fail {
                        error_type: None,
                        message: m,
                    })?;
                return Ok(CowValue::from_json(&out));
            }
            if let SExpr::Name(mod_name) = receiver.as_ref()
                && !env.contains_key(mod_name)
                && args.iter().all(|(n, _)| n.is_some())
            {
                let mut arg_map = Map::new();
                for (k, e) in args {
                    arg_map.insert(
                        k.clone().unwrap_or_default(),
                        eval_sexpr(e, env, compilation, host)?.to_json(),
                    );
                }
                let cap = format!("{mod_name}.{method}");
                let call = CapabilityCall {
                    module: Some(mod_name.clone()),
                    op: method.clone(),
                    capability: cap,
                    arg_count: arg_map.len() as u16,
                    args: JsonValue::Object(arg_map),
                    step_index: 0,
                };
                let out = host.call(&call).map_err(|e| match e {
                    HostCallError::Retryable(msg) | HostCallError::Fatal(msg) => StmtFlow::Fail {
                        error_type: None,
                        message: msg,
                    },
                })?;
                return Ok(CowValue::from_json(&out));
            }
            // Fast path: evaluate receiver directly without JSON serialization for zero-copy ops!
            let recv = eval_sexpr(receiver, env, compilation, host)?;
            let mut arg_vals = Vec::with_capacity(args.len());
            for (_, e) in args {
                arg_vals.push(eval_sexpr(e, env, compilation, host)?);
            }
            eval_cow_method(recv, method, &arg_vals).map_err(|m| StmtFlow::Fail {
                error_type: None,
                message: m,
            })
        }
        SExpr::Unary(op, inner) => {
            let v = eval_sexpr(inner, env, compilation, host)?;
            eval_cow_unary(*op, &v).map_err(|m| StmtFlow::Fail {
                error_type: None,
                message: m,
            })
        }
        SExpr::Cast { expr, target_ty } => {
            let v = eval_sexpr(expr, env, compilation, host)?;
            eval_cow_cast(&v, target_ty).map_err(|m| StmtFlow::Fail {
                error_type: None,
                message: m,
            })
        }
        SExpr::Binary(op, l, r) => {
            let lv = eval_sexpr(l, env, compilation, host)?;
            if *op == BinaryOp::And && lv == CowValue::Bool(false) {
                return Ok(CowValue::Bool(false));
            }
            if *op == BinaryOp::Or && lv == CowValue::Bool(true) {
                return Ok(CowValue::Bool(true));
            }
            if *op == BinaryOp::Coalesce {
                return if matches!(lv, CowValue::None) {
                    eval_sexpr(r, env, compilation, host)
                } else {
                    Ok(lv)
                };
            }
            let rv = eval_sexpr(r, env, compilation, host)?;
            eval_cow_binary(*op, &lv, &rv).map_err(|m| StmtFlow::Fail {
                error_type: None,
                message: m,
            })
        }
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            if eval_sexpr(cond, env, compilation, host)? == CowValue::Bool(true) {
                eval_sexpr(then_expr, env, compilation, host)
            } else {
                eval_sexpr(else_expr, env, compilation, host)
            }
        }
        SExpr::Question(inner) => eval_sexpr(inner, env, compilation, host),
        SExpr::Call {
            module, name, args, ..
        } => {
            if let Some(m) = module
                && matches!(m.as_str(), "char" | "bytes" | "str")
            {
                let mut evaluated = Vec::with_capacity(args.len());
                for (k, e) in args {
                    evaluated.push((
                        Some(k.clone()),
                        eval_sexpr(e, env, compilation, host)?.to_json(),
                    ));
                }
                let ordered = order_builtin_args(m, name, &evaluated);
                let out = eval_test_builtin(m, name, &ordered).map_err(|msg| StmtFlow::Fail {
                    error_type: None,
                    message: msg,
                })?;
                return Ok(CowValue::from_json(&out));
            }
            if let Some(m) = module {
                let mut arg_map = Map::new();
                for (k, e) in args {
                    arg_map.insert(k.clone(), eval_sexpr(e, env, compilation, host)?.to_json());
                }
                let cap = format!("{m}.{name}");
                let call = CapabilityCall {
                    module: Some(m.clone()),
                    op: name.clone(),
                    capability: cap,
                    arg_count: arg_map.len() as u16,
                    args: JsonValue::Object(arg_map),
                    step_index: 0,
                };
                let out = host.call(&call).map_err(|e| match e {
                    HostCallError::Retryable(msg) | HostCallError::Fatal(msg) => StmtFlow::Fail {
                        error_type: None,
                        message: msg,
                    },
                })?;
                return Ok(CowValue::from_json(&out));
            }
            let Some(callee) = compilation
                .hir
                .executable_defs
                .iter()
                .find(|e| e.name == *name)
            else {
                return Err(StmtFlow::Fail {
                    error_type: None,
                    message: format!("unknown call '{name}'"),
                });
            };

            // Two-phase call evaluation: evaluate non-`mut` value/read arguments first while
            // `env` still owns `mut` places (e.g. `self.RecordError(message: self.Peek().lexeme)`),
            // then physically move `mut` arguments out of `env` to preserve RC == 1 uniqueness!
            let mut inner_env: HashMap<String, CowValue> = HashMap::new();
            let mut mut_writebacks: Vec<(String, String, Vec<String>)> = Vec::new();
            for (arg_name, arg_expr) in args {
                let param = callee.params.iter().find(|p| &p.name == arg_name);
                if param.is_some_and(|p| p.is_mut)
                    && let SExpr::MutArg(place_expr) = arg_expr
                    && extract_sexpr_place(place_expr).is_some()
                {
                    continue;
                }
                let v = eval_sexpr(arg_expr, env, compilation, host)?;
                let v = if let Some(p) = param {
                    if matches!(p.type_ref, TypeRef::Ref(_)) {
                        v.borrow_ref()
                    } else {
                        coerce_cow_to_type(v, &p.type_ref)
                    }
                } else {
                    v
                };
                inner_env.insert(arg_name.clone(), v);
            }
            for (arg_name, arg_expr) in args {
                let param = callee.params.iter().find(|p| &p.name == arg_name);
                if param.is_some_and(|p| p.is_mut)
                    && let SExpr::MutArg(place_expr) = arg_expr
                    && let Some((root, fields)) = extract_sexpr_place(place_expr)
                {
                    let taken =
                        take_env_place(env, &root, &fields).map_err(|msg| StmtFlow::Fail {
                            error_type: None,
                            message: msg,
                        })?;
                    inner_env.insert(arg_name.clone(), taken);
                    mut_writebacks.push((arg_name.clone(), root, fields));
                }
            }
            for param in &callee.params {
                if !inner_env.contains_key(&param.name)
                    && let Some(def) = &param.default
                {
                    inner_env.insert(param.name.clone(), CowValue::from_json(def));
                }
            }
            let flow = eval_stmt_block(&callee.statements, &mut inner_env, compilation, host);
            for (param_name, root, fields) in mut_writebacks {
                if let Some(updated) = inner_env.remove(&param_name) {
                    let _ = assign_env_place(env, &root, &fields, updated);
                }
            }
            for _ in inner_env.drain() {
                record_drop();
            }
            match flow {
                StmtFlow::Return(v) => Ok(v),
                StmtFlow::Next | StmtFlow::Break | StmtFlow::Continue => Ok(CowValue::None),
                fail @ StmtFlow::Fail { .. } => Err(fail),
            }
        }
        SExpr::Move(inner) => {
            if let SExpr::Name(name) = inner.as_ref() {
                let v = env.remove(name).ok_or_else(|| StmtFlow::Fail {
                    error_type: None,
                    message: format!("use of moved or undefined binding '{name}'"),
                })?;
                record_move();
                Ok(v)
            } else {
                eval_sexpr(inner, env, compilation, host)
            }
        }
        SExpr::Ref(inner) => {
            let v = eval_sexpr(inner, env, compilation, host)?;
            Ok(v.borrow_ref())
        }
        SExpr::MutArg(inner) => eval_sexpr(inner, env, compilation, host),
        SExpr::Pipe { left, right } => {
            let _ = eval_sexpr(left, env, compilation, host)?;
            eval_sexpr(right, env, compilation, host)
        }
        SExpr::Match { scrutinee, arms } => {
            let res = eval_sexpr(scrutinee, env, compilation, host);
            for arm in arms {
                let mut arm_env = env.clone();
                if match_pattern_arm(&arm.pattern, &res, &mut arm_env, compilation)
                    && let Some(e) = &arm.expr
                {
                    return eval_sexpr(e, &mut arm_env, compilation, host);
                }
            }
            res
        }
    }
}

fn scalar_to_sized_int_kind(kind: ScalarKind) -> Option<SizedIntKind> {
    Some(match kind {
        ScalarKind::U8 => SizedIntKind::U8,
        ScalarKind::U16 => SizedIntKind::U16,
        ScalarKind::U32 => SizedIntKind::U32,
        ScalarKind::U64 => SizedIntKind::U64,
        ScalarKind::USize => SizedIntKind::USize,
        ScalarKind::I8 => SizedIntKind::I8,
        ScalarKind::I16 => SizedIntKind::I16,
        ScalarKind::I32 => SizedIntKind::I32,
        ScalarKind::I64 => SizedIntKind::I64,
        ScalarKind::ISize => SizedIntKind::ISize,
        _ => return None,
    })
}

fn coerce_cow_to_type(val: CowValue, ty: &TypeRef) -> CowValue {
    let target = match ty {
        TypeRef::Optional(inner) => inner.as_ref(),
        other => other,
    };
    match (target, val) {
        (TypeRef::Scalar(sk), CowValue::Int(i)) => {
            if let Some(kind) = scalar_to_sized_int_kind(*sk) {
                CowValue::SizedInt {
                    kind,
                    bits: kind.from_i128_trunc(i as i128),
                }
            } else if matches!(sk, ScalarKind::F32) {
                CowValue::F32(i as f32)
            } else if matches!(sk, ScalarKind::F64 | ScalarKind::Float) {
                CowValue::Float(i as f64)
            } else {
                CowValue::Int(i)
            }
        }
        (TypeRef::Scalar(sk), CowValue::SizedInt { kind: cur, bits }) => {
            if let Some(kind) = scalar_to_sized_int_kind(*sk) {
                CowValue::SizedInt {
                    kind,
                    bits: kind.from_i128_trunc(cur.to_i128(bits)),
                }
            } else if matches!(sk, ScalarKind::Int) {
                CowValue::Int(cur.to_i128(bits) as i64)
            } else {
                CowValue::SizedInt { kind: cur, bits }
            }
        }
        (TypeRef::Scalar(ScalarKind::F32), CowValue::Float(f)) => CowValue::F32(f as f32),
        (TypeRef::Scalar(ScalarKind::F64 | ScalarKind::Float), CowValue::F32(f)) => {
            CowValue::Float(f as f64)
        }
        (_, other) => other,
    }
}

fn float_to_int_saturating(f: f64, kind: SizedIntKind) -> u64 {
    if f.is_nan() {
        return 0;
    }
    let (lo, hi) = kind.bounds();
    let trunc = f.trunc();
    if trunc <= lo as f64 {
        kind.from_i128_trunc(lo)
    } else if trunc >= hi as f64 {
        kind.from_i128_trunc(hi)
    } else {
        kind.from_i128_trunc(trunc as i128)
    }
}

fn eval_cow_cast(val: &CowValue, target_ty: &TypeRef) -> Result<CowValue, String> {
    let TypeRef::Scalar(target_sk) = target_ty else {
        return Err(format!("cannot cast to non-scalar type '{target_ty:?}'"));
    };
    if let Some(dst_kind) = scalar_to_sized_int_kind(*target_sk) {
        let bits = match val {
            CowValue::Int(i) => dst_kind.from_i128_trunc(*i as i128),
            CowValue::SizedInt { kind, bits } => {
                // Bit-preserving two's complement truncation / zero-or-sign extension:
                dst_kind.normalize_bits(kind.normalize_bits(*bits))
            }
            CowValue::Float(f) => float_to_int_saturating(*f, dst_kind),
            CowValue::F32(f) => float_to_int_saturating(*f as f64, dst_kind),
            CowValue::Char(c) => dst_kind.from_i128_trunc(*c as u32 as i128),
            CowValue::Bool(b) => dst_kind.from_i128_trunc(i128::from(*b)),
            other => {
                return Err(format!(
                    "cannot cast {} to {}",
                    other.to_json(),
                    dst_kind.as_str()
                ));
            }
        };
        return Ok(CowValue::SizedInt {
            kind: dst_kind,
            bits,
        });
    }
    match target_sk {
        ScalarKind::Int => {
            let bits = match val {
                CowValue::Int(i) => *i,
                CowValue::SizedInt { kind, bits } => kind.normalize_bits(*bits) as i64,
                CowValue::Float(f) => float_to_int_saturating(*f, SizedIntKind::I64) as i64,
                CowValue::F32(f) => float_to_int_saturating(*f as f64, SizedIntKind::I64) as i64,
                CowValue::Char(c) => *c as u32 as i64,
                CowValue::Bool(b) => i64::from(*b),
                other => return Err(format!("cannot cast {} to Int", other.to_json())),
            };
            Ok(CowValue::Int(bits))
        }
        ScalarKind::F32 => {
            let f = match val {
                CowValue::Int(i) => *i as f32,
                CowValue::SizedInt { kind, bits } => kind.to_i128(*bits) as f32,
                CowValue::Float(f) => *f as f32,
                CowValue::F32(f) => *f,
                other => return Err(format!("cannot cast {} to f32", other.to_json())),
            };
            Ok(CowValue::F32(f))
        }
        ScalarKind::Float | ScalarKind::F64 => {
            let f = match val {
                CowValue::Int(i) => *i as f64,
                CowValue::SizedInt { kind, bits } => kind.to_i128(*bits) as f64,
                CowValue::Float(f) => *f,
                CowValue::F32(f) => *f as f64,
                other => return Err(format!("cannot cast {} to Float", other.to_json())),
            };
            Ok(CowValue::Float(f))
        }
        ScalarKind::Char => match val {
            CowValue::Char(c) => Ok(CowValue::Char(*c)),
            CowValue::SizedInt {
                kind: SizedIntKind::U8,
                bits,
            } => Ok(CowValue::Char((*bits as u8) as char)),
            CowValue::Int(i) if (0..=255).contains(i) => Ok(CowValue::Char((*i as u8) as char)),
            other => Err(format!("cannot cast {} to Char", other.to_json())),
        },
        ScalarKind::Bool => match val {
            CowValue::Bool(b) => Ok(CowValue::Bool(*b)),
            other => Err(format!("cannot cast {} to Bool", other.to_json())),
        },
        _ => Ok(val.clone()),
    }
}

fn eval_json_cast(val: &JsonValue, target_ty: &TypeRef) -> Result<JsonValue, String> {
    eval_cow_cast(&CowValue::from_json(val), target_ty).map(|c| c.to_json())
}

fn eval_plain_cow_value(
    val: &Value,
    env: &HashMap<String, CowValue>,
    compilation: &CompilationArtifact,
) -> Result<CowValue, String> {
    match val {
        Value::None => Ok(CowValue::None),
        Value::Bool(b) => Ok(CowValue::Bool(*b)),
        Value::Int(i) => Ok(CowValue::Int(*i)),
        Value::UInt(u) => Ok(CowValue::SizedInt {
            kind: SizedIntKind::U64,
            bits: *u,
        }),
        Value::SizedInt { bits, kind } => {
            if let Some(sk) = scalar_to_sized_int_kind(*kind) {
                Ok(CowValue::SizedInt {
                    kind: sk,
                    bits: sk.normalize_bits(*bits),
                })
            } else {
                Ok(CowValue::Int(*bits as i64))
            }
        }
        Value::Float(f) => Ok(CowValue::Float(*f)),
        Value::SizedFloat { value, kind } => {
            if matches!(kind, ScalarKind::F32) {
                Ok(CowValue::F32(*value as f32))
            } else {
                Ok(CowValue::Float(*value))
            }
        }
        Value::String(s) => Ok(CowValue::String(CowString::new(s.clone()))),
        Value::Char(c) => Ok(CowValue::Char(*c)),
        Value::Variable(v) => env
            .get(v)
            .cloned()
            .ok_or_else(|| format!("undefined variable '${v}'")),
        Value::Symbol(s) => Ok(env
            .get(s)
            .cloned()
            .unwrap_or_else(|| CowValue::String(CowString::new(s.clone())))),
        other => {
            let json_env: HashMap<String, JsonValue> =
                env.iter().map(|(k, v)| (k.clone(), v.to_json())).collect();
            eval_plain_value(other, &json_env, compilation).map(|j| CowValue::from_json(&j))
        }
    }
}

fn eval_cow_unary(op: UnaryOp, v: &CowValue) -> Result<CowValue, String> {
    match (op, v) {
        (UnaryOp::Not, CowValue::Bool(b)) => Ok(CowValue::Bool(!b)),
        (UnaryOp::Neg, CowValue::Int(i)) => i
            .checked_neg()
            .map(CowValue::Int)
            .ok_or_else(|| format!("integer overflow: negating {i} overflows Int")),
        (UnaryOp::Neg, CowValue::SizedInt { kind, bits }) => {
            if kind.is_unsigned() {
                return Err(format!(
                    "cannot negate unsigned integer of type {}",
                    kind.as_str()
                ));
            }
            let val = kind.to_i128(*bits);
            let neg = -val;
            let (lo, hi) = kind.bounds();
            if neg < lo || neg > hi {
                return Err(format!(
                    "integer overflow: negating {val} overflows {}",
                    kind.as_str()
                ));
            }
            Ok(CowValue::SizedInt {
                kind: *kind,
                bits: kind.from_i128_trunc(neg),
            })
        }
        (UnaryOp::Neg, CowValue::Float(f)) => Ok(CowValue::Float(-f)),
        (UnaryOp::Neg, CowValue::F32(f)) => Ok(CowValue::F32(-f)),
        (UnaryOp::BitNot, CowValue::Int(i)) => Ok(CowValue::Int(!i)),
        (UnaryOp::BitNot, CowValue::SizedInt { kind, bits }) => Ok(CowValue::SizedInt {
            kind: *kind,
            bits: kind.normalize_bits(!kind.normalize_bits(*bits)),
        }),
        _ => Err(format!("invalid unary op {op:?} on {}", v.to_json())),
    }
}

fn checked_sized_int_op(
    op: BinaryOp,
    kind: SizedIntKind,
    l_bits: u64,
    r_bits: u64,
) -> Result<CowValue, String> {
    let a = kind.to_i128(l_bits);
    let b = kind.to_i128(r_bits);
    let (lo, hi) = kind.bounds();
    let res = match op {
        BinaryOp::Add => a + b,
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => {
            if b == 0 {
                return Err("division by zero".to_string());
            }
            a / b
        }
        BinaryOp::Rem => {
            if b == 0 {
                return Err("modulo by zero".to_string());
            }
            if !kind.is_unsigned() && a == lo && b == -1 {
                return Err(format!(
                    "integer overflow: {a} % {b} overflows {}",
                    kind.as_str()
                ));
            }
            a % b
        }
        _ => unreachable!(),
    };
    if res < lo || res > hi {
        return Err(format!(
            "integer overflow: {a} {} {b} overflows {}",
            op.as_str(),
            kind.as_str()
        ));
    }
    Ok(CowValue::SizedInt {
        kind,
        bits: kind.from_i128_trunc(res),
    })
}

fn eval_cow_binary(op: BinaryOp, l: &CowValue, r: &CowValue) -> Result<CowValue, String> {
    match op {
        BinaryOp::Eq => Ok(CowValue::Bool(l == r)),
        BinaryOp::Ne => Ok(CowValue::Bool(l != r)),
        BinaryOp::And => match (l, r) {
            (CowValue::Bool(a), CowValue::Bool(b)) => Ok(CowValue::Bool(*a && *b)),
            _ => Err("`&&` expects Bool operands".to_string()),
        },
        BinaryOp::Or => match (l, r) {
            (CowValue::Bool(a), CowValue::Bool(b)) => Ok(CowValue::Bool(*a || *b)),
            _ => Err("`||` expects Bool operands".to_string()),
        },
        BinaryOp::Coalesce => {
            if matches!(l, CowValue::None) {
                Ok(r.clone())
            } else {
                Ok(l.clone())
            }
        }
        BinaryOp::Add => match (l, r) {
            (CowValue::SizedInt { kind, bits: lb }, CowValue::SizedInt { bits: rb, .. }) => {
                checked_sized_int_op(op, *kind, *lb, *rb)
            }
            (CowValue::SizedInt { kind, bits: lb }, CowValue::Int(rb)) => {
                checked_sized_int_op(op, *kind, *lb, kind.from_i128_trunc(*rb as i128))
            }
            (CowValue::Int(lb), CowValue::SizedInt { kind, bits: rb }) => {
                checked_sized_int_op(op, *kind, kind.from_i128_trunc(*lb as i128), *rb)
            }
            (CowValue::Int(a), CowValue::Int(b)) => a
                .checked_add(*b)
                .map(CowValue::Int)
                .ok_or_else(|| format!("integer overflow: {a} + {b} overflows Int")),
            (CowValue::F32(a), CowValue::F32(b)) => Ok(CowValue::F32(a + b)),
            (CowValue::F32(a), CowValue::Float(b)) => Ok(CowValue::F32(a + *b as f32)),
            (CowValue::Float(a), CowValue::F32(b)) => Ok(CowValue::F32(*a as f32 + b)),
            (CowValue::Float(a), CowValue::Float(b)) => Ok(CowValue::Float(a + b)),
            (CowValue::Int(a), CowValue::Float(b)) => Ok(CowValue::Float(*a as f64 + b)),
            (CowValue::Float(a), CowValue::Int(b)) => Ok(CowValue::Float(a + *b as f64)),
            _ if l.as_str().is_some() && r.as_str().is_some() => Ok(CowValue::String(
                CowString::new(format!("{}{}", l.as_str().unwrap(), r.as_str().unwrap())),
            )),
            _ => Err(format!(
                "`+` cannot add {} and {}",
                l.to_json(),
                r.to_json()
            )),
        },
        BinaryOp::Sub => match (l, r) {
            (CowValue::SizedInt { kind, bits: lb }, CowValue::SizedInt { bits: rb, .. }) => {
                checked_sized_int_op(op, *kind, *lb, *rb)
            }
            (CowValue::SizedInt { kind, bits: lb }, CowValue::Int(rb)) => {
                checked_sized_int_op(op, *kind, *lb, kind.from_i128_trunc(*rb as i128))
            }
            (CowValue::Int(lb), CowValue::SizedInt { kind, bits: rb }) => {
                checked_sized_int_op(op, *kind, kind.from_i128_trunc(*lb as i128), *rb)
            }
            (CowValue::Int(a), CowValue::Int(b)) => a
                .checked_sub(*b)
                .map(CowValue::Int)
                .ok_or_else(|| format!("integer overflow: {a} - {b} overflows Int")),
            (CowValue::F32(a), CowValue::F32(b)) => Ok(CowValue::F32(a - b)),
            (CowValue::F32(a), CowValue::Float(b)) => Ok(CowValue::F32(a - *b as f32)),
            (CowValue::Float(a), CowValue::F32(b)) => Ok(CowValue::F32(*a as f32 - b)),
            (CowValue::Float(a), CowValue::Float(b)) => Ok(CowValue::Float(a - b)),
            (CowValue::Int(a), CowValue::Float(b)) => Ok(CowValue::Float(*a as f64 - b)),
            (CowValue::Float(a), CowValue::Int(b)) => Ok(CowValue::Float(a - *b as f64)),
            _ => Err("`-` expects numbers".to_string()),
        },
        BinaryOp::Mul => match (l, r) {
            (CowValue::SizedInt { kind, bits: lb }, CowValue::SizedInt { bits: rb, .. }) => {
                checked_sized_int_op(op, *kind, *lb, *rb)
            }
            (CowValue::SizedInt { kind, bits: lb }, CowValue::Int(rb)) => {
                checked_sized_int_op(op, *kind, *lb, kind.from_i128_trunc(*rb as i128))
            }
            (CowValue::Int(lb), CowValue::SizedInt { kind, bits: rb }) => {
                checked_sized_int_op(op, *kind, kind.from_i128_trunc(*lb as i128), *rb)
            }
            (CowValue::Int(a), CowValue::Int(b)) => a
                .checked_mul(*b)
                .map(CowValue::Int)
                .ok_or_else(|| format!("integer overflow: {a} * {b} overflows Int")),
            (CowValue::F32(a), CowValue::F32(b)) => Ok(CowValue::F32(a * b)),
            (CowValue::F32(a), CowValue::Float(b)) => Ok(CowValue::F32(a * *b as f32)),
            (CowValue::Float(a), CowValue::F32(b)) => Ok(CowValue::F32(*a as f32 * b)),
            (CowValue::Float(a), CowValue::Float(b)) => Ok(CowValue::Float(a * b)),
            (CowValue::Int(a), CowValue::Float(b)) => Ok(CowValue::Float(*a as f64 * b)),
            (CowValue::Float(a), CowValue::Int(b)) => Ok(CowValue::Float(a * *b as f64)),
            _ => Err("`*` expects numbers".to_string()),
        },
        BinaryOp::Div => match (l, r) {
            (CowValue::SizedInt { kind, bits: lb }, CowValue::SizedInt { bits: rb, .. }) => {
                checked_sized_int_op(op, *kind, *lb, *rb)
            }
            (CowValue::SizedInt { kind, bits: lb }, CowValue::Int(rb)) => {
                checked_sized_int_op(op, *kind, *lb, kind.from_i128_trunc(*rb as i128))
            }
            (CowValue::Int(lb), CowValue::SizedInt { kind, bits: rb }) => {
                checked_sized_int_op(op, *kind, kind.from_i128_trunc(*lb as i128), *rb)
            }
            (CowValue::Int(_), CowValue::Int(0)) => Err("division by zero".to_string()),
            (CowValue::Int(a), CowValue::Int(b)) => a
                .checked_div(*b)
                .map(CowValue::Int)
                .ok_or_else(|| format!("integer overflow: {a} / {b} overflows Int")),
            (CowValue::F32(a), CowValue::F32(b)) if *b != 0.0 => Ok(CowValue::F32(a / b)),
            (CowValue::F32(a), CowValue::Float(b)) if *b != 0.0 => Ok(CowValue::F32(a / *b as f32)),
            (CowValue::Float(a), CowValue::F32(b)) if *b != 0.0 => Ok(CowValue::F32(*a as f32 / b)),
            (CowValue::Float(a), CowValue::Float(b)) if *b != 0.0 => Ok(CowValue::Float(a / b)),
            (CowValue::Int(a), CowValue::Float(b)) if *b != 0.0 => {
                Ok(CowValue::Float(*a as f64 / b))
            }
            (CowValue::Float(a), CowValue::Int(b)) if *b != 0 => Ok(CowValue::Float(a / *b as f64)),
            _ => Err("division error".to_string()),
        },
        BinaryOp::Rem => match (l, r) {
            (CowValue::SizedInt { kind, bits: lb }, CowValue::SizedInt { bits: rb, .. }) => {
                checked_sized_int_op(op, *kind, *lb, *rb)
            }
            (CowValue::SizedInt { kind, bits: lb }, CowValue::Int(rb)) => {
                checked_sized_int_op(op, *kind, *lb, kind.from_i128_trunc(*rb as i128))
            }
            (CowValue::Int(lb), CowValue::SizedInt { kind, bits: rb }) => {
                checked_sized_int_op(op, *kind, kind.from_i128_trunc(*lb as i128), *rb)
            }
            (CowValue::Int(_), CowValue::Int(0)) => Err("modulo by zero".to_string()),
            (CowValue::Int(a), CowValue::Int(b)) => a
                .checked_rem(*b)
                .map(CowValue::Int)
                .ok_or_else(|| format!("integer overflow: {a} % {b} overflows Int")),
            _ => Err("`%` expects integers".to_string()),
        },
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => {
            let apply_bits = |a: u64, b: u64| match op {
                BinaryOp::BitAnd => a & b,
                BinaryOp::BitOr => a | b,
                BinaryOp::BitXor => a ^ b,
                _ => unreachable!(),
            };
            match (l, r) {
                (CowValue::SizedInt { kind, bits: lb }, CowValue::SizedInt { bits: rb, .. }) => {
                    Ok(CowValue::SizedInt {
                        kind: *kind,
                        bits: kind.normalize_bits(apply_bits(
                            kind.normalize_bits(*lb),
                            kind.normalize_bits(*rb),
                        )),
                    })
                }
                (CowValue::SizedInt { kind, bits: lb }, CowValue::Int(rb)) => {
                    Ok(CowValue::SizedInt {
                        kind: *kind,
                        bits: kind.normalize_bits(apply_bits(
                            kind.normalize_bits(*lb),
                            kind.from_i128_trunc(*rb as i128),
                        )),
                    })
                }
                (CowValue::Int(lb), CowValue::SizedInt { kind, bits: rb }) => {
                    Ok(CowValue::SizedInt {
                        kind: *kind,
                        bits: kind.normalize_bits(apply_bits(
                            kind.from_i128_trunc(*lb as i128),
                            kind.normalize_bits(*rb),
                        )),
                    })
                }
                (CowValue::Int(a), CowValue::Int(b)) => {
                    Ok(CowValue::Int(apply_bits(*a as u64, *b as u64) as i64))
                }
                _ => Err(format!(
                    "`{}` expects integer operands, got {} and {}",
                    op.as_str(),
                    l.to_json(),
                    r.to_json()
                )),
            }
        }
        BinaryOp::Shl | BinaryOp::Shr => {
            let Some(shift_val) = r.as_i128() else {
                return Err(format!(
                    "`{}` expects an integer shift amount, got {}",
                    op.as_str(),
                    r.to_json()
                ));
            };
            match l {
                CowValue::SizedInt { kind, bits } => {
                    let width = kind.bit_width();
                    if shift_val < 0 || shift_val >= width as i128 {
                        return Err(format!(
                            "shift overflow: shift amount {shift_val} out of range for {} (0..{width})",
                            kind.as_str()
                        ));
                    }
                    let sh = shift_val as u32;
                    let norm = kind.normalize_bits(*bits);
                    let shifted = match op {
                        BinaryOp::Shl => kind.normalize_bits(norm.wrapping_shl(sh)),
                        BinaryOp::Shr => {
                            if kind.is_unsigned() {
                                kind.normalize_bits(norm.wrapping_shr(sh))
                            } else {
                                kind.normalize_bits(((norm as i64).wrapping_shr(sh)) as u64)
                            }
                        }
                        _ => unreachable!(),
                    };
                    Ok(CowValue::SizedInt {
                        kind: *kind,
                        bits: shifted,
                    })
                }
                CowValue::Int(a) => {
                    if !(0..64).contains(&shift_val) {
                        return Err(format!(
                            "shift overflow: shift amount {shift_val} out of range for Int (0..64)"
                        ));
                    }
                    let sh = shift_val as u32;
                    let shifted = match op {
                        BinaryOp::Shl => a.wrapping_shl(sh),
                        BinaryOp::Shr => a.wrapping_shr(sh),
                        _ => unreachable!(),
                    };
                    Ok(CowValue::Int(shifted))
                }
                _ => Err(format!(
                    "`{}` expects integer operands, got {} and {}",
                    op.as_str(),
                    l.to_json(),
                    r.to_json()
                )),
            }
        }
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            if let (Some(a), Some(b)) = (l.as_i128(), r.as_i128()) {
                let ord = a.cmp(&b);
                return Ok(CowValue::Bool(match op {
                    BinaryOp::Lt => ord.is_lt(),
                    BinaryOp::Le => ord.is_le(),
                    BinaryOp::Gt => ord.is_gt(),
                    BinaryOp::Ge => ord.is_ge(),
                    _ => unreachable!(),
                }));
            }
            eval_binary_json(op, &l.to_json(), &r.to_json()).map(|j| CowValue::from_json(&j))
        }
    }
}

fn eval_cow_method(recv: CowValue, method: &str, args: &[CowValue]) -> Result<CowValue, String> {
    if method == "to_owned" {
        return Ok(recv.to_owned_value());
    }
    // Zero-copy string/slice fast paths (zero JSON conversion, zero string allocation!).
    if let Some(s) = recv.as_str() {
        match method {
            "len_bytes" => return Ok(CowValue::Int(s.len() as i64)),
            "byte_at" => {
                let idx = match args.first() {
                    Some(CowValue::Int(i)) if *i >= 0 => *i as usize,
                    _ => return Ok(CowValue::None),
                };
                return Ok(s
                    .as_bytes()
                    .get(idx)
                    .map(|b| CowValue::Int(*b as i64))
                    .unwrap_or(CowValue::None));
            }
            "char_at_byte" => {
                let idx = match args.first() {
                    Some(CowValue::Int(i)) if *i >= 0 => *i as usize,
                    _ => return Ok(CowValue::None),
                };
                if idx >= s.len() || !s.is_char_boundary(idx) {
                    return Ok(CowValue::None);
                }
                return Ok(s[idx..]
                    .chars()
                    .next()
                    .map(CowValue::Char)
                    .unwrap_or(CowValue::None));
            }
            "next_char_offset" => {
                let idx = match args.first() {
                    Some(CowValue::Int(i)) if *i >= 0 => *i as usize,
                    _ => return Ok(CowValue::None),
                };
                if idx >= s.len() || !s.is_char_boundary(idx) {
                    return Ok(CowValue::None);
                }
                return Ok(s[idx..]
                    .chars()
                    .next()
                    .map(|c| CowValue::Int((idx + c.len_utf8()) as i64))
                    .unwrap_or(CowValue::None));
            }
            "starts_with_at" => {
                let idx = match args.first() {
                    Some(CowValue::Int(i)) if *i >= 0 => *i as usize,
                    _ => return Ok(CowValue::Bool(false)),
                };
                let prefix = args.get(1).and_then(CowValue::as_str).unwrap_or("");
                if idx > s.len() || !s.is_char_boundary(idx) {
                    return Ok(CowValue::Bool(false));
                }
                return Ok(CowValue::Bool(s[idx..].starts_with(prefix)));
            }
            "slice_ref" => {
                let (Some(CowValue::Int(start)), Some(CowValue::Int(end))) =
                    (args.first(), args.get(1))
                else {
                    return Ok(CowValue::None);
                };
                if *start < 0 || *end < 0 {
                    return Ok(CowValue::None);
                }
                return Ok(recv
                    .slice_ref(*start as usize, *end as usize)
                    .unwrap_or(CowValue::None));
            }
            "char_at" => {
                let idx = match args.first() {
                    Some(CowValue::Int(i)) if *i >= 0 => *i as usize,
                    _ => return Ok(CowValue::None),
                };
                return Ok(s
                    .chars()
                    .nth(idx)
                    .map(CowValue::Char)
                    .unwrap_or(CowValue::None));
            }
            "len" => return Ok(CowValue::Int(s.chars().count() as i64)),
            "is_empty" => return Ok(CowValue::Bool(s.is_empty())),
            "to_string" => return Ok(CowValue::String(CowString::new(s.to_string()))),
            "slice_bytes" => {
                let (Some(CowValue::Int(start)), Some(CowValue::Int(end))) =
                    (args.first(), args.get(1))
                else {
                    return Ok(CowValue::None);
                };
                if *start < 0 || *end < 0 {
                    return Ok(CowValue::None);
                }
                let (st, en) = (*start as usize, *end as usize);
                if st > en || en > s.len() || !s.is_char_boundary(st) || !s.is_char_boundary(en) {
                    return Ok(CowValue::None);
                }
                return Ok(CowValue::String(CowString::new(s[st..en].to_string())));
            }
            "slice_chars" => {
                let (Some(CowValue::Int(start)), Some(CowValue::Int(end))) =
                    (args.first(), args.get(1))
                else {
                    return Ok(CowValue::String(CowString::new(String::new())));
                };
                let st = (*start).max(0) as usize;
                let en = (*end).max(0) as usize;
                if st >= en {
                    return Ok(CowValue::String(CowString::new(String::new())));
                }
                let sliced: String = s.chars().skip(st).take(en - st).collect();
                return Ok(CowValue::String(CowString::new(sliced)));
            }
            _ => {}
        }
    }
    // Zero-allocation Char methods.
    if let CowValue::Char(c) = recv {
        match method {
            "to_int" => return Ok(CowValue::Int(c as u32 as i64)),
            "is_ascii_digit" => return Ok(CowValue::Bool(c.is_ascii_digit())),
            "is_ascii_alpha" => return Ok(CowValue::Bool(c.is_ascii_alphabetic())),
            "is_ascii_alnum" => return Ok(CowValue::Bool(c.is_ascii_alphanumeric())),
            "is_whitespace" => return Ok(CowValue::Bool(c.is_whitespace())),
            "to_string" => return Ok(CowValue::String(CowString::new(c.to_string()))),
            _ => {}
        }
    }
    if matches!(recv, CowValue::Int(_) | CowValue::SizedInt { .. }) {
        let (kind_opt, lhs_i128, lo, hi) = match recv {
            CowValue::SizedInt { kind, bits } => {
                let (lo, hi) = kind.bounds();
                (Some(kind), kind.to_i128(bits), lo, hi)
            }
            CowValue::Int(i) => (None, i as i128, i64::MIN as i128, i64::MAX as i128),
            _ => unreachable!(),
        };
        let wrap_res = |v: i128| match kind_opt {
            Some(kind) => CowValue::SizedInt {
                kind,
                bits: kind.from_i128_trunc(v),
            },
            None => CowValue::Int(v as i64),
        };
        if matches!(
            method,
            "wrapping_add"
                | "wrapping_sub"
                | "wrapping_mul"
                | "saturating_add"
                | "saturating_sub"
                | "saturating_mul"
                | "checked_add"
                | "checked_sub"
                | "checked_mul"
        ) {
            let Some(rhs_i128) = args.first().and_then(CowValue::as_i128) else {
                return Err(format!("'{method}' requires an integer argument"));
            };
            let raw = match method {
                "wrapping_add" | "saturating_add" | "checked_add" => lhs_i128 + rhs_i128,
                "wrapping_sub" | "saturating_sub" | "checked_sub" => lhs_i128 - rhs_i128,
                "wrapping_mul" | "saturating_mul" | "checked_mul" => lhs_i128 * rhs_i128,
                _ => unreachable!(),
            };
            return Ok(match method {
                "wrapping_add" | "wrapping_sub" | "wrapping_mul" => wrap_res(raw),
                "saturating_add" | "saturating_sub" | "saturating_mul" => {
                    wrap_res(raw.clamp(lo, hi))
                }
                "checked_add" | "checked_sub" | "checked_mul" => {
                    if raw < lo || raw > hi {
                        CowValue::None
                    } else {
                        wrap_res(raw)
                    }
                }
                _ => unreachable!(),
            });
        }
    }
    if method == "to_string" {
        match recv {
            CowValue::Int(i) => return Ok(CowValue::String(CowString::new(i.to_string()))),
            CowValue::SizedInt { kind, bits } => {
                return Ok(CowValue::String(CowString::new(kind.format_bits(bits))));
            }
            CowValue::Float(f) => return Ok(CowValue::String(CowString::new(f.to_string()))),
            CowValue::F32(f) => return Ok(CowValue::String(CowString::new(f.to_string()))),
            CowValue::Bool(b) => return Ok(CowValue::String(CowString::new(b.to_string()))),
            _ => {}
        }
    }
    // Physical COW List methods (`push`, `set`, `len`, `is_empty`, `get`, `first`, `last`).
    let recv = match recv {
        CowValue::List(mut list) => match method {
            "len" => return Ok(CowValue::Int(list.len() as i64)),
            "is_empty" => return Ok(CowValue::Bool(list.is_empty())),
            "first" => return Ok(list.as_slice().first().cloned().unwrap_or(CowValue::None)),
            "last" => return Ok(list.as_slice().last().cloned().unwrap_or(CowValue::None)),
            "get" => {
                let idx = match args.first() {
                    Some(CowValue::Int(i)) if *i >= 0 => *i as usize,
                    _ => return Ok(CowValue::None),
                };
                return Ok(list.as_slice().get(idx).cloned().unwrap_or(CowValue::None));
            }
            "push" => {
                if let Some(item) = args.first() {
                    list.push_cow(item.clone());
                    return Ok(CowValue::List(list));
                }
                CowValue::List(list)
            }
            "set" => {
                if let (Some(CowValue::Int(i)), Some(item)) = (args.first(), args.get(1))
                    && *i >= 0
                {
                    list.set_cow(*i as usize, item.clone())?;
                    return Ok(CowValue::List(list));
                }
                CowValue::List(list)
            }
            _ => CowValue::List(list),
        },
        other => other,
    };
    let json_args: Vec<JsonValue> = args.iter().map(CowValue::to_json).collect();
    let out = eval_test_method(&recv.to_json(), method, &json_args)?;
    Ok(CowValue::from_json(&out))
}

fn extract_sexpr_place(expr: &SExpr) -> Option<(String, Vec<String>)> {
    match expr {
        SExpr::Name(name) => Some((name.clone(), Vec::new())),
        SExpr::Field { base, field } => {
            let (root, mut fields) = extract_sexpr_place(base)?;
            fields.push(field.clone());
            Some((root, fields))
        }
        _ => None,
    }
}

fn take_env_place(
    env: &mut HashMap<String, CowValue>,
    target: &str,
    fields: &[String],
) -> Result<CowValue, String> {
    if fields.is_empty() {
        return env
            .remove(target)
            .ok_or_else(|| format!("cannot mutably borrow undefined binding '{target}'"));
    }
    let mut cur = env
        .get(target)
        .ok_or_else(|| format!("cannot mutably borrow undefined binding '{target}'"))?;
    for field in fields {
        let CowValue::Record(rec) = cur else {
            return Err(format!(
                "cannot traverse field '{field}' on non-struct '{target}'"
            ));
        };
        cur = rec
            .get(field)
            .ok_or_else(|| format!("missing field '{field}' on '{target}'"))?;
    }
    Ok(cur.clone())
}

fn assign_env_place(
    env: &mut HashMap<String, CowValue>,
    target: &str,
    fields: &[String],
    val: CowValue,
) -> Result<(), String> {
    if fields.is_empty() {
        if env.insert(target.to_string(), val).is_some() {
            record_drop();
        }
        return Ok(());
    }
    let Some(root_val) = env.get_mut(target) else {
        return Err(format!(
            "cannot assign field on undefined binding '{target}'"
        ));
    };
    let CowValue::Record(rec) = root_val else {
        return Err(format!(
            "cannot assign field on non-struct binding '{target}'"
        ));
    };
    rec.set_path_cow(fields, val)?;
    Ok(())
}

fn eval_plain_value(
    val: &Value,
    env: &HashMap<String, JsonValue>,
    compilation: &CompilationArtifact,
) -> Result<JsonValue, String> {
    match val {
        Value::None => Ok(JsonValue::Null),
        Value::Bool(b) => Ok(JsonValue::Bool(*b)),
        Value::Int(i) => Ok(JsonValue::from(*i)),
        Value::UInt(u) => Ok(JsonValue::from(*u)),
        Value::SizedInt { bits, kind } => {
            if kind.is_unsigned_int() {
                Ok(JsonValue::from(kind.normalize_bits(*bits)))
            } else {
                Ok(JsonValue::from(kind.normalize_bits(*bits) as i64))
            }
        }
        Value::Float(f) => Ok(JsonValue::from(*f)),
        Value::SizedFloat { value, .. } => Ok(JsonValue::from(*value)),
        Value::String(s) => Ok(JsonValue::String(s.clone())),
        Value::Char(c) => Ok(JsonValue::String(c.to_string())),
        Value::Variable(v) => env
            .get(v)
            .cloned()
            .ok_or_else(|| format!("undefined variable '${v}'")),
        Value::Symbol(s) => Ok(env
            .get(s)
            .cloned()
            .unwrap_or_else(|| JsonValue::String(s.clone()))),
        Value::Path(p) => {
            let mut segs = p.split('.');
            let head = segs.next().unwrap();
            let mut cur = env
                .get(head)
                .cloned()
                .ok_or_else(|| format!("undefined path '{p}'"))?;
            for s in segs {
                cur = cur.get(s).cloned().unwrap_or(JsonValue::Null);
            }
            Ok(cur)
        }
        Value::List(items) | Value::Tuple(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(eval_plain_value(item, env, compilation)?);
            }
            Ok(JsonValue::Array(out))
        }
        Value::Variant {
            enum_name,
            variant,
            payload,
        } => match payload {
            grapheme_compiler::ast::ValueVariantPayload::Unit => {
                if is_unit_only_enum(compilation, enum_name) {
                    Ok(JsonValue::String(variant.clone()))
                } else {
                    Ok(serde_json::json!({ "$variant": variant }))
                }
            }
            grapheme_compiler::ast::ValueVariantPayload::Tuple(elems) => {
                let mut vals = Vec::with_capacity(elems.len());
                for elem in elems {
                    vals.push(eval_plain_value(elem, env, compilation)?);
                }
                Ok(serde_json::json!({ "$variant": variant, "$values": vals }))
            }
            grapheme_compiler::ast::ValueVariantPayload::Record(fields) => {
                let mut map = Map::new();
                map.insert("$variant".to_string(), JsonValue::String(variant.clone()));
                for (k, v) in fields {
                    map.insert(k.clone(), eval_plain_value(v, env, compilation)?);
                }
                Ok(JsonValue::Object(map))
            }
        },
        Value::Map { entries, .. } => {
            let mut pairs = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                pairs.push((
                    eval_plain_value(k, env, compilation)?,
                    eval_plain_value(v, env, compilation)?,
                ));
            }
            Ok(build_test_map(pairs))
        }
        Value::Set { items, .. } => {
            let mut vals = Vec::with_capacity(items.len());
            for item in items {
                vals.push(eval_plain_value(item, env, compilation)?);
            }
            Ok(build_test_set(vals))
        }
        Value::Object(fields) => {
            let mut map = Map::new();
            for (k, v) in fields {
                map.insert(k.clone(), eval_plain_value(v, env, compilation)?);
            }
            Ok(JsonValue::Object(map))
        }
        Value::Expr(expr) => match expr.as_ref() {
            ValueExpr::Unary(op, inner) => {
                eval_unary_json(*op, &eval_plain_value(inner, env, compilation)?)
            }
            ValueExpr::Binary(op, l, r) => {
                let lv = eval_plain_value(l, env, compilation)?;
                if *op == BinaryOp::And && lv == JsonValue::Bool(false) {
                    return Ok(JsonValue::Bool(false));
                }
                if *op == BinaryOp::Or && lv == JsonValue::Bool(true) {
                    return Ok(JsonValue::Bool(true));
                }
                if *op == BinaryOp::Coalesce {
                    return if lv.is_null() {
                        eval_plain_value(r, env, compilation)
                    } else {
                        Ok(lv)
                    };
                }
                eval_binary_json(*op, &lv, &eval_plain_value(r, env, compilation)?)
            }
            ValueExpr::Cast { expr, target_ty } => {
                let v = eval_plain_value(expr, env, compilation)?;
                eval_json_cast(&v, target_ty)
            }
            ValueExpr::If(c, t, e) => {
                if eval_plain_value(c, env, compilation)? == JsonValue::Bool(true) {
                    eval_plain_value(t, env, compilation)
                } else {
                    eval_plain_value(e, env, compilation)
                }
            }
            ValueExpr::TupleIndex { tuple, index } => {
                let tv = eval_plain_value(tuple, env, compilation)?;
                let Some(items) = tv.as_array() else {
                    return Err(format!(
                        "tuple index '.{index}' requires a tuple, found {tv}"
                    ));
                };
                items.get(*index).cloned().ok_or_else(|| {
                    format!("tuple index '.{index}' out of bounds (len {})", items.len())
                })
            }
            ValueExpr::MethodCall {
                receiver,
                method,
                args,
            } => {
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(eval_plain_value(a, env, compilation)?);
                }
                if let Value::Symbol(ns) = receiver.as_ref()
                    && !env.contains_key(ns)
                    && matches!(ns.as_str(), "char" | "bytes" | "str")
                {
                    return eval_test_builtin(ns, method, &arg_vals);
                }
                let recv = eval_plain_value(receiver, env, compilation)?;
                eval_test_method(&recv, method, &arg_vals)
            }
        },
        Value::Length(_) => Err("style length cannot be evaluated at runtime".to_string()),
    }
}

fn order_builtin_args(
    ns: &str,
    method: &str,
    args: &[(Option<String>, JsonValue)],
) -> Vec<JsonValue> {
    let all_named = !args.is_empty() && args.iter().all(|(n, _)| n.is_some());
    if !all_named {
        return args.iter().map(|(_, v)| v.clone()).collect();
    }
    let names: &[&str] = match (ns, method) {
        ("char", "from_int") => &["n"],
        ("char", _) => &["c"],
        ("bytes", "empty") => &[],
        ("bytes", "from_utf8") => &["s"],
        ("bytes", "from_list") => &["xs"],
        ("bytes", "get") => &["b", "index"],
        ("bytes", "slice") => &["b", "start", "end"],
        ("bytes", "concat") => &["a", "b"],
        ("bytes", _) => &["b"],
        ("str", "len_bytes") => &["s"],
        ("str", "byte_at" | "char_at_byte" | "next_char_offset") => &["s", "offset"],
        ("str", "slice_bytes") => &["s", "start", "end"],
        ("str", "starts_with_at") => &["s", "offset", "prefix"],
        _ => return args.iter().map(|(_, v)| v.clone()).collect(),
    };
    names
        .iter()
        .filter_map(|expected| {
            args.iter()
                .find(|(n, _)| n.as_deref() == Some(*expected))
                .map(|(_, v)| v.clone())
        })
        .collect()
}

fn eval_test_builtin(ns: &str, method: &str, args: &[JsonValue]) -> Result<JsonValue, String> {
    let op = format!("{ns}.{method}");
    let Some(out) = grapheme_artifact::expr::eval_builtin_op(&op, args) else {
        return Err(format!("unknown builtin '{op}'"));
    };
    if let Some(err) = grapheme_artifact::expr::first_error(&out) {
        return Err(err.to_string());
    }
    Ok(out)
}

fn test_key_sort(value: &JsonValue) -> String {
    match value {
        JsonValue::Bool(b) => format!("0:{}", u8::from(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                format!("1:{:020}", (i as i128) - (i64::MIN as i128))
            } else {
                format!("1:{n}")
            }
        }
        JsonValue::String(s) => format!("2:{s}"),
        JsonValue::Array(items) => {
            let parts: Vec<String> = items.iter().map(test_key_sort).collect();
            format!("3:[{}]", parts.join(","))
        }
        other => format!("4:{other}"),
    }
}

fn build_test_map(pairs: Vec<(JsonValue, JsonValue)>) -> JsonValue {
    let all_strings = pairs.iter().all(|(k, _)| k.is_string());
    if all_strings {
        let mut sorted: std::collections::BTreeMap<String, JsonValue> =
            std::collections::BTreeMap::new();
        for (k, v) in pairs {
            sorted.insert(k.as_str().unwrap_or_default().to_string(), v);
        }
        let mut map = Map::new();
        for (k, v) in sorted {
            map.insert(k, v);
        }
        JsonValue::Object(map)
    } else {
        let mut sorted: std::collections::BTreeMap<String, (JsonValue, JsonValue)> =
            std::collections::BTreeMap::new();
        for (k, v) in pairs {
            sorted.insert(test_key_sort(&k), (k, v));
        }
        let arr: Vec<JsonValue> = sorted
            .into_values()
            .map(|(k, v)| JsonValue::Array(vec![k, v]))
            .collect();
        let mut tagged = Map::new();
        tagged.insert("$map".to_string(), JsonValue::Array(arr));
        JsonValue::Object(tagged)
    }
}

fn build_test_set(vals: Vec<JsonValue>) -> JsonValue {
    let mut sorted: std::collections::BTreeMap<String, JsonValue> =
        std::collections::BTreeMap::new();
    for v in vals {
        sorted.insert(test_key_sort(&v), v);
    }
    JsonValue::Array(sorted.into_values().collect())
}

fn eval_test_method(
    receiver: &JsonValue,
    method: &str,
    args: &[JsonValue],
) -> Result<JsonValue, String> {
    // Handle non-string-keyed Map stored internally as `{"$map": [[k, v], ...]}`.
    if let Some(map_obj) = receiver.as_object()
        && map_obj.len() == 1
        && let Some(entries) = map_obj.get("$map").and_then(JsonValue::as_array)
    {
        return match method {
            "get" => {
                let Some(k) = args.first() else {
                    return Err("Map.get requires 1 argument".to_string());
                };
                for entry in entries {
                    if let Some(pair) = entry.as_array()
                        && pair.len() == 2
                        && json_eq(&pair[0], k)
                    {
                        return Ok(pair[1].clone());
                    }
                }
                Ok(JsonValue::Null)
            }
            "has" => {
                let Some(k) = args.first() else {
                    return Err("Map.has requires 1 argument".to_string());
                };
                Ok(JsonValue::Bool(entries.iter().any(|entry| {
                    entry
                        .as_array()
                        .is_some_and(|pair| pair.len() == 2 && json_eq(&pair[0], k))
                })))
            }
            "set" => {
                let (Some(k), Some(v)) = (args.first(), args.get(1)) else {
                    return Err("Map.set requires 2 arguments".to_string());
                };
                let mut pairs: Vec<(JsonValue, JsonValue)> = entries
                    .iter()
                    .filter_map(|e| {
                        let p = e.as_array()?;
                        if p.len() == 2 {
                            Some((p[0].clone(), p[1].clone()))
                        } else {
                            None
                        }
                    })
                    .collect();
                pairs.push((k.clone(), v.clone()));
                Ok(build_test_map(pairs))
            }
            "remove" => {
                let Some(k) = args.first() else {
                    return Err("Map.remove requires 1 argument".to_string());
                };
                let pairs: Vec<(JsonValue, JsonValue)> = entries
                    .iter()
                    .filter_map(|e| {
                        let p = e.as_array()?;
                        if p.len() == 2 && !json_eq(&p[0], k) {
                            Some((p[0].clone(), p[1].clone()))
                        } else {
                            None
                        }
                    })
                    .collect();
                Ok(build_test_map(pairs))
            }
            "keys" => Ok(JsonValue::Array(
                entries
                    .iter()
                    .filter_map(|e| e.as_array().and_then(|p| p.first()).cloned())
                    .collect(),
            )),
            "values" => Ok(JsonValue::Array(
                entries
                    .iter()
                    .filter_map(|e| e.as_array().and_then(|p| p.get(1)).cloned())
                    .collect(),
            )),
            "len" => Ok(JsonValue::from(entries.len())),
            "is_empty" => Ok(JsonValue::Bool(entries.is_empty())),
            _ => Err(format!("Map has no method '{method}'")),
        };
    }

    // Handle empty Map (`{}`) receiving a non-string key via `.get(1)`, `.has(1)`, `.remove(1)`, `.set(1, v)`.
    if let Some(obj) = receiver.as_object()
        && obj.is_empty()
        && args.first().is_some_and(|k| !k.is_string())
    {
        match method {
            "get" => return Ok(JsonValue::Null),
            "has" => return Ok(JsonValue::Bool(false)),
            "remove" => return Ok(JsonValue::Object(Map::new())),
            "set" => {
                if let (Some(k), Some(v)) = (args.first(), args.get(1)) {
                    return Ok(build_test_map(vec![(k.clone(), v.clone())]));
                }
            }
            _ => {}
        }
    }

    if method == "to_owned" {
        return Ok(receiver.clone());
    }
    if method == "slice_chars"
        && let JsonValue::String(s) = receiver
    {
        let st = args.first().and_then(JsonValue::as_i64).unwrap_or(0).max(0) as usize;
        let en = args.get(1).and_then(JsonValue::as_i64).unwrap_or(0).max(0) as usize;
        let sliced: String = if st >= en {
            String::new()
        } else {
            s.chars().skip(st).take(en - st).collect()
        };
        return Ok(JsonValue::String(sliced));
    }
    let effective_method = if method == "slice_ref" {
        "slice_bytes"
    } else {
        method
    };
    let out = grapheme_artifact::expr::eval_json_method(receiver, effective_method, args);
    if let Some(err) = grapheme_artifact::expr::first_error(&out) {
        return Err(err.to_string());
    }
    Ok(out)
}

fn eval_unary_json(op: UnaryOp, v: &JsonValue) -> Result<JsonValue, String> {
    match (op, v) {
        (UnaryOp::Not, JsonValue::Bool(b)) => Ok(JsonValue::Bool(!b)),
        (UnaryOp::Neg, JsonValue::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(JsonValue::from(-i))
            } else if let Some(f) = n.as_f64() {
                Ok(JsonValue::from(-f))
            } else {
                Err("invalid numeric negation".to_string())
            }
        }
        (UnaryOp::BitNot, JsonValue::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(JsonValue::from(!i))
            } else if let Some(u) = n.as_u64() {
                Ok(JsonValue::from(!u))
            } else {
                Err("`~` expects an integer".to_string())
            }
        }
        _ => Err(format!("invalid unary op {op:?} on {v}")),
    }
}

fn eval_binary_json(op: BinaryOp, l: &JsonValue, r: &JsonValue) -> Result<JsonValue, String> {
    match op {
        BinaryOp::Eq => Ok(JsonValue::Bool(json_eq(l, r))),
        BinaryOp::Ne => Ok(JsonValue::Bool(!json_eq(l, r))),
        BinaryOp::And => match (l.as_bool(), r.as_bool()) {
            (Some(a), Some(b)) => Ok(JsonValue::Bool(a && b)),
            _ => Err(format!("`&&` expects Bool operands, got {l} and {r}")),
        },
        BinaryOp::Or => match (l.as_bool(), r.as_bool()) {
            (Some(a), Some(b)) => Ok(JsonValue::Bool(a || b)),
            _ => Err(format!("`||` expects Bool operands, got {l} and {r}")),
        },
        BinaryOp::Coalesce => {
            if l.is_null() {
                Ok(r.clone())
            } else {
                Ok(l.clone())
            }
        }
        BinaryOp::Add => match (l, r) {
            (JsonValue::Number(a), JsonValue::Number(b)) => {
                num_binop(a, b, |x, y| x + y, |x, y| x + y)
            }
            (JsonValue::String(a), JsonValue::String(b)) => {
                Ok(JsonValue::String(format!("{a}{b}")))
            }
            _ => Err(format!("`+` cannot add {l} and {r}")),
        },
        BinaryOp::Sub => match (l.as_number(), r.as_number()) {
            (Some(a), Some(b)) => num_binop(a, b, |x, y| x - y, |x, y| x - y),
            _ => Err(format!("`-` expects numbers, got {l} and {r}")),
        },
        BinaryOp::Mul => match (l.as_number(), r.as_number()) {
            (Some(a), Some(b)) => num_binop(a, b, |x, y| x * y, |x, y| x * y),
            _ => Err(format!("`*` expects numbers, got {l} and {r}")),
        },
        BinaryOp::Div => match (l.as_number(), r.as_number()) {
            (Some(a), Some(b)) => {
                if b.as_f64() == Some(0.0) {
                    return Err("division by zero".to_string());
                }
                num_binop(a, b, |x, y| x / y, |x, y| x / y)
            }
            _ => Err(format!("`/` expects numbers, got {l} and {r}")),
        },
        BinaryOp::Rem => match (l.as_number(), r.as_number()) {
            (Some(a), Some(b)) => {
                if b.as_f64() == Some(0.0) {
                    return Err("modulo by zero".to_string());
                }
                num_binop(a, b, |x, y| x % y, |x, y| x % y)
            }
            _ => Err(format!("`%` expects numbers, got {l} and {r}")),
        },
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor | BinaryOp::Shl | BinaryOp::Shr => {
            eval_cow_binary(op, &CowValue::from_json(l), &CowValue::from_json(r))
                .map(|c| c.to_json())
        }
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            let ord = compare_ordered_json(l, r)?;
            Ok(JsonValue::Bool(match op {
                BinaryOp::Lt => ord.is_lt(),
                BinaryOp::Le => ord.is_le(),
                BinaryOp::Gt => ord.is_gt(),
                BinaryOp::Ge => ord.is_ge(),
                _ => unreachable!(),
            }))
        }
    }
}

fn compare_ordered_json(l: &JsonValue, r: &JsonValue) -> Result<std::cmp::Ordering, String> {
    if let (Some(a), Some(b)) = (l.as_f64(), r.as_f64()) {
        return a
            .partial_cmp(&b)
            .ok_or_else(|| format!("cannot order NaN values: {l} and {r}"));
    }
    if let (Some(a), Some(b)) = (l.as_str(), r.as_str()) {
        return Ok(a.cmp(b));
    }
    if let (Some(a), Some(b)) = (l.as_bool(), r.as_bool()) {
        return Ok(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (l.as_array(), r.as_array()) {
        for (x, y) in a.iter().zip(b.iter()) {
            let c = compare_ordered_json(x, y)?;
            if !c.is_eq() {
                return Ok(c);
            }
        }
        return Ok(a.len().cmp(&b.len()));
    }
    Err(format!(
        "comparison expects ordered values (Int, Float, String, Char, Bool, or tuples), got {l} and {r}"
    ))
}

fn json_eq(a: &JsonValue, b: &JsonValue) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() < f64::EPSILON,
        _ => a == b,
    }
}

fn num_binop(
    a: &serde_json::Number,
    b: &serde_json::Number,
    fi: impl FnOnce(i64, i64) -> i64,
    ff: impl FnOnce(f64, f64) -> f64,
) -> Result<JsonValue, String> {
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        Ok(JsonValue::from(fi(x, y)))
    } else if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        Ok(JsonValue::from(ff(x, y)))
    } else {
        Err("numeric overflow".to_string())
    }
}

// ── Property-Based (`forall`) & State-Machine (`fuzz`) Helpers ──

/// Deterministic, zero-dependency, wasm32-compatible PRNG (SplitMix64).
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_usize(&mut self, upper_exclusive: usize) -> usize {
        if upper_exclusive <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper_exclusive
    }

    fn gen_range_i64(&mut self, lo: i64, hi_inclusive: i64) -> i64 {
        if lo >= hi_inclusive {
            return lo;
        }
        let span = (hi_inclusive as i128 - lo as i128 + 1) as u128;
        let offset = (self.next_u64() as u128) % span;
        (lo as i128 + offset as i128) as i64
    }
}

enum ResolvedDomain {
    IntRange { lo: i64, hi: i64 },
    Values(Vec<JsonValue>),
}

impl ResolvedDomain {
    fn len(&self) -> usize {
        match self {
            Self::IntRange { lo, hi } => {
                if lo > hi {
                    0
                } else {
                    let span = (*hi as i128) - (*lo as i128) + 1;
                    usize::try_from(span).unwrap_or(usize::MAX)
                }
            }
            Self::Values(v) => v.len(),
        }
    }

    fn all_values(&self) -> Vec<JsonValue> {
        match self {
            Self::IntRange { lo, hi } => (*lo..=*hi).map(JsonValue::from).collect(),
            Self::Values(v) => v.clone(),
        }
    }

    fn min_value(&self) -> JsonValue {
        match self {
            Self::IntRange { lo, .. } => JsonValue::from(*lo),
            Self::Values(v) => v.first().cloned().unwrap_or(JsonValue::Null),
        }
    }

    fn max_value(&self) -> JsonValue {
        match self {
            Self::IntRange { hi, .. } => JsonValue::from(*hi),
            Self::Values(v) => v.last().cloned().unwrap_or(JsonValue::Null),
        }
    }

    fn zero_or_min_value(&self) -> JsonValue {
        match self {
            Self::IntRange { lo, hi } => {
                if *lo <= 0 && 0 <= *hi {
                    JsonValue::from(0i64)
                } else {
                    JsonValue::from(*lo)
                }
            }
            Self::Values(v) => v.first().cloned().unwrap_or(JsonValue::Null),
        }
    }

    fn sample(&self, rng: &mut SplitMix64) -> JsonValue {
        match self {
            Self::IntRange { lo, hi } => JsonValue::from(rng.gen_range_i64(*lo, *hi)),
            Self::Values(v) => {
                let idx = rng.gen_usize(v.len());
                v[idx].clone()
            }
        }
    }

    /// Generate strictly simpler/smaller candidate values for counterexample shrinking.
    fn shrink_candidates(&self, cur: &JsonValue) -> Vec<JsonValue> {
        match self {
            Self::IntRange { lo, hi } => {
                let Some(val) = cur.as_i64() else {
                    return Vec::new();
                };
                // Shrink target is `0` when in range, otherwise the bound closest to 0.
                let target = if *lo <= 0 && 0 <= *hi {
                    0
                } else if *lo > 0 {
                    *lo
                } else {
                    *hi
                };
                if val == target {
                    return Vec::new();
                }
                let mut out = Vec::new();
                // 1. Jump straight to target.
                out.push(target);
                // 2. Binary-search halving toward target.
                let mut step = (val as i128 - target as i128) / 2;
                while step != 0 {
                    let cand = (target as i128 + step) as i64;
                    if cand != val && cand >= *lo && cand <= *hi && !out.contains(&cand) {
                        out.push(cand);
                    }
                    step /= 2;
                }
                // 3. Single step toward target (catches sharp thresholds like `x >= 50`).
                let one_closer = if val > target { val - 1 } else { val + 1 };
                if one_closer != val
                    && one_closer >= *lo
                    && one_closer <= *hi
                    && !out.contains(&one_closer)
                {
                    out.push(one_closer);
                }
                out.into_iter().map(JsonValue::from).collect()
            }
            Self::Values(vals) => {
                let Some(pos) = vals.iter().position(|v| v == cur) else {
                    return Vec::new();
                };
                vals[..pos].to_vec()
            }
        }
    }
}

fn synth_fuzz_value(
    type_ref: &TypeRef,
    compilation: &CompilationArtifact,
    rng: &mut SplitMix64,
) -> JsonValue {
    match type_ref {
        TypeRef::Optional(inner) => {
            if rng.gen_usize(4) == 0 {
                JsonValue::Null
            } else {
                synth_fuzz_value(inner, compilation, rng)
            }
        }
        TypeRef::Scalar(ScalarKind::None) => JsonValue::Null,
        TypeRef::Scalar(ScalarKind::Int) => {
            // Mix edge cases and random small integers so guards and overflow boundaries get hit.
            match rng.gen_usize(10) {
                0 => JsonValue::from(0i64),
                1 => JsonValue::from(1i64),
                2 => JsonValue::from(-1i64),
                3 => JsonValue::from(10i64),
                4 => JsonValue::from(50i64),
                5 => JsonValue::from(100i64),
                _ => JsonValue::from(rng.gen_range_i64(-25, 125)),
            }
        }
        TypeRef::Scalar(ScalarKind::Float) => {
            let choices = [0.0, 1.0, -1.0, 0.5, 10.5, 100.0];
            JsonValue::from(choices[rng.gen_usize(choices.len())])
        }
        TypeRef::Scalar(ScalarKind::Bool) => JsonValue::Bool(rng.gen_usize(2) == 1),
        TypeRef::Scalar(ScalarKind::String) => {
            let choices = ["", "a", "item", "test-1", "alpha"];
            JsonValue::String(choices[rng.gen_usize(choices.len())].to_string())
        }
        TypeRef::Scalar(ScalarKind::Char) => {
            let choices = ['a', 'z', '0', '9', ' ', '\n'];
            JsonValue::String(choices[rng.gen_usize(choices.len())].to_string())
        }
        TypeRef::Scalar(ScalarKind::Bytes) => {
            let choices: [&[u8]; 3] = [b"", b"hi", &[0u8, 1, 255]];
            grapheme_artifact::expr::bytes_to_json(choices[rng.gen_usize(choices.len())])
        }
        TypeRef::Named(name) => {
            if let Some(enum_def) = compilation.ast.definitions.iter().find_map(|d| match d {
                Definition::Enum(e) if e.name == *name => Some(e),
                _ => None,
            }) && !enum_def.members.is_empty()
            {
                let idx = rng.gen_usize(enum_def.members.len());
                return JsonValue::String(enum_def.members[idx].clone());
            }
            JsonValue::Null
        }
        TypeRef::List(inner) => {
            let len = rng.gen_usize(3);
            let mut out = Vec::with_capacity(len);
            for _ in 0..len {
                out.push(synth_fuzz_value(inner, compilation, rng));
            }
            JsonValue::Array(out)
        }
        TypeRef::Map(k, v) => {
            let len = rng.gen_usize(3);
            let mut pairs = Vec::with_capacity(len);
            for _ in 0..len {
                pairs.push((
                    synth_fuzz_value(k, compilation, rng),
                    synth_fuzz_value(v, compilation, rng),
                ));
            }
            build_test_map(pairs)
        }
        TypeRef::Set(elem) => {
            let len = rng.gen_usize(3);
            let mut items = Vec::with_capacity(len);
            for _ in 0..len {
                items.push(synth_fuzz_value(elem, compilation, rng));
            }
            build_test_set(items)
        }
        TypeRef::Tuple(elems) => JsonValue::Array(
            elems
                .iter()
                .map(|e| synth_fuzz_value(e, compilation, rng))
                .collect(),
        ),
        _ => JsonValue::Null,
    }
}

// ── Public SDK helpers on GraphemeEngine ──────────────────────

fn compile_for_check_source(
    source: &str,
    options: grapheme_compiler::CompileOptions,
) -> Result<CompilationArtifact, GraphemeSdkError> {
    let ast = grapheme_compiler::parse(source)?;
    let compilation = grapheme_compiler::compile_program(ast, options)?;
    Ok(compilation)
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn compile_for_check_file(
    path: &std::path::Path,
    mut options: grapheme_compiler::CompileOptions,
) -> Result<CompilationArtifact, GraphemeSdkError> {
    let source = std::fs::read_to_string(path).map_err(|err| {
        grapheme_compiler::CompilerError::parse_error(format!(
            "failed to read '{}': {err}",
            path.display()
        ))
    })?;
    if options.source_path.is_none() {
        options.source_path = Some(path.to_path_buf());
    }
    compile_for_check_source(&source, options)
}

impl GraphemeEngine {
    /// Verify all `proof` blocks in Grapheme source code (optionally filtered by name).
    pub fn verify_source(
        &self,
        source: &str,
        filter: Option<&str>,
    ) -> Result<VerificationReport, GraphemeSdkError> {
        let compilation =
            compile_for_check_source(source, self.compiler_options.compile_options.clone())?;
        Ok(verify_program(&compilation, filter))
    }

    /// Verify all `proof` blocks in a `.gr` file on disk (resolving local and `@/` imports).
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub fn verify_file(
        &self,
        path: impl AsRef<std::path::Path>,
        filter: Option<&str>,
    ) -> Result<VerificationReport, GraphemeSdkError> {
        let compilation =
            compile_for_check_file(path.as_ref(), self.compiler_options.compile_options.clone())?;
        Ok(verify_program(&compilation, filter))
    }

    /// Run `test` blocks and/or `proof` blocks in Grapheme source code.
    pub fn run_tests_source(
        &self,
        source: &str,
        options: &TestRunOptions,
    ) -> Result<TestSuiteReport, GraphemeSdkError> {
        let compilation =
            compile_for_check_source(source, self.compiler_options.compile_options.clone())?;
        Ok(run_test_suite(self, &compilation, options))
    }

    /// Run `test` blocks and/or `proof` blocks in a `.gr` file on disk (resolving imports).
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub fn run_tests_file(
        &self,
        path: impl AsRef<std::path::Path>,
        options: &TestRunOptions,
    ) -> Result<TestSuiteReport, GraphemeSdkError> {
        let compilation =
            compile_for_check_file(path.as_ref(), self.compiler_options.compile_options.clone())?;
        Ok(run_test_suite(self, &compilation, options))
    }

    /// Compile a `.gr` file on disk (resolving local and `@/` imports) for statement evaluation.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub fn compile_file_for_eval(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<CompilationArtifact, GraphemeSdkError> {
        compile_for_check_file(path.as_ref(), self.compiler_options.compile_options.clone())
    }

    /// Invoke a compiled statement-body executable (`query`/`mutation`/`task`) by name with JSON arguments.
    pub fn eval_statement_op(
        &self,
        compilation: &CompilationArtifact,
        op_name: &str,
        args: &JsonValue,
    ) -> Result<JsonValue, GraphemeSdkError> {
        let hir_fn = compilation
            .hir
            .executable_defs
            .iter()
            .find(|def| def.name == op_name)
            .ok_or_else(|| {
                GraphemeSdkError::Contract(format!("executable '{op_name}' not found"))
            })?;
        let mut ctx = TestCtx {
            engine: self,
            compilation,
            mode: TargetMode::Standalone,
            locals: HashMap::new(),
            last_result: JsonValue::Null,
            given_state: None,
            store_session: None,
            data_session: None,
            mock_rules: Vec::new(),
            recorded_calls: Arc::new(Mutex::new(Vec::new())),
            assertions: 0,
        };
        match ctx
            .exec_statement_fn(hir_fn, args)
            .map_err(GraphemeSdkError::Contract)?
        {
            ExecOutcome::Ok(val) => Ok(val),
            ExecOutcome::Failed {
                error_type,
                message,
            } => Err(GraphemeSdkError::Contract(match error_type {
                Some(ty) => format!("{ty}: {message}"),
                None => message,
            })),
        }
    }
}
