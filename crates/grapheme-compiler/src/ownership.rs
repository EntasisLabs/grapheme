//! Static ownership state machine and borrow/reference graph analysis (RFC-0009).
//!
//! Combines two formal structures per statement-body executable:
//! 1. **Per-binding ownership state machine** (`Owned` -> `Moved` / `MaybeMoved` -> `Owned`
//!    on `let mut` reassignment) with CFG joins across `if`/`else`, `match`, and `while`
//!    back-edges (`use_after_move`, `move_in_loop`).
//! 2. **Reference & Borrow Graph (`BorrowGraph`)** tracking place paths (`root + fields`),
//!    concurrent `Read` borrows, exclusive `Mut` borrows, disjoint field borrows,
//!    construction-inferred provenance for `ref struct`s, and transitive escape checking
//!    against operation `on <param>` lifetime contracts (`move_while_borrowed`,
//!    `mutate_while_borrowed`, `aliasing_mut`, `borrow_of_temporary`, `ref_escape`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::ast::{Cond, ForBinding, ForIterable, MatchArm, MatchPattern, SExpr, Stmt, TypeRef};
use crate::error::{GraphemeError, SpanGuard};
use crate::hir::{HirExecutable, HirProgram};

pub(crate) fn check(hir: &HirProgram) -> Result<(), GraphemeError> {
    let ops: HashMap<&str, &HirExecutable> = hir
        .executable_defs
        .iter()
        .map(|d| (d.name.as_str(), d))
        .collect();
    let ref_structs: HashSet<&str> = hir
        .struct_defs
        .iter()
        .filter(|s| s.is_ref)
        .map(|s| s.name.as_str())
        .collect();
    let borrowed_fields: HashSet<&str> = hir
        .struct_defs
        .iter()
        .flat_map(|s| s.fields.iter())
        .filter(|f| param_is_borrowed(&f.type_ref, &ref_structs))
        .map(|f| f.name.as_str())
        .collect();

    for def in &hir.executable_defs {
        if def.statements.is_empty() {
            continue;
        }
        let _guard = def.span.map(SpanGuard::for_pos);
        let mut checker = OwnershipChecker::new(def, &ops, &ref_structs, &borrowed_fields);
        checker.check_stmts(&def.statements)?;
    }
    Ok(())
}

// ── State Machine ─────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingState {
    Owned,
    Moved,
    MaybeMoved,
}

impl BindingState {
    fn join(a: Self, b: Self) -> Self {
        match (a, b) {
            (Self::Owned, Self::Owned) => Self::Owned,
            (Self::Moved, Self::Moved) => Self::Moved,
            _ => Self::MaybeMoved,
        }
    }
}

// ── Place Paths & Borrow Graph ────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Place {
    pub root: String,
    pub fields: Vec<String>,
}

impl Place {
    pub(crate) fn root(name: impl Into<String>) -> Self {
        Self {
            root: name.into(),
            fields: Vec::new(),
        }
    }

    pub(crate) fn with_fields(root: impl Into<String>, fields: Vec<String>) -> Self {
        Self {
            root: root.into(),
            fields,
        }
    }

    /// Two places overlap iff they share a root and one field path is a prefix of the other.
    /// Disjoint fields (`pair.left` vs `pair.right`) do NOT overlap.
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        if self.root != other.root {
            return false;
        }
        let min_len = self.fields.len().min(other.fields.len());
        self.fields[..min_len] == other.fields[..min_len]
    }

    pub(crate) fn display(&self) -> String {
        if self.fields.is_empty() {
            self.root.clone()
        } else {
            format!("{}.{}", self.root, self.fields.join("."))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum BorrowMode {
    Read,
    Mut,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum BorrowTarget {
    /// Borrows a local/parameter place in the current frame.
    Place(Place),
    /// Symbolic caller anchor corresponding to an input parameter.
    Anchor(String),
    /// Borrows an anonymous rvalue temporary (cannot escape current statement).
    Temporary,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct BorrowEdge {
    target: BorrowTarget,
    mode: BorrowMode,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TerminalRoot {
    Anchor(String),
    Local(String, usize),
    Temporary,
}

/// Snapshot of ownership states and active borrow graph at a CFG point.
#[derive(Debug, Clone)]
struct FlowState {
    states: BTreeMap<String, BindingState>,
    depths: BTreeMap<String, usize>,
    /// Outgoing borrow edges held by each live binding (`holder -> [targets]`).
    edges: BTreeMap<String, Vec<BorrowEdge>>,
    /// Bindings that have been referenced at least once since creation (used for NLL release).
    used: BTreeSet<String>,
}

impl FlowState {
    fn new() -> Self {
        Self {
            states: BTreeMap::new(),
            depths: BTreeMap::new(),
            edges: BTreeMap::new(),
            used: BTreeSet::new(),
        }
    }

    fn join(a: &Self, b: &Self) -> Self {
        let mut out = a.clone();
        for (name, &b_state) in &b.states {
            if let Some(&a_state) = a.states.get(name) {
                out.states
                    .insert(name.clone(), BindingState::join(a_state, b_state));
            }
        }
        for (holder, b_edges) in &b.edges {
            if a.depths.contains_key(holder) {
                let entry = out.edges.entry(holder.clone()).or_default();
                for edge in b_edges {
                    if !entry.contains(edge) {
                        entry.push(edge.clone());
                    }
                }
            }
        }
        for u in &b.used {
            if a.depths.contains_key(u) {
                out.used.insert(u.clone());
            }
        }
        out
    }

    fn exit_depth(&mut self, depth: usize) {
        let removed: Vec<String> = self
            .depths
            .iter()
            .filter(|(_, d)| **d >= depth)
            .map(|(k, _)| k.clone())
            .collect();
        for name in removed {
            self.depths.remove(&name);
            self.states.remove(&name);
            self.edges.remove(&name);
            self.used.remove(&name);
        }
    }

    /// Release borrows held by bindings in `current_depth` that have already been used
    /// at least once and are never referenced again in the remaining statements of the block.
    fn release_dead_borrows(&mut self, current_depth: usize, remaining_refs: &HashSet<String>) {
        let to_release: Vec<String> = self
            .edges
            .keys()
            .filter(|holder| {
                self.depths.get(*holder).copied() == Some(current_depth)
                    && self.used.contains(*holder)
                    && !remaining_refs.contains(*holder)
            })
            .cloned()
            .collect();
        for holder in to_release {
            self.edges.remove(&holder);
        }
    }

    /// Collect all active `(holder, target_place, mode)` pairs directly or transitively
    /// reachable from live borrow holders.
    fn active_place_borrows(&self) -> Vec<(String, Place, BorrowMode)> {
        let mut result = Vec::new();
        for holder in self.edges.keys() {
            let mut visited = HashSet::new();
            let mut stack: Vec<BorrowEdge> = self.edges.get(holder).cloned().unwrap_or_default();
            while let Some(edge) = stack.pop() {
                if let BorrowTarget::Place(place) = edge.target {
                    result.push((holder.clone(), place.clone(), edge.mode));
                    if visited.insert(place.root.clone())
                        && let Some(upstream) = self.edges.get(&place.root)
                    {
                        stack.extend(upstream.iter().cloned());
                    }
                }
            }
        }
        result
    }

    /// Find any active borrow overlapping `place` (optionally excluding a specific `ignore_holder`).
    fn conflicting_borrow(
        &self,
        place: &Place,
        required_mode: BorrowMode,
        ignore_holder: Option<&str>,
    ) -> Option<(String, Place, BorrowMode)> {
        for (holder, target, mode) in self.active_place_borrows() {
            if ignore_holder == Some(holder.as_str()) {
                continue;
            }
            if !target.overlaps(place) {
                continue;
            }
            match (required_mode, mode) {
                // Multiple Read borrows coexist freely.
                (BorrowMode::Read, BorrowMode::Read) => {}
                // Mut conflicts with both Read and Mut; Read conflicts with Mut.
                _ => return Some((holder, target, mode)),
            }
        }
        None
    }

    /// Walk transitive edges from `edges` to find all terminal provenance roots
    /// (caller parameter anchors, local frame bindings, or temporaries).
    fn terminal_roots(&self, edges: &[BorrowEdge]) -> BTreeSet<TerminalRoot> {
        let mut roots = BTreeSet::new();
        let mut visited_bindings = HashSet::new();
        let mut stack: Vec<BorrowEdge> = edges.to_vec();
        while let Some(edge) = stack.pop() {
            match edge.target {
                BorrowTarget::Anchor(param) => {
                    roots.insert(TerminalRoot::Anchor(param));
                }
                BorrowTarget::Temporary => {
                    roots.insert(TerminalRoot::Temporary);
                }
                BorrowTarget::Place(place) => {
                    if let Some(upstream) = self.edges.get(&place.root)
                        && !upstream.is_empty()
                    {
                        if visited_bindings.insert(place.root.clone()) {
                            stack.extend(upstream.iter().cloned());
                        }
                    } else {
                        let depth = self.depths.get(&place.root).copied().unwrap_or(0);
                        if depth == 0 {
                            roots.insert(TerminalRoot::Anchor(place.root));
                        } else {
                            roots.insert(TerminalRoot::Local(place.root, depth));
                        }
                    }
                }
            }
        }
        roots
    }
}

// ── Checker ───────────────────────────────────────────────────

struct LoopFlow {
    loop_depth: usize,
    break_flows: Vec<FlowState>,
    continue_flows: Vec<FlowState>,
}

struct OwnershipChecker<'a> {
    def: &'a HirExecutable,
    ops: &'a HashMap<&'a str, &'a HirExecutable>,
    borrowed_fields: &'a HashSet<&'a str>,
    flow: FlowState,
    depth: usize,
    loop_frames: Vec<LoopFlow>,
}

impl<'a> OwnershipChecker<'a> {
    fn new(
        def: &'a HirExecutable,
        ops: &'a HashMap<&'a str, &'a HirExecutable>,
        ref_structs: &HashSet<&str>,
        borrowed_fields: &'a HashSet<&'a str>,
    ) -> Self {
        let mut flow = FlowState::new();
        for param in &def.params {
            flow.states.insert(param.name.clone(), BindingState::Owned);
            flow.depths.insert(param.name.clone(), 0);
            if param_is_borrowed(&param.type_ref, ref_structs) {
                flow.edges.insert(
                    param.name.clone(),
                    vec![BorrowEdge {
                        target: BorrowTarget::Anchor(param.name.clone()),
                        mode: BorrowMode::Read,
                    }],
                );
            }
        }
        Self {
            def,
            ops,
            borrowed_fields,
            flow,
            depth: 1,
            loop_frames: Vec::new(),
        }
    }

    fn check_stmts(&mut self, stmts: &[Stmt]) -> Result<(), GraphemeError> {
        for (idx, stmt) in stmts.iter().enumerate() {
            let mut remaining = HashSet::new();
            for later in &stmts[idx..] {
                collect_stmt_refs(later, &mut remaining);
            }
            self.flow.release_dead_borrows(self.depth, &remaining);
            self.check_stmt(stmt)?;
        }
        Ok(())
    }

    fn check_stmt(&mut self, stmt: &Stmt) -> Result<(), GraphemeError> {
        match stmt {
            Stmt::Let {
                name, expr, span, ..
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let edges = self.eval_expr(expr)?;
                self.flow.states.insert(name.clone(), BindingState::Owned);
                self.flow.depths.insert(name.clone(), self.depth);
                if !edges.is_empty() {
                    self.flow.edges.insert(name.clone(), edges);
                } else {
                    self.flow.edges.remove(name);
                }
                self.flow.used.remove(name);
            }
            Stmt::LetTuple {
                names, expr, span, ..
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let edges = self.eval_expr(expr)?;
                for name in names {
                    if name != "_" {
                        self.flow.states.insert(name.clone(), BindingState::Owned);
                        self.flow.depths.insert(name.clone(), self.depth);
                        if !edges.is_empty() {
                            self.flow.edges.insert(name.clone(), edges.clone());
                        }
                        self.flow.used.remove(name);
                    }
                }
            }
            Stmt::Assign {
                target,
                fields,
                expr,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let val_edges = self.eval_expr(expr)?;
                let place = Place::with_fields(target.clone(), fields.clone());

                if !fields.is_empty() {
                    // Mutating a field requires the base binding to be currently Owned.
                    self.require_owned(target, "mutate")?;
                }
                if let Some((holder, borrowed_place, _)) =
                    self.flow.conflicting_borrow(&place, BorrowMode::Mut, None)
                {
                    return Err(GraphemeError::type_error(format!(
                        "error[mutate_while_borrowed]: cannot mutate '{}' while '{}' holds an active borrow of '{}'",
                        place.display(),
                        holder,
                        borrowed_place.display()
                    )));
                }

                // Prevent storing a borrow of an inner-scope local into an outer binding.
                let target_depth = self.flow.depths.get(target).copied().unwrap_or(0);
                for root in self.flow.terminal_roots(&val_edges) {
                    match root {
                        TerminalRoot::Local(local, d) if d > target_depth => {
                            return Err(GraphemeError::type_error(format!(
                                "error[ref_escape]: cannot assign borrow of inner-scope binding '{local}' into outer binding '{target}'"
                            )));
                        }
                        TerminalRoot::Temporary => {
                            return Err(GraphemeError::type_error(format!(
                                "error[ref_escape]: cannot assign borrow of a temporary value into '{target}'"
                            )));
                        }
                        _ => {}
                    }
                }

                if fields.is_empty() {
                    // Whole-binding reassignment restores a moved `let mut` binding to Owned.
                    self.flow.states.insert(target.clone(), BindingState::Owned);
                    if !val_edges.is_empty() {
                        self.flow.edges.insert(target.clone(), val_edges);
                    } else {
                        self.flow.edges.remove(target);
                    }
                } else if !val_edges.is_empty() {
                    let entry = self.flow.edges.entry(target.clone()).or_default();
                    for e in val_edges {
                        if !entry.contains(&e) {
                            entry.push(e);
                        }
                    }
                }
            }
            Stmt::While {
                cond,
                max,
                body,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                if let Some(max_expr) = max {
                    self.eval_expr(max_expr)?;
                }
                self.eval_expr(cond)?;
                let pre_states = self.flow.states.clone();
                let pre_flow = self.flow.clone();

                let loop_depth = self.depth + 1;
                self.depth = loop_depth;
                self.loop_frames.push(LoopFlow {
                    loop_depth,
                    break_flows: Vec::new(),
                    continue_flows: Vec::new(),
                });
                let res = self.check_stmts(body);
                self.flow.exit_depth(loop_depth);
                self.depth -= 1;
                let frame = self.loop_frames.pop().unwrap();
                res?;

                let body_diverges = stmts_diverge(body);
                if !body_diverges {
                    check_loop_backedge_moves(&pre_states, &self.flow, "while")?;
                }
                for cont_flow in &frame.continue_flows {
                    check_loop_backedge_moves(&pre_states, cont_flow, "while")?;
                }

                // Loop may run 0 or more times: join pre-loop, fallthrough (if any), and break flows.
                let mut post = pre_flow;
                if !body_diverges {
                    post = FlowState::join(&post, &self.flow);
                }
                for brk in &frame.break_flows {
                    post = FlowState::join(&post, brk);
                }
                self.flow = post;
            }
            Stmt::Loop { max, body, span } => {
                let _guard = SpanGuard::for_pos(*span);
                if let Some(max_expr) = max {
                    self.eval_expr(max_expr)?;
                }
                let pre_states = self.flow.states.clone();
                let pre_flow = self.flow.clone();

                let loop_depth = self.depth + 1;
                self.depth = loop_depth;
                self.loop_frames.push(LoopFlow {
                    loop_depth,
                    break_flows: Vec::new(),
                    continue_flows: Vec::new(),
                });
                let res = self.check_stmts(body);
                self.flow.exit_depth(loop_depth);
                self.depth -= 1;
                let frame = self.loop_frames.pop().unwrap();
                res?;

                let body_diverges = stmts_diverge(body);
                if !body_diverges {
                    check_loop_backedge_moves(&pre_states, &self.flow, "loop")?;
                }
                for cont_flow in &frame.continue_flows {
                    check_loop_backedge_moves(&pre_states, cont_flow, "loop")?;
                }

                if max.is_some() {
                    let mut post = pre_flow;
                    if !body_diverges {
                        post = FlowState::join(&post, &self.flow);
                    }
                    for brk in &frame.break_flows {
                        post = FlowState::join(&post, brk);
                    }
                    self.flow = post;
                } else if let Some(first) = frame.break_flows.first() {
                    let mut post = first.clone();
                    for brk in &frame.break_flows[1..] {
                        post = FlowState::join(&post, brk);
                    }
                    self.flow = post;
                } else {
                    self.flow = pre_flow;
                }
            }
            Stmt::For {
                binding,
                iterable,
                body,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let iter_edges: Vec<BorrowEdge> = match iterable {
                    ForIterable::Range { start, end, .. } => {
                        self.eval_expr(start)?;
                        self.eval_expr(end)?;
                        Vec::new()
                    }
                    ForIterable::Collection(expr) => {
                        let mut edges = self.eval_expr(expr)?;
                        if let Some(place) = extract_place(expr) {
                            let edge = BorrowEdge {
                                target: BorrowTarget::Place(place),
                                mode: BorrowMode::Read,
                            };
                            if !edges.contains(&edge) {
                                edges.push(edge);
                            }
                        }
                        edges
                    }
                };

                let pre_states = self.flow.states.clone();
                let pre_flow = self.flow.clone();

                let loop_depth = self.depth + 1;
                self.depth = loop_depth;
                if !iter_edges.is_empty() {
                    let holder = format!("__for_iter_{loop_depth}");
                    self.flow.depths.insert(holder.clone(), loop_depth);
                    self.flow.edges.insert(holder, iter_edges.clone());
                }
                match binding {
                    ForBinding::Single(name) => {
                        if name != "_" {
                            self.flow.states.insert(name.clone(), BindingState::Owned);
                            self.flow.depths.insert(name.clone(), loop_depth);
                        }
                    }
                    ForBinding::Ref(name) => {
                        if name != "_" {
                            self.flow.states.insert(name.clone(), BindingState::Owned);
                            self.flow.depths.insert(name.clone(), loop_depth);
                            if !iter_edges.is_empty() {
                                self.flow.edges.insert(name.clone(), iter_edges);
                            }
                        }
                    }
                    ForBinding::Indexed { item, index } => {
                        for name in [item, index] {
                            if name != "_" {
                                self.flow.states.insert(name.clone(), BindingState::Owned);
                                self.flow.depths.insert(name.clone(), loop_depth);
                            }
                        }
                    }
                    ForBinding::Tuple(names) => {
                        for name in names {
                            if name != "_" {
                                self.flow.states.insert(name.clone(), BindingState::Owned);
                                self.flow.depths.insert(name.clone(), loop_depth);
                            }
                        }
                    }
                }

                self.loop_frames.push(LoopFlow {
                    loop_depth,
                    break_flows: Vec::new(),
                    continue_flows: Vec::new(),
                });
                let res = self.check_stmts(body);
                self.flow.exit_depth(loop_depth);
                self.depth -= 1;
                let frame = self.loop_frames.pop().unwrap();
                res?;

                let body_diverges = stmts_diverge(body);
                if !body_diverges {
                    check_loop_backedge_moves(&pre_states, &self.flow, "for")?;
                }
                for cont_flow in &frame.continue_flows {
                    check_loop_backedge_moves(&pre_states, cont_flow, "for")?;
                }

                let mut post = pre_flow;
                if !body_diverges {
                    post = FlowState::join(&post, &self.flow);
                }
                for brk in &frame.break_flows {
                    post = FlowState::join(&post, brk);
                }
                self.flow = post;
            }
            Stmt::Break { span } => {
                let _guard = SpanGuard::for_pos(*span);
                if let Some(frame) = self.loop_frames.last_mut() {
                    let mut snap = self.flow.clone();
                    snap.exit_depth(frame.loop_depth);
                    frame.break_flows.push(snap);
                }
            }
            Stmt::Continue { span } => {
                let _guard = SpanGuard::for_pos(*span);
                if let Some(frame) = self.loop_frames.last_mut() {
                    let mut snap = self.flow.clone();
                    snap.exit_depth(frame.loop_depth);
                    frame.continue_flows.push(snap);
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let mut then_binding: Option<String> = None;
                match cond {
                    Cond::Expr(e) => {
                        self.eval_expr(e)?;
                    }
                    Cond::Is { expr, binding, .. } => {
                        self.eval_expr(expr)?;
                        then_binding = Some(binding.clone());
                    }
                    Cond::IsNone { expr } => {
                        self.eval_expr(expr)?;
                    }
                }

                let before = self.flow.clone();
                let branch_depth = self.depth + 1;

                // Then branch
                self.depth = branch_depth;
                if let Some(b) = then_binding {
                    self.flow.states.insert(b.clone(), BindingState::Owned);
                    self.flow.depths.insert(b, branch_depth);
                }
                let then_res = self.check_stmts(then_body);
                self.flow.exit_depth(branch_depth);
                self.depth -= 1;
                then_res?;
                let then_flow = self.flow.clone();
                let then_diverges = stmts_diverge(then_body);

                // Else branch
                if let Some(else_stmts) = else_body {
                    self.flow = before;
                    self.depth = branch_depth;
                    let else_res = self.check_stmts(else_stmts);
                    self.flow.exit_depth(branch_depth);
                    self.depth -= 1;
                    else_res?;
                    let else_diverges = stmts_diverge(else_stmts);
                    self.flow = match (then_diverges, else_diverges) {
                        (true, false) => self.flow.clone(),
                        (false, true) => then_flow,
                        _ => FlowState::join(&then_flow, &self.flow),
                    };
                } else if then_diverges {
                    self.flow = before;
                } else {
                    self.flow = FlowState::join(&before, &then_flow);
                }
            }
            Stmt::Match {
                scrutinee,
                arms,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let scrut_edges = self.eval_expr(scrutinee)?;
                self.check_match_arms(&scrut_edges, arms)?;
            }
            Stmt::Return { expr, span } => {
                let _guard = SpanGuard::for_pos(*span);
                if let Some(e) = expr {
                    let ret_edges = self.eval_expr(e)?;
                    self.verify_return_provenance(&ret_edges)?;
                }
            }
            Stmt::Fail { fields, span, .. } => {
                let _guard = SpanGuard::for_pos(*span);
                for (_, e) in fields {
                    let edges = self.eval_expr(e)?;
                    if !edges.is_empty() {
                        return Err(GraphemeError::type_error(
                            "error[ref_escape]: error value cannot carry a borrowed reference"
                                .to_string(),
                        ));
                    }
                }
            }
            Stmt::Assert { cond, span, .. } => {
                let _guard = SpanGuard::for_pos(*span);
                self.eval_expr(cond)?;
            }
            Stmt::Expr { expr, span } => {
                let _guard = SpanGuard::for_pos(*span);
                self.eval_expr(expr)?;
            }
        }
        Ok(())
    }

    fn check_match_arms(
        &mut self,
        scrut_edges: &[BorrowEdge],
        arms: &[MatchArm],
    ) -> Result<Vec<BorrowEdge>, GraphemeError> {
        let before = self.flow.clone();
        let arm_depth = self.depth + 1;
        let mut joined: Option<FlowState> = None;
        let mut result_edges = Vec::new();

        for arm in arms {
            self.flow = before.clone();
            self.depth = arm_depth;
            let bindings_carry_borrow = !matches!(
                arm.pattern,
                MatchPattern::VariantUnit { .. }
                    | MatchPattern::VariantTuple { .. }
                    | MatchPattern::VariantRecord { .. }
            );
            for b in pattern_bindings(&arm.pattern) {
                self.flow.states.insert(b.clone(), BindingState::Owned);
                self.flow.depths.insert(b.clone(), arm_depth);
                if bindings_carry_borrow && !scrut_edges.is_empty() {
                    self.flow.edges.insert(b, scrut_edges.to_vec());
                }
            }
            let (arm_res, diverges) = match (&arm.expr, &arm.block) {
                (Some(expr), None) => match self.eval_expr(expr) {
                    Ok(edges) => {
                        for e in edges {
                            if !result_edges.contains(&e) {
                                result_edges.push(e);
                            }
                        }
                        (Ok(()), false)
                    }
                    Err(err) => (Err(err), false),
                },
                (None, Some(block)) => (self.check_stmts(block), stmts_diverge(block)),
                _ => (Ok(()), false),
            };
            self.flow.exit_depth(arm_depth);
            self.depth -= 1;
            arm_res?;

            if !diverges {
                joined = Some(match joined {
                    None => self.flow.clone(),
                    Some(acc) => FlowState::join(&acc, &self.flow),
                });
            }
        }
        if let Some(final_flow) = joined {
            self.flow = final_flow;
        }
        Ok(result_edges)
    }

    fn verify_return_provenance(&self, ret_edges: &[BorrowEdge]) -> Result<(), GraphemeError> {
        if ret_edges.is_empty() {
            return Ok(());
        }
        for root in self.flow.terminal_roots(ret_edges) {
            match root {
                TerminalRoot::Anchor(param) => {
                    if !self.def.return_on.contains(&param) {
                        let expected = if self.def.return_on.is_empty() {
                            "no 'on' contract".to_string()
                        } else {
                            format!("'on {}'", self.def.return_on.join(" | "))
                        };
                        return Err(GraphemeError::type_error(format!(
                            "error[ref_escape]: returned reference borrows parameter '{param}', which is not permitted by {} on '{}'",
                            expected, self.def.name
                        )));
                    }
                }
                TerminalRoot::Local(local, _) => {
                    return Err(GraphemeError::type_error(format!(
                        "error[ref_escape]: returned reference borrows local binding '{local}', which does not outlive '{}'",
                        self.def.name
                    )));
                }
                TerminalRoot::Temporary => {
                    return Err(GraphemeError::type_error(format!(
                        "error[ref_escape]: returned reference borrows a temporary value, which does not outlive '{}'",
                        self.def.name
                    )));
                }
            }
        }
        Ok(())
    }

    fn require_owned(&self, name: &str, action: &str) -> Result<(), GraphemeError> {
        match self.flow.states.get(name) {
            Some(BindingState::Moved) => Err(GraphemeError::type_error(format!(
                "error[use_after_move]: cannot {action} '{name}' because it was moved"
            ))),
            Some(BindingState::MaybeMoved) => Err(GraphemeError::type_error(format!(
                "error[use_after_move]: cannot {action} '{name}' because it may have been moved on a prior branch"
            ))),
            _ => Ok(()),
        }
    }

    fn eval_expr(&mut self, expr: &SExpr) -> Result<Vec<BorrowEdge>, GraphemeError> {
        match expr {
            SExpr::Value(_) | SExpr::VariantUnit { .. } => Ok(Vec::new()),
            SExpr::Name(name) => {
                if self.flow.states.contains_key(name) {
                    self.require_owned(name, "use")?;
                    self.flow.used.insert(name.clone());
                    if let Some(edges) = self.flow.edges.get(name) {
                        return Ok(edges.clone());
                    }
                }
                Ok(Vec::new())
            }
            SExpr::Field { base, field } => {
                if let Some(place) = extract_place(expr)
                    && self.flow.states.contains_key(&place.root)
                {
                    self.require_owned(&place.root, "read")?;
                    self.flow.used.insert(place.root.clone());
                    if self.borrowed_fields.contains(field.as_str())
                        && let Some(edges) = self.flow.edges.get(&place.root)
                    {
                        return Ok(edges.clone());
                    }
                    return Ok(Vec::new());
                }
                let edges = self.eval_expr(base)?;
                if self.borrowed_fields.contains(field.as_str()) {
                    Ok(edges)
                } else {
                    Ok(Vec::new())
                }
            }
            SExpr::Move(inner) => {
                let SExpr::Name(name) = inner.as_ref() else {
                    return Err(GraphemeError::type_error(
                        "error[invalid_move]: 'move' requires a local or parameter binding name"
                            .to_string(),
                    ));
                };
                self.require_owned(name, "move")?;
                let place = Place::root(name.clone());
                if let Some((holder, borrowed_place, _)) =
                    self.flow.conflicting_borrow(&place, BorrowMode::Mut, None)
                {
                    return Err(GraphemeError::type_error(format!(
                        "error[move_while_borrowed]: cannot move '{name}' while '{}' holds an active borrow of '{}'",
                        holder,
                        borrowed_place.display()
                    )));
                }
                let transferred_edges = self.flow.edges.remove(name).unwrap_or_default();
                self.flow.states.insert(name.clone(), BindingState::Moved);
                Ok(transferred_edges)
            }
            SExpr::Ref(inner) => {
                if let Some(place) = extract_place(inner) {
                    if self.flow.states.contains_key(&place.root) {
                        self.require_owned(&place.root, "borrow")?;
                        if let Some((holder, borrowed_place, _)) =
                            self.flow.conflicting_borrow(&place, BorrowMode::Read, None)
                        {
                            return Err(GraphemeError::type_error(format!(
                                "error[aliasing_mut]: cannot borrow '{}' while '{}' holds an active mutable borrow of '{}'",
                                place.display(),
                                holder,
                                borrowed_place.display()
                            )));
                        }
                        self.flow.used.insert(place.root.clone());
                        if let Some(existing) = self.flow.edges.get(&place.root)
                            && !existing.is_empty()
                        {
                            return Ok(existing.clone());
                        }
                        return Ok(vec![BorrowEdge {
                            target: BorrowTarget::Place(place),
                            mode: BorrowMode::Read,
                        }]);
                    }
                    return Ok(vec![BorrowEdge {
                        target: BorrowTarget::Temporary,
                        mode: BorrowMode::Read,
                    }]);
                }
                let inner_edges = self.eval_expr(inner)?;
                if !inner_edges.is_empty() {
                    Ok(inner_edges)
                } else {
                    Ok(vec![BorrowEdge {
                        target: BorrowTarget::Temporary,
                        mode: BorrowMode::Read,
                    }])
                }
            }
            SExpr::MutArg(inner) => {
                // Directly evaluated only inside eval_call; fallback evaluates inner.
                self.eval_expr(inner)
            }
            SExpr::Cast { expr: inner, .. } => {
                self.eval_expr(inner)?;
                Ok(Vec::new())
            }
            SExpr::Call {
                module, name, args, ..
            } => self.eval_call(module.as_deref(), name, args),
            SExpr::Struct { fields, .. } => {
                let mut edges = Vec::new();
                for (_, val) in fields {
                    for e in self.eval_expr(val)? {
                        if !edges.contains(&e) {
                            edges.push(e);
                        }
                    }
                }
                Ok(edges)
            }
            SExpr::VariantTuple { args, .. } => {
                for a in args {
                    self.eval_expr(a)?;
                }
                Ok(Vec::new())
            }
            SExpr::Tuple(elems) => {
                let mut edges = Vec::new();
                for el in elems {
                    for e in self.eval_expr(el)? {
                        if !edges.contains(&e) {
                            edges.push(e);
                        }
                    }
                }
                Ok(edges)
            }
            SExpr::TupleIndex { tuple, .. } => self.eval_expr(tuple),
            SExpr::Question(inner) | SExpr::Unary(_, inner) => self.eval_expr(inner),
            SExpr::Binary(_, left, right) => {
                let mut edges = self.eval_expr(left)?;
                for e in self.eval_expr(right)? {
                    if !edges.contains(&e) {
                        edges.push(e);
                    }
                }
                Ok(edges)
            }
            SExpr::List(items) | SExpr::Set { items, .. } => {
                for item in items {
                    self.eval_expr(item)?;
                }
                Ok(Vec::new())
            }
            SExpr::Map { entries, .. } => {
                for (k, v) in entries {
                    self.eval_expr(k)?;
                    self.eval_expr(v)?;
                }
                Ok(Vec::new())
            }
            SExpr::Object(fields) => {
                for (_, v) in fields {
                    self.eval_expr(v)?;
                }
                Ok(Vec::new())
            }
            SExpr::MethodCall {
                receiver,
                method,
                args,
            } => {
                let recv_place = extract_place(receiver);
                let recv_edges = self.eval_expr(receiver)?;
                for (_, arg) in args {
                    self.eval_expr(arg)?;
                }
                if method == "to_owned" {
                    return Ok(Vec::new());
                }
                if method == "slice_ref" {
                    if !recv_edges.is_empty() {
                        return Ok(recv_edges);
                    }
                    if let Some(place) = recv_place
                        && self.flow.states.contains_key(&place.root)
                    {
                        return Ok(vec![BorrowEdge {
                            target: BorrowTarget::Place(place),
                            mode: BorrowMode::Read,
                        }]);
                    }
                    return Ok(vec![BorrowEdge {
                        target: BorrowTarget::Temporary,
                        mode: BorrowMode::Read,
                    }]);
                }
                Ok(Vec::new())
            }
            SExpr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.eval_expr(cond)?;
                let before = self.flow.clone();
                let mut edges = self.eval_expr(then_expr)?;
                let then_flow = self.flow.clone();
                self.flow = before;
                for e in self.eval_expr(else_expr)? {
                    if !edges.contains(&e) {
                        edges.push(e);
                    }
                }
                self.flow = FlowState::join(&then_flow, &self.flow);
                Ok(edges)
            }
            SExpr::Match { scrutinee, arms } => {
                let scrut_edges = self.eval_expr(scrutinee)?;
                self.check_match_arms(&scrut_edges, arms)
            }
            SExpr::Pipe { left, right } => {
                self.eval_expr(left)?;
                self.eval_expr(right)
            }
        }
    }

    fn eval_call(
        &mut self,
        module: Option<&str>,
        name: &str,
        args: &[(String, SExpr)],
    ) -> Result<Vec<BorrowEdge>, GraphemeError> {
        let Some(callee) = (if module.is_none() {
            self.ops.get(name).copied()
        } else {
            None
        }) else {
            for (_, arg_expr) in args {
                self.eval_expr(arg_expr)?;
            }
            return Ok(Vec::new());
        };

        // Track all call-site borrows `(arg_name, place, mode)` to enforce Law of Exclusivity.
        let mut call_borrows: Vec<(String, Place, BorrowMode)> = Vec::new();
        let mut return_edges: Vec<BorrowEdge> = Vec::new();

        for (arg_name, arg_expr) in args {
            let param = callee.params.iter().find(|p| &p.name == arg_name);
            let is_mut = param.is_some_and(|p| p.is_mut);
            let is_ref_param = param.is_some_and(|p| matches!(p.type_ref, TypeRef::Ref(_)));
            let is_on_anchor = callee.return_on.contains(arg_name);

            if is_mut {
                let SExpr::MutArg(place_expr) = arg_expr else {
                    continue;
                };
                if let Some(place) = extract_place(place_expr) {
                    self.require_owned(&place.root, "mutably borrow")?;
                    self.flow.used.insert(place.root.clone());
                    // Check against existing active borrows in outer scope.
                    if let Some((holder, borrowed, _)) =
                        self.flow.conflicting_borrow(&place, BorrowMode::Mut, None)
                    {
                        return Err(GraphemeError::type_error(format!(
                            "error[aliasing_mut]: cannot pass 'mut {}' to '{name}.{arg_name}' while '{}' holds an active borrow of '{}'",
                            place.display(),
                            holder,
                            borrowed.display()
                        )));
                    }
                    call_borrows.push((arg_name.clone(), place.clone(), BorrowMode::Mut));
                    if is_on_anchor {
                        return_edges.push(BorrowEdge {
                            target: BorrowTarget::Place(place),
                            mode: BorrowMode::Read,
                        });
                    }
                }
                continue;
            }

            if is_on_anchor {
                if matches!(arg_expr, SExpr::Move(_)) {
                    return Err(GraphemeError::type_error(format!(
                        "error[borrow_of_temporary]: cannot pass 'move' expression to 'on'-anchored parameter '{arg_name}' of '{name}'"
                    )));
                }
                let unwrapped = match arg_expr {
                    SExpr::Ref(inner) => inner.as_ref(),
                    other => other,
                };
                let Some(place) = extract_place(unwrapped) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[borrow_of_temporary]: cannot borrow temporary expression for 'on'-anchored parameter '{arg_name}' of '{name}'"
                    )));
                };
                if !self.flow.states.contains_key(&place.root) {
                    return Err(GraphemeError::type_error(format!(
                        "error[borrow_of_temporary]: cannot borrow temporary expression for 'on'-anchored parameter '{arg_name}' of '{name}'"
                    )));
                }
                self.require_owned(&place.root, "borrow")?;
                self.flow.used.insert(place.root.clone());
                call_borrows.push((arg_name.clone(), place.clone(), BorrowMode::Read));
                return_edges.push(BorrowEdge {
                    target: BorrowTarget::Place(place),
                    mode: BorrowMode::Read,
                });
                continue;
            }

            if is_ref_param {
                let unwrapped = match arg_expr {
                    SExpr::Ref(inner) => inner.as_ref(),
                    other => other,
                };
                if let Some(place) = extract_place(unwrapped)
                    && self.flow.states.contains_key(&place.root)
                {
                    self.require_owned(&place.root, "borrow")?;
                    self.flow.used.insert(place.root.clone());
                    call_borrows.push((arg_name.clone(), place, BorrowMode::Read));
                    continue;
                }
                self.eval_expr(arg_expr)?;
                continue;
            }

            // Regular value argument: record read place for aliasing detection with sibling `mut` args.
            if let Some(place) = extract_place(arg_expr)
                && self.flow.states.contains_key(&place.root)
            {
                call_borrows.push((arg_name.clone(), place, BorrowMode::Read));
            }
            self.eval_expr(arg_expr)?;
        }

        // Enforce Law of Exclusivity pairwise across all arguments of this call!
        for i in 0..call_borrows.len() {
            for j in (i + 1)..call_borrows.len() {
                let (ref arg_i, ref place_i, mode_i) = call_borrows[i];
                let (ref arg_j, ref place_j, mode_j) = call_borrows[j];
                if (mode_i == BorrowMode::Mut || mode_j == BorrowMode::Mut)
                    && place_i.overlaps(place_j)
                {
                    return Err(GraphemeError::type_error(format!(
                        "error[aliasing_mut]: call to '{name}' aliases '{}' (argument '{arg_i}') and '{}' (argument '{arg_j}') with overlapping mutable access",
                        place_i.display(),
                        place_j.display()
                    )));
                }
            }
        }

        Ok(return_edges)
    }
}

// ── Helpers ───────────────────────────────────────────────────

fn param_is_borrowed(type_ref: &TypeRef, ref_structs: &HashSet<&str>) -> bool {
    match type_ref {
        TypeRef::Ref(_) => true,
        TypeRef::Named(n) => ref_structs.contains(n.as_str()),
        TypeRef::Optional(inner) => param_is_borrowed(inner, ref_structs),
        TypeRef::Tuple(elems) => elems.iter().any(|e| param_is_borrowed(e, ref_structs)),
        _ => false,
    }
}

pub(crate) fn extract_place(expr: &SExpr) -> Option<Place> {
    match expr {
        SExpr::Name(name) => Some(Place::root(name.clone())),
        SExpr::Field { base, field } => {
            let mut p = extract_place(base)?;
            p.fields.push(field.clone());
            Some(p)
        }
        _ => None,
    }
}

fn check_loop_backedge_moves(
    pre_states: &BTreeMap<String, BindingState>,
    flow: &FlowState,
    kind: &str,
) -> Result<(), GraphemeError> {
    for (name, pre_state) in pre_states {
        if *pre_state == BindingState::Owned
            && let Some(&post_state) = flow.states.get(name)
            && post_state != BindingState::Owned
        {
            return Err(GraphemeError::type_error(format!(
                "error[move_in_loop]: binding '{name}' is moved inside a '{kind}' loop body without definite re-initialization"
            )));
        }
    }
    Ok(())
}

fn pattern_bindings(pat: &MatchPattern) -> Vec<String> {
    match pat {
        MatchPattern::Wildcard
        | MatchPattern::None
        | MatchPattern::Literal(_)
        | MatchPattern::Or(_)
        | MatchPattern::VariantUnit { .. } => Vec::new(),
        MatchPattern::Type { binding, .. } => {
            if binding == "_" {
                Vec::new()
            } else {
                vec![binding.clone()]
            }
        }
        MatchPattern::VariantTuple { bindings, .. } => bindings
            .iter()
            .filter(|b| b.as_str() != "_")
            .cloned()
            .collect(),
        MatchPattern::VariantRecord { fields, .. } => fields
            .iter()
            .filter(|(_, b)| b.as_str() != "_")
            .map(|(_, b)| b.clone())
            .collect(),
    }
}

fn stmts_diverge(stmts: &[Stmt]) -> bool {
    for stmt in stmts {
        match stmt {
            Stmt::Return { .. }
            | Stmt::Fail { .. }
            | Stmt::Break { .. }
            | Stmt::Continue { .. } => return true,
            Stmt::If {
                then_body,
                else_body: Some(else_body),
                ..
            } if stmts_diverge(then_body) && stmts_diverge(else_body) => return true,
            _ => {}
        }
    }
    false
}

fn collect_stmt_refs(stmt: &Stmt, out: &mut HashSet<String>) {
    match stmt {
        Stmt::Let { expr, .. } | Stmt::LetTuple { expr, .. } | Stmt::Expr { expr, .. } => {
            collect_expr_refs(expr, out);
        }
        Stmt::Assign { target, expr, .. } => {
            out.insert(target.clone());
            collect_expr_refs(expr, out);
        }
        Stmt::While {
            cond, max, body, ..
        } => {
            if let Some(m) = max {
                collect_expr_refs(m, out);
            }
            collect_expr_refs(cond, out);
            for s in body {
                collect_stmt_refs(s, out);
            }
        }
        Stmt::Loop { max, body, .. } => {
            if let Some(m) = max {
                collect_expr_refs(m, out);
            }
            for s in body {
                collect_stmt_refs(s, out);
            }
        }
        Stmt::For { iterable, body, .. } => {
            match iterable {
                ForIterable::Collection(e) => collect_expr_refs(e, out),
                ForIterable::Range { start, end, .. } => {
                    collect_expr_refs(start, out);
                    collect_expr_refs(end, out);
                }
            }
            for s in body {
                collect_stmt_refs(s, out);
            }
        }
        Stmt::Break { .. } | Stmt::Continue { .. } => {}
        Stmt::Fail { fields, .. } => {
            for (_, e) in fields {
                collect_expr_refs(e, out);
            }
        }
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => {
            match cond {
                Cond::Expr(e) | Cond::Is { expr: e, .. } | Cond::IsNone { expr: e } => {
                    collect_expr_refs(e, out);
                }
            }
            for s in then_body {
                collect_stmt_refs(s, out);
            }
            if let Some(eb) = else_body {
                for s in eb {
                    collect_stmt_refs(s, out);
                }
            }
        }
        Stmt::Match {
            scrutinee, arms, ..
        } => {
            collect_expr_refs(scrutinee, out);
            for arm in arms {
                if let Some(e) = &arm.expr {
                    collect_expr_refs(e, out);
                }
                if let Some(b) = &arm.block {
                    for s in b {
                        collect_stmt_refs(s, out);
                    }
                }
            }
        }
        Stmt::Return { expr, .. } => {
            if let Some(e) = expr {
                collect_expr_refs(e, out);
            }
        }
        Stmt::Assert { cond, .. } => collect_expr_refs(cond, out),
    }
}

fn collect_expr_refs(expr: &SExpr, out: &mut HashSet<String>) {
    match expr {
        SExpr::Value(_) | SExpr::VariantUnit { .. } => {}
        SExpr::Name(name) => {
            out.insert(name.clone());
        }
        SExpr::Field { base, .. }
        | SExpr::TupleIndex { tuple: base, .. }
        | SExpr::Question(base)
        | SExpr::Unary(_, base)
        | SExpr::Cast { expr: base, .. }
        | SExpr::Move(base)
        | SExpr::Ref(base)
        | SExpr::MutArg(base) => collect_expr_refs(base, out),
        SExpr::Call { args, .. } | SExpr::Struct { fields: args, .. } | SExpr::Object(args) => {
            for (_, e) in args {
                collect_expr_refs(e, out);
            }
        }
        SExpr::VariantTuple { args, .. }
        | SExpr::Tuple(args)
        | SExpr::List(args)
        | SExpr::Set { items: args, .. } => {
            for e in args {
                collect_expr_refs(e, out);
            }
        }
        SExpr::Map { entries, .. } => {
            for (k, v) in entries {
                collect_expr_refs(k, out);
                collect_expr_refs(v, out);
            }
        }
        SExpr::MethodCall { receiver, args, .. } => {
            collect_expr_refs(receiver, out);
            for (_, e) in args {
                collect_expr_refs(e, out);
            }
        }
        SExpr::Binary(_, l, r) => {
            collect_expr_refs(l, out);
            collect_expr_refs(r, out);
        }
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_expr_refs(cond, out);
            collect_expr_refs(then_expr, out);
            collect_expr_refs(else_expr, out);
        }
        SExpr::Match { scrutinee, arms } => {
            collect_expr_refs(scrutinee, out);
            for arm in arms {
                if let Some(e) = &arm.expr {
                    collect_expr_refs(e, out);
                }
                if let Some(b) = &arm.block {
                    for s in b {
                        collect_stmt_refs(s, out);
                    }
                }
            }
        }
        SExpr::Pipe { left, right } => {
            collect_expr_refs(left, out);
            collect_expr_refs(right, out);
        }
    }
}
