//! Infers the lifecycle states each store mutation or task can run from.
//!
//! A `transition` commits only along an edge of the field's `state_machine`,
//! so a function that moves `status` to `shipped` can only succeed from a state
//! with an edge into `shipped`. For each lifecycle field this pass records, in
//! [`MirFunction::from_states`], the states from which some path through the
//! function makes only legal transitions. The runtime refuses an invoke from
//! any other state before it runs, so a task makes no capability call first.
//!
//! The result over-approximates: a state is kept unless every path from it
//! fails. `match` and `if` on the field itself narrow it. A transition target
//! that is not a literal state, a branch on anything else, and recursion keep
//! every path. An `@loop(each:)` may run zero times, and again up to `max`
//! (or until the field stops changing, when `max` is omitted). Each of those
//! exits is a path. A loop without `each` enters its body.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};

use grapheme_artifact::mir::MirCompareOp;
use grapheme_artifact::{
    MirFunction, MirFunctionKind, MirInst, MirLifecycle, MirMatchCase, MirMatchTarget, MirProgram,
};
use serde_json::Value as JsonValue;

use crate::hir::HirEnumDef;

const RETURN: &str = "$return";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum State {
    Known(String),
    Unknown,
}

/// Fills [`MirFunction::from_states`] for every store-bound mutation and task.
pub(crate) fn infer_from_states(program: &mut MirProgram, enums: &[HirEnumDef]) {
    let index: HashMap<&str, usize> = program
        .functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect();
    let mut found = Vec::new();
    for (i, function) in program.functions.iter().enumerate() {
        if !matches!(
            function.kind,
            MirFunctionKind::Mutation | MirFunctionKind::Task
        ) {
            continue;
        }
        let Some(store) = function
            .store
            .as_ref()
            .and_then(|name| program.stores.iter().find(|s| &s.name == name))
        else {
            continue;
        };
        for field in &store.fields {
            let Some(lifecycle) = &field.lifecycle else {
                continue;
            };
            let members = members(&field.type_name, lifecycle, enums);
            let walk = Walk {
                functions: &program.functions,
                index: &index,
                field: &field.name,
                lifecycle,
                memo: RefCell::default(),
                active: RefCell::default(),
            };
            let legal: Vec<String> = members
                .iter()
                .filter(|s| {
                    !walk
                        .run(&function.name, State::Known((*s).clone()))
                        .is_empty()
                })
                .cloned()
                .collect();
            if legal.len() < members.len() {
                found.push((i, field.name.clone(), legal));
            }
        }
    }
    for (i, field, legal) in found {
        program.functions[i].from_states.insert(field, legal);
    }
}

/// The enum's members in declaration order, or the machine's states without one.
fn members(type_name: &str, lifecycle: &MirLifecycle, enums: &[HirEnumDef]) -> Vec<String> {
    if let Some(def) = enums.iter().find(|e| e.name == type_name) {
        return def.members.clone();
    }
    let mut seen = Vec::new();
    for state in lifecycle
        .transitions
        .iter()
        .flat_map(|(from, to)| [from, to])
        .chain(&lifecycle.terminals)
    {
        if !seen.contains(state) {
            seen.push(state.clone());
        }
    }
    seen
}

struct Walk<'a> {
    functions: &'a [MirFunction],
    index: &'a HashMap<&'a str, usize>,
    field: &'a str,
    lifecycle: &'a MirLifecycle,
    memo: RefCell<HashMap<(String, State), BTreeSet<State>>>,
    active: RefCell<HashSet<(String, State)>>,
}

impl Walk<'_> {
    /// The field's possible states after a successful run of `name` from `start`.
    /// Empty when every path fails.
    fn run(&self, name: &str, start: State) -> BTreeSet<State> {
        let key = (name.to_string(), start.clone());
        if let Some(done) = self.memo.borrow().get(&key) {
            return done.clone();
        }
        let Some(&idx) = self.index.get(name) else {
            return BTreeSet::from([State::Unknown]);
        };
        if !self.active.borrow_mut().insert(key.clone()) {
            return BTreeSet::from([State::Unknown]);
        }
        let live = match self.each_limit(idx) {
            Some(limit) => self.repeat_each(name, start, limit),
            None => self.walk_body(name, start),
        };
        self.active.borrow_mut().remove(&key);
        self.memo.borrow_mut().insert(key, live.clone());
        live
    }

    /// How many times an `each` loop may run. `None` when `name` is not one.
    ///
    /// A missing `max` is unbounded: the collection length is data, so every
    /// successful iteration count is a possible exit. The transfer depends
    /// only on the lifecycle state, so the reachable set is finite.
    fn each_limit(&self, idx: usize) -> Option<u32> {
        let cfg = self.functions[idx].loop_config.as_ref()?;
        cfg.each.as_ref().map(|_| cfg.max.unwrap_or(u32::MAX))
    }

    /// Exits of an `each` loop. Zero iterations leave `start` unchanged. Each
    /// longer count, through `max`, is also an exit when that iteration
    /// succeeds. A count that fails does not remove the shorter ones: the
    /// collection can be that short.
    fn repeat_each(&self, name: &str, start: State, max: u32) -> BTreeSet<State> {
        let mut exits = BTreeSet::from([start.clone()]);
        let mut frontier = BTreeSet::from([start]);
        let mut expanded = BTreeSet::new();
        for _ in 0..max {
            let mut next = BTreeSet::new();
            let mut stepped = false;
            for state in std::mem::take(&mut frontier) {
                if !expanded.insert(state.clone()) {
                    continue;
                }
                stepped = true;
                let produced = self.walk_body(name, state);
                exits.extend(produced.iter().cloned());
                next.extend(produced);
            }
            if !stepped {
                break;
            }
            frontier = next;
        }
        exits
    }

    /// One pass through the body, with no loop repetition.
    fn walk_body(&self, name: &str, start: State) -> BTreeSet<State> {
        let Some(&idx) = self.index.get(name) else {
            return BTreeSet::from([State::Unknown]);
        };
        let mut live = BTreeSet::from([start]);
        let mut returned = BTreeSet::new();
        for inst in self.functions[idx]
            .blocks
            .iter()
            .flat_map(|b| &b.instructions)
        {
            let mut next = BTreeSet::new();
            for state in live {
                let mut targets = Vec::new();
                match inst {
                    MirInst::Call {
                        module, op, args, ..
                    } => match module.as_deref() {
                        Some(m) if m.eq_ignore_ascii_case("call") => {
                            targets.push((op.clone(), state));
                        }
                        Some("core") if op == "set_fields" => next.extend(self.write(state, args)),
                        _ => {
                            next.insert(state);
                        }
                    },
                    MirInst::BranchCall {
                        field,
                        cmp,
                        value,
                        then_target,
                        else_target,
                        ..
                    } => {
                        let (then_state, else_state) = self.branch(field, cmp, value, state);
                        if let Some(s) = then_state {
                            targets.push((then_target.clone(), s));
                        }
                        if let Some(s) = else_state {
                            match else_target {
                                Some(t) => targets.push((t.clone(), s)),
                                None => {
                                    next.insert(s);
                                }
                            }
                        }
                    }
                    MirInst::MatchCall {
                        field,
                        cases,
                        default_target,
                        ..
                    } => self.matched(field, cases, default_target, state, &mut targets),
                    MirInst::UsingEnter { .. }
                    | MirInst::UsingExit { .. }
                    | MirInst::SlotInit { .. }
                    | MirInst::Copy { .. }
                    | MirInst::Move { .. }
                    | MirInst::Borrow { .. }
                    | MirInst::AggregateBorrow { .. }
                    | MirInst::ReleaseBorrow { .. }
                    | MirInst::Drop { .. }
                    | MirInst::DataQuery { .. }
                    | MirInst::DataMutation { .. } => {
                        next.insert(state);
                    }
                }
                for (target, state) in targets {
                    if target == RETURN {
                        returned.insert(state);
                    } else {
                        next.extend(self.run(&target, state));
                    }
                }
            }
            live = next;
            if live.is_empty() {
                break;
            }
        }
        live.extend(returned);
        live
    }

    /// A `set_fields` write, checked the way the runtime checks a commit.
    fn write(&self, state: State, args: &JsonValue) -> Option<State> {
        let Some(fields) = args.get("fields").and_then(JsonValue::as_object) else {
            return Some(State::Unknown);
        };
        let Some(target) = fields.get(self.field) else {
            return Some(state);
        };
        let edges = &self.lifecycle.transitions;
        match (state, literal(target)) {
            (State::Known(from), _) if self.lifecycle.terminals.contains(&from) => None,
            (State::Known(from), Some(to)) => edges
                .iter()
                .any(|(f, t)| *f == from && *t == to)
                .then_some(State::Known(to)),
            (State::Known(from), None) => edges
                .iter()
                .any(|(f, _)| *f == from)
                .then_some(State::Unknown),
            (State::Unknown, Some(to)) => edges
                .iter()
                .any(|(_, t)| *t == to)
                .then_some(State::Known(to)),
            (State::Unknown, None) => (!edges.is_empty()).then_some(State::Unknown),
        }
    }

    fn on_field(&self, path: &str) -> bool {
        let path = path.strip_prefix('$').unwrap_or(path);
        path.strip_prefix("state.") == Some(self.field)
    }

    /// The field's state entering the `then` and `else` targets, if reachable.
    fn branch(
        &self,
        field: &str,
        cmp: &MirCompareOp,
        value: &JsonValue,
        state: State,
    ) -> (Option<State>, Option<State>) {
        let expected = literal(value).filter(|_| *cmp == MirCompareOp::Eq);
        match (expected, state) {
            (Some(expected), State::Known(s)) if self.on_field(field) => {
                if s == expected {
                    (Some(State::Known(s)), None)
                } else {
                    (None, Some(State::Known(s)))
                }
            }
            (Some(expected), State::Unknown) if self.on_field(field) => {
                (Some(State::Known(expected)), Some(State::Unknown))
            }
            (_, state) => (Some(state.clone()), Some(state)),
        }
    }

    fn matched(
        &self,
        field: &str,
        cases: &[MirMatchCase],
        default: &MirMatchTarget,
        state: State,
        out: &mut Vec<(String, State)>,
    ) {
        let precise = self.on_field(field) && cases.iter().all(|c| literal(&c.eq).is_some());
        match state {
            State::Known(s) if precise => {
                let target = cases
                    .iter()
                    .find(|c| literal(&c.eq).as_deref() == Some(s.as_str()))
                    .map_or(default, |c| &c.then_target);
                self.target(target, State::Known(s), out);
            }
            State::Unknown if precise => {
                for case in cases {
                    let s = literal(&case.eq).map_or(State::Unknown, State::Known);
                    self.target(&case.then_target, s, out);
                }
                self.target(default, State::Unknown, out);
            }
            state => {
                for case in cases {
                    self.target(&case.then_target, state.clone(), out);
                }
                self.target(default, state, out);
            }
        }
    }

    fn target(&self, target: &MirMatchTarget, state: State, out: &mut Vec<(String, State)>) {
        match target {
            MirMatchTarget::Target(name) => out.push((name.clone(), state)),
            MirMatchTarget::Nested {
                field,
                cases,
                default_target,
            } => self.matched(field, cases, default_target, state, out),
        }
    }
}

/// A state written as a plain literal: not a template, variable or expression.
fn literal(value: &JsonValue) -> Option<String> {
    let s = match value {
        JsonValue::String(s) => s.as_str(),
        JsonValue::Object(o) if o.len() == 1 => o.get("$symbol")?.as_str()?,
        _ => return None,
    };
    (!s.contains('{') && !s.starts_with('$')).then(|| s.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    const ORDER: &str = r#"
enum Status { draft, paid, shipped, cancelled }
state_machine OrderFlow on Status {
  transition draft -> paid
  transition paid -> shipped
  transition draft -> cancelled
  transition paid -> cancelled
  terminal shipped
  terminal cancelled
}
state Order { status: Status = draft, note: String = "" }
mutation Ship on Order { transition $status -> shipped }
mutation Cancel on Order { transition $status -> cancelled |> apply { note: "x" } }
mutation Note on Order { apply { note: "y" } }
mutation Advance on Order {
  match $status {
    case draft => transition $status -> paid
    case paid => transition $status -> shipped
    default => return
  }
}
mutation Force on Order {
  match $status {
    case draft => transition $status -> paid
    default => transition $status -> cancelled
  }
}
mutation Step on Order {
  if $status == draft then transition $status -> paid else transition $status -> shipped
}
mutation Twice on Order { transition $status -> paid |> transition $status -> shipped }
"#;

    fn from_states() -> BTreeMap<String, BTreeMap<String, Vec<String>>> {
        crate::compile(ORDER)
            .expect("compiles")
            .mir
            .functions
            .into_iter()
            .map(|f| (f.name, f.from_states))
            .collect()
    }

    fn states(list: &[&str]) -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([(
            "status".to_string(),
            list.iter().map(|s| s.to_string()).collect(),
        )])
    }

    #[test]
    fn a_transition_runs_only_from_states_with_an_edge_into_its_target() {
        let all = from_states();
        assert_eq!(all["Ship"], states(&["paid"]));
        assert_eq!(all["Cancel"], states(&["draft", "paid"]));
        assert_eq!(all["Twice"], states(&["draft"]));
    }

    #[test]
    fn an_op_with_no_transition_or_a_way_out_is_unconstrained() {
        let all = from_states();
        assert!(all["Note"].is_empty());
        assert!(all["Advance"].is_empty(), "default => return succeeds");
    }

    #[test]
    fn match_and_if_on_the_field_narrow_the_state() {
        let all = from_states();
        assert_eq!(all["Force"], states(&["draft", "paid"]));
        assert_eq!(all["Step"], states(&["draft", "paid"]));
        assert!(
            all["__inline_target_0"].is_empty(),
            "fragments are not invoked"
        );
    }

    fn states_of(source: &str) -> BTreeMap<String, BTreeMap<String, Vec<String>>> {
        crate::compile(source)
            .expect("compiles")
            .mir
            .functions
            .into_iter()
            .map(|f| (f.name, f.from_states))
            .collect()
    }

    const EACH: &str = r#"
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
iterator Mark on S @loop(each: "$state.pending") {
  transition $mode -> busy
}
iterator Once on S @loop(max: 1) {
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
task AfterOnce on S {
  call Once
  apply { finished: true }
}
"#;

    #[test]
    fn an_each_loop_keeps_the_entry_state_when_it_can_run_zero_times() {
        let all = states_of(EACH);
        assert!(
            all["Finish"].is_empty(),
            "empty pending skips Mark, so Finish commits from idle and busy: {:?}",
            all["Finish"]
        );
        assert_eq!(
            all["OnlyForward"],
            mode(&["idle"]),
            "skipping Mark still leaves the following transition, which busy cannot make"
        );
    }

    #[test]
    fn a_loop_without_each_still_enters_its_body() {
        let all = states_of(EACH);
        assert_eq!(
            all["AfterOnce"],
            mode(&["idle"]),
            "@loop(max:) runs the body, so busy is not a zero-iteration exit"
        );
    }

    const PHASES: &str = r#"
enum Phase { a, b, c, done }
state_machine Flow on Phase {
  transition a -> b
  transition b -> c
  transition c -> done
  terminal done
}
state S {
  phase: Phase = a
  items: [String] = []
}
iterator Step on S @loop(each: "$state.items") {
  match $phase {
    case a => transition $phase -> b
    case b => transition $phase -> c
    case c => transition $phase -> done
    default => return
  }
}
iterator One on S @loop(each: "$state.items", max: 1) {
  match $phase {
    case a => transition $phase -> b
    case b => transition $phase -> c
    case c => transition $phase -> done
    default => return
  }
}
task ReachDone on S {
  call Step
  transition $phase -> done
}
task ReachDoneOnce on S {
  call One
  transition $phase -> done
}
"#;

    fn mode(list: &[&str]) -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([(
            "mode".to_string(),
            list.iter().map(|s| s.to_string()).collect(),
        )])
    }

    fn phase(list: &[&str]) -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([(
            "phase".to_string(),
            list.iter().map(|s| s.to_string()).collect(),
        )])
    }

    #[test]
    fn an_each_loop_includes_states_reached_on_later_iterations() {
        let all = states_of(PHASES);
        assert_eq!(
            all["ReachDone"],
            phase(&["a", "b", "c"]),
            "two items take a to c, where the following transition is legal"
        );
    }

    #[test]
    fn an_each_loop_stops_at_max() {
        let all = states_of(PHASES);
        assert_eq!(
            all["ReachDoneOnce"],
            phase(&["b", "c"]),
            "max: 1 cannot walk a to c, and zero iterations leave a short of done"
        );
    }
}
