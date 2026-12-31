//! Statement-body interpreter for the artifact VM.
//!
//! Ownership CFG MIR records slots and terminators, but it does not carry the
//! evaluated `return` value. Pipeline callers therefore used to observe the last
//! capability result. This module executes the serialized statement body stored
//! on [`MirFunction::body`] and publishes explicit returns to `$current`.

use std::collections::HashMap;

use grapheme_artifact::{ExecutionResult, MirFunction};
use serde_json::{Map, Value as JsonValue};

use crate::error::RuntimeError as GraphemeError;
use crate::host::CapabilityHost;
use crate::module_registry::ModuleRegistry;
use crate::runtime::{RuntimeEngine, fail_execution};
use crate::state::{AgentState, StepContext};
use grapheme_artifact::{Capability, ExecutionOutcome};

const MAX_LOOP_ITERS: usize = 1_000_000;

#[derive(Debug)]
enum Flow {
    Next,
    Return(JsonValue),
    Break,
    Continue,
    Fail {
        error_type: Option<String>,
        message: String,
    },
    Abort(ExecutionResult),
}

struct Interp<'a> {
    engine: &'a RuntimeEngine,
    functions: &'a [MirFunction],
    function_index: &'a HashMap<String, usize>,
    module_registry: &'a ModuleRegistry,
    host: &'a mut dyn CapabilityHost,
    state: &'a mut AgentState,
    step_index: &'a mut usize,
    remaining_steps: &'a mut Option<usize>,
    call_depth: usize,
    max_call_depth: usize,
    function_name: String,
    iteration_index: Option<usize>,
    intent_goal: Option<String>,
    intent_risk: Option<String>,
}

impl RuntimeEngine {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_statement_body(
        &self,
        functions: &[MirFunction],
        function_index: &HashMap<String, usize>,
        module_registry: &ModuleRegistry,
        function_idx: usize,
        host: &mut dyn CapabilityHost,
        state: &mut AgentState,
        step_index: &mut usize,
        remaining_steps: &mut Option<usize>,
        call_depth: usize,
        max_call_depth: usize,
        locals: &mut Map<String, JsonValue>,
        iteration_index: Option<usize>,
    ) -> Result<Option<ExecutionResult>, GraphemeError> {
        let function = &functions[function_idx];
        self.charge_fuel(function.span)?;
        let body = function
            .body
            .clone()
            .unwrap_or(JsonValue::Array(Vec::new()));
        let mut interp = Interp {
            engine: self,
            functions,
            function_index,
            module_registry,
            host,
            state,
            step_index,
            remaining_steps,
            call_depth,
            max_call_depth,
            function_name: function.name.clone(),
            iteration_index,
            intent_goal: function
                .intent_config
                .as_ref()
                .and_then(|cfg| cfg.goal.clone()),
            intent_risk: function
                .intent_config
                .as_ref()
                .and_then(|cfg| cfg.risk.clone()),
        };

        match interp.eval_block(&body, locals)? {
            Flow::Next | Flow::Break | Flow::Continue => {
                interp.state.current = JsonValue::Null;
                Ok(None)
            }
            Flow::Return(value) => {
                interp.state.current = value;
                Ok(None)
            }
            Flow::Fail {
                error_type,
                message,
            } => {
                let label = error_type.unwrap_or_else(|| "EXECUTION_ERROR".to_string());
                Ok(Some(fail_execution(
                    interp.state,
                    *interp.step_index,
                    &Capability::from_module_op("runtime", "statement"),
                    &label,
                    message,
                    ExecutionOutcome::FatalFailure,
                    interp.context(),
                )))
            }
            Flow::Abort(result) => Ok(Some(result)),
        }
    }
}

impl Interp<'_> {
    fn context(&self) -> StepContext {
        StepContext {
            function_name: Some(self.function_name.clone()),
            call_depth: self.call_depth,
            iteration_index: self.iteration_index,
            call_target: None,
            intent_goal: self.intent_goal.clone(),
            intent_risk: self.intent_risk.clone(),
        }
    }

    fn eval_block(
        &mut self,
        body: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Flow, GraphemeError> {
        let Some(stmts) = body.as_array() else {
            return Ok(Flow::Fail {
                error_type: None,
                message: "statement body is not an array".to_string(),
            });
        };
        for stmt in stmts {
            match self.eval_stmt(stmt, locals)? {
                Flow::Next => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Next)
    }

    fn eval_stmt(
        &mut self,
        stmt: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Flow, GraphemeError> {
        let Some((kind, payload)) = tagged(stmt) else {
            return Ok(Flow::Fail {
                error_type: None,
                message: format!("invalid statement: {stmt}"),
            });
        };
        match kind {
            "Let" => {
                let name = payload
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let expr = payload.get("expr").unwrap_or(&JsonValue::Null);
                match self.eval_expr(expr, locals)? {
                    Ok(value) => {
                        locals.insert(name.to_string(), value);
                        Ok(Flow::Next)
                    }
                    Err(flow) => Ok(flow),
                }
            }
            "LetTuple" => {
                let names = payload
                    .get("names")
                    .and_then(JsonValue::as_array)
                    .cloned()
                    .unwrap_or_default();
                let expr = payload.get("expr").unwrap_or(&JsonValue::Null);
                match self.eval_expr(expr, locals)? {
                    Ok(JsonValue::Array(items)) => {
                        if items.len() != names.len() {
                            return Ok(Flow::Fail {
                                error_type: None,
                                message: format!(
                                    "tuple destructuring expected {} elements, found {}",
                                    names.len(),
                                    items.len()
                                ),
                            });
                        }
                        for (name, value) in names.iter().zip(items) {
                            if let Some(name) = name.as_str()
                                && name != "_"
                            {
                                locals.insert(name.to_string(), value);
                            }
                        }
                        Ok(Flow::Next)
                    }
                    Ok(other) => Ok(Flow::Fail {
                        error_type: None,
                        message: format!("cannot destructure non-tuple value {other}"),
                    }),
                    Err(flow) => Ok(flow),
                }
            }
            "Assign" => {
                let target = payload
                    .get("target")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let fields: Vec<String> = payload
                    .get("fields")
                    .and_then(JsonValue::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let expr = payload.get("expr").unwrap_or(&JsonValue::Null);
                match self.eval_expr(expr, locals)? {
                    Ok(value) => {
                        if let Err(message) = assign_place(locals, target, &fields, value) {
                            Ok(Flow::Fail {
                                error_type: None,
                                message,
                            })
                        } else {
                            Ok(Flow::Next)
                        }
                    }
                    Err(flow) => Ok(flow),
                }
            }
            "If" => self.eval_if(payload, locals),
            "Match" => self.eval_match(payload, locals),
            "While" => self.eval_while(payload, locals),
            "Loop" => self.eval_loop(payload, locals),
            "For" => self.eval_for(payload, locals),
            "Break" => Ok(Flow::Break),
            "Continue" => Ok(Flow::Continue),
            "Return" => {
                let expr = payload.get("expr").filter(|v| !v.is_null());
                if let Some(expr) = expr {
                    match self.eval_expr(expr, locals)? {
                        Ok(value) => Ok(Flow::Return(value)),
                        Err(flow) => Ok(flow),
                    }
                } else {
                    Ok(Flow::Return(JsonValue::Null))
                }
            }
            "Fail" => {
                let name = payload
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("Error")
                    .to_string();
                let mut message = name.clone();
                if let Some(fields) = payload.get("fields").and_then(JsonValue::as_array) {
                    for field in fields {
                        let Some(pair) = field.as_array() else {
                            continue;
                        };
                        let key = pair.first().and_then(JsonValue::as_str).unwrap_or_default();
                        let expr = pair.get(1).unwrap_or(&JsonValue::Null);
                        if key == "message"
                            && let Ok(JsonValue::String(text)) = self.eval_expr(expr, locals)?
                        {
                            message = text;
                        }
                    }
                }
                Ok(Flow::Fail {
                    error_type: Some(name),
                    message,
                })
            }
            "Assert" => {
                let cond = payload.get("cond").unwrap_or(&JsonValue::Null);
                match self.eval_expr(cond, locals)? {
                    Ok(JsonValue::Bool(true)) => Ok(Flow::Next),
                    Ok(other) => {
                        let message = payload
                            .get("message")
                            .and_then(JsonValue::as_str)
                            .map(|m| format!("assertion failed: {m}"))
                            .unwrap_or_else(|| format!("assertion failed (got {other})"));
                        Ok(Flow::Fail {
                            error_type: Some("AssertionError".to_string()),
                            message,
                        })
                    }
                    Err(flow) => Ok(flow),
                }
            }
            "Expr" => {
                let expr = payload.get("expr").unwrap_or(&JsonValue::Null);
                match self.eval_expr(expr, locals)? {
                    Ok(_) => Ok(Flow::Next),
                    Err(flow) => Ok(flow),
                }
            }
            other => Ok(Flow::Fail {
                error_type: None,
                message: format!("unsupported statement '{other}'"),
            }),
        }
    }

    fn eval_if(
        &mut self,
        payload: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Flow, GraphemeError> {
        let cond = payload.get("cond").unwrap_or(&JsonValue::Null);
        let then_body = payload.get("then_body").unwrap_or(&JsonValue::Null);
        let else_body = payload.get("else_body");
        let take_then = match tagged(cond) {
            Some(("Expr", expr)) => match self.eval_expr(expr, locals)? {
                Ok(value) => truthy(&value),
                Err(flow) => return Ok(flow),
            },
            Some(("IsNone", inner)) => {
                let expr = inner.get("expr").unwrap_or(inner);
                match self.eval_expr(expr, locals)? {
                    Ok(value) => value.is_null(),
                    Err(flow) => return Ok(flow),
                }
            }
            Some(("Is", inner)) => {
                let expr = inner.get("expr").unwrap_or(&JsonValue::Null);
                let ty_name = inner
                    .get("ty_name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let binding = inner
                    .get("binding")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("_");
                match self.eval_expr(expr, locals)? {
                    Ok(value) => {
                        let matched = value.get("__error_type").and_then(JsonValue::as_str)
                            == Some(ty_name)
                            || value.get("$variant").and_then(JsonValue::as_str) == Some(ty_name);
                        if matched && binding != "_" {
                            locals.insert(binding.to_string(), value);
                        }
                        matched
                    }
                    Err(flow) => return Ok(flow),
                }
            }
            _ => match self.eval_expr(cond, locals)? {
                Ok(value) => truthy(&value),
                Err(flow) => return Ok(flow),
            },
        };

        if take_then {
            self.eval_block(then_body, locals)
        } else if let Some(else_body) = else_body.filter(|v| !v.is_null()) {
            self.eval_block(else_body, locals)
        } else {
            Ok(Flow::Next)
        }
    }

    fn eval_match(
        &mut self,
        payload: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Flow, GraphemeError> {
        let scrutinee = payload.get("scrutinee").unwrap_or(&JsonValue::Null);
        let value = match self.eval_expr(scrutinee, locals)? {
            Ok(value) => value,
            Err(flow) => return Ok(flow),
        };
        let Some(arms) = payload.get("arms").and_then(JsonValue::as_array) else {
            return Ok(Flow::Next);
        };
        for arm in arms {
            let pattern = arm.get("pattern").unwrap_or(&JsonValue::Null);
            let mut arm_locals = locals.clone();
            if match_pattern(pattern, &value, &mut arm_locals) {
                let flow = if let Some(block) = arm.get("block").filter(|v| !v.is_null()) {
                    self.eval_block(block, &mut arm_locals)?
                } else if let Some(expr) = arm.get("expr").filter(|v| !v.is_null()) {
                    match self.eval_expr(expr, &mut arm_locals)? {
                        Ok(_) => Flow::Next,
                        Err(flow) => flow,
                    }
                } else {
                    Flow::Next
                };
                for (key, slot) in locals.iter_mut() {
                    if let Some(updated) = arm_locals.get(key) {
                        *slot = updated.clone();
                    }
                }
                return Ok(flow);
            }
        }
        Ok(Flow::Next)
    }

    fn eval_while(
        &mut self,
        payload: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Flow, GraphemeError> {
        let cond = payload.get("cond").unwrap_or(&JsonValue::Null);
        let body = payload.get("body").unwrap_or(&JsonValue::Null);
        let max_cap = match payload.get("max").filter(|v| !v.is_null()) {
            Some(max_expr) => match self.eval_expr(max_expr, locals)? {
                Ok(JsonValue::Number(n)) => n.as_u64().map(|v| v as usize),
                Ok(_) | Err(_) => None,
            },
            None => None,
        };
        let mut iters = 0usize;
        loop {
            if let Some(limit) = max_cap
                && iters >= limit
            {
                break;
            }
            match self.eval_expr(cond, locals)? {
                Ok(JsonValue::Bool(true)) => {}
                Ok(JsonValue::Bool(false)) => break,
                Ok(other) => {
                    return Ok(Flow::Fail {
                        error_type: None,
                        message: format!("while condition evaluated to non-Bool {other}"),
                    });
                }
                Err(flow) => return Ok(flow),
            }
            iters += 1;
            if max_cap.is_none() && iters > MAX_LOOP_ITERS {
                return Ok(Flow::Fail {
                    error_type: None,
                    message: format!("while loop exceeded iteration limit ({MAX_LOOP_ITERS})"),
                });
            }
            match self.eval_block(body, locals)? {
                Flow::Next | Flow::Continue => {}
                Flow::Break => break,
                other => return Ok(other),
            }
        }
        Ok(Flow::Next)
    }

    fn eval_loop(
        &mut self,
        payload: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Flow, GraphemeError> {
        let body = payload.get("body").unwrap_or(&JsonValue::Null);
        let max_cap = match payload.get("max").filter(|v| !v.is_null()) {
            Some(max_expr) => match self.eval_expr(max_expr, locals)? {
                Ok(JsonValue::Number(n)) => n.as_u64().map(|v| v as usize),
                _ => None,
            },
            None => None,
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
                return Ok(Flow::Fail {
                    error_type: None,
                    message: format!("loop exceeded iteration limit ({MAX_LOOP_ITERS})"),
                });
            }
            match self.eval_block(body, locals)? {
                Flow::Next | Flow::Continue => {}
                Flow::Break => break,
                other => return Ok(other),
            }
        }
        Ok(Flow::Next)
    }

    fn eval_for(
        &mut self,
        payload: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Flow, GraphemeError> {
        let binding = payload.get("binding").unwrap_or(&JsonValue::Null);
        let iterable = payload.get("iterable").unwrap_or(&JsonValue::Null);
        let body = payload.get("body").unwrap_or(&JsonValue::Null);
        let items = match tagged(iterable) {
            Some(("Range", range)) => {
                let start =
                    match self.eval_expr(range.get("start").unwrap_or(&JsonValue::Null), locals)? {
                        Ok(JsonValue::Number(n)) => n.as_i64().unwrap_or(0),
                        Ok(_) => 0,
                        Err(flow) => return Ok(flow),
                    };
                let end =
                    match self.eval_expr(range.get("end").unwrap_or(&JsonValue::Null), locals)? {
                        Ok(JsonValue::Number(n)) => n.as_i64().unwrap_or(0),
                        Ok(_) => 0,
                        Err(flow) => return Ok(flow),
                    };
                let inclusive = range
                    .get("inclusive")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                if inclusive {
                    (start..=end).map(JsonValue::from).collect::<Vec<_>>()
                } else {
                    (start..end).map(JsonValue::from).collect::<Vec<_>>()
                }
            }
            Some(("Collection", expr)) => match self.eval_expr(expr, locals)? {
                Ok(JsonValue::Array(items)) => items,
                Ok(JsonValue::Object(map)) => map
                    .into_iter()
                    .map(|(k, v)| JsonValue::Array(vec![JsonValue::String(k), v]))
                    .collect(),
                Ok(JsonValue::String(text)) => text
                    .chars()
                    .map(|ch| JsonValue::String(ch.to_string()))
                    .collect(),
                Ok(other) => {
                    return Ok(Flow::Fail {
                        error_type: None,
                        message: format!("cannot iterate over {other}"),
                    });
                }
                Err(flow) => return Ok(flow),
            },
            _ => Vec::new(),
        };

        for (idx, item) in items.into_iter().enumerate() {
            bind_for(binding, item, idx, locals);
            match self.eval_block(body, locals)? {
                Flow::Next | Flow::Continue => {}
                Flow::Break => break,
                other => return Ok(other),
            }
        }
        Ok(Flow::Next)
    }

    fn eval_expr(
        &mut self,
        expr: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Result<JsonValue, Flow>, GraphemeError> {
        let Some((kind, payload)) = tagged(expr) else {
            return Ok(Ok(expr.clone()));
        };
        match kind {
            "Value" => Ok(Ok(eval_value(payload, locals, self.state))),
            "Name" => {
                let name = payload.as_str().unwrap_or_default();
                if let Some(value) = locals.get(name) {
                    return Ok(Ok(value.clone()));
                }
                if name == "current" {
                    return Ok(Ok(self.state.current.clone()));
                }
                // Statement bodies parse `Enum::Unit` as a qualified name.
                // Imported modules mangle that to `__mN_mod__Enum::Unit`.
                if let Some((_, variant)) = name.rsplit_once("::") {
                    return Ok(Ok(variant_unit(variant)));
                }
                Ok(Ok(JsonValue::String(name.to_string())))
            }
            "Field" => {
                let base = payload.get("base").unwrap_or(&JsonValue::Null);
                let field = payload
                    .get("field")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                if let Some(("Name", name)) = tagged(base)
                    && let Some(enum_name) = name.as_str()
                    && !locals.contains_key(enum_name)
                {
                    return Ok(Ok(variant_unit(field)));
                }
                match self.eval_expr(base, locals)? {
                    Ok(value) => Ok(Ok(select_field(&value, field))),
                    Err(flow) => Ok(Err(flow)),
                }
            }
            "Call" => self.eval_call(payload, locals),
            "MethodCall" => self.eval_method_call(payload, locals),
            "Struct" => {
                let name = payload
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let mut map = Map::new();
                if let Some((_, variant)) = name.split_once("::") {
                    map.insert(
                        "$variant".to_string(),
                        JsonValue::String(variant.to_string()),
                    );
                }
                if let Some(fields) = payload.get("fields").and_then(JsonValue::as_array) {
                    for field in fields {
                        let Some(pair) = field.as_array() else {
                            continue;
                        };
                        let key = pair.first().and_then(JsonValue::as_str).unwrap_or_default();
                        let value_expr = pair.get(1).unwrap_or(&JsonValue::Null);
                        match self.eval_expr(value_expr, locals)? {
                            Ok(value) => {
                                map.insert(key.to_string(), value);
                            }
                            Err(flow) => return Ok(Err(flow)),
                        }
                    }
                }
                Ok(Ok(JsonValue::Object(map)))
            }
            "Object" => {
                let mut map = Map::new();
                if let Some(fields) = payload.as_array() {
                    for field in fields {
                        let Some(pair) = field.as_array() else {
                            continue;
                        };
                        let key = pair.first().and_then(JsonValue::as_str).unwrap_or_default();
                        match self.eval_expr(pair.get(1).unwrap_or(&JsonValue::Null), locals)? {
                            Ok(value) => {
                                map.insert(key.to_string(), value);
                            }
                            Err(flow) => return Ok(Err(flow)),
                        }
                    }
                }
                Ok(Ok(JsonValue::Object(map)))
            }
            "List" | "Tuple" => {
                let mut items = Vec::new();
                if let Some(exprs) = payload.as_array() {
                    for item in exprs {
                        match self.eval_expr(item, locals)? {
                            Ok(value) => items.push(value),
                            Err(flow) => return Ok(Err(flow)),
                        }
                    }
                }
                Ok(Ok(JsonValue::Array(items)))
            }
            "TupleIndex" => {
                let tuple = payload.get("tuple").unwrap_or(&JsonValue::Null);
                let index = payload
                    .get("index")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(0) as usize;
                match self.eval_expr(tuple, locals)? {
                    Ok(JsonValue::Array(items)) => {
                        Ok(Ok(items.get(index).cloned().unwrap_or(JsonValue::Null)))
                    }
                    Ok(other) => Ok(Err(Flow::Fail {
                        error_type: None,
                        message: format!("tuple index '.{index}' requires a tuple, found {other}"),
                    })),
                    Err(flow) => Ok(Err(flow)),
                }
            }
            "VariantUnit" => {
                let variant = payload
                    .get("variant")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                Ok(Ok(variant_unit(variant)))
            }
            "VariantTuple" => {
                let variant = payload
                    .get("variant")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let mut values = Vec::new();
                if let Some(args) = payload.get("args").and_then(JsonValue::as_array) {
                    for arg in args {
                        match self.eval_expr(arg, locals)? {
                            Ok(value) => values.push(value),
                            Err(flow) => return Ok(Err(flow)),
                        }
                    }
                }
                Ok(Ok(
                    serde_json::json!({ "$variant": variant, "$values": values }),
                ))
            }
            "Map" => {
                let mut pairs = Vec::new();
                if let Some(entries) = payload.get("entries").and_then(JsonValue::as_array) {
                    for entry in entries {
                        let Some(pair) = entry.as_array() else {
                            continue;
                        };
                        let key = match self
                            .eval_expr(pair.first().unwrap_or(&JsonValue::Null), locals)?
                        {
                            Ok(value) => value,
                            Err(flow) => return Ok(Err(flow)),
                        };
                        let value = match self
                            .eval_expr(pair.get(1).unwrap_or(&JsonValue::Null), locals)?
                        {
                            Ok(value) => value,
                            Err(flow) => return Ok(Err(flow)),
                        };
                        pairs.push((key, value));
                    }
                }
                let args: Vec<JsonValue> = pairs.into_iter().flat_map(|(k, v)| [k, v]).collect();
                Ok(Ok(grapheme_artifact::expr::evaluate(
                    "map.from",
                    &args,
                    |v| v.clone(),
                )))
            }
            "Set" => {
                let mut args = Vec::new();
                if let Some(items) = payload.get("items").and_then(JsonValue::as_array) {
                    for item in items {
                        match self.eval_expr(item, locals)? {
                            Ok(value) => args.push(value),
                            Err(flow) => return Ok(Err(flow)),
                        }
                    }
                }
                Ok(Ok(grapheme_artifact::expr::evaluate(
                    "set.from",
                    &args,
                    |v| v.clone(),
                )))
            }
            "Unary" => {
                let op = unary_op(payload);
                let inner = unary_operand(payload);
                match self.eval_expr(inner, locals)? {
                    Ok(value) => {
                        let result = if op == "~" {
                            bitwise_not(&value)
                        } else {
                            grapheme_artifact::expr::evaluate(op, &[value], |v| v.clone())
                        };
                        if let Some(message) = expr_error_message(&result) {
                            return Ok(Err(Flow::Fail {
                                error_type: None,
                                message,
                            }));
                        }
                        Ok(Ok(result))
                    }
                    Err(flow) => Ok(Err(flow)),
                }
            }
            "Binary" => {
                let (op, left, right) = binary_parts(payload);
                let lv = match self.eval_expr(left, locals)? {
                    Ok(value) => value,
                    Err(flow) => return Ok(Err(flow)),
                };
                if op == "&&" && !truthy(&lv) {
                    return Ok(Ok(JsonValue::Bool(false)));
                }
                if op == "||" && truthy(&lv) {
                    return Ok(Ok(JsonValue::Bool(true)));
                }
                if op == "??" && !lv.is_null() {
                    return Ok(Ok(lv));
                }
                let rv = match self.eval_expr(right, locals)? {
                    Ok(value) => value,
                    Err(flow) => return Ok(Err(flow)),
                };
                let value = eval_stmt_binary(op, &lv, &rv);
                if let Some(message) = expr_error_message(&value) {
                    return Ok(Err(Flow::Fail {
                        error_type: None,
                        message,
                    }));
                }
                Ok(Ok(value))
            }
            "If" => {
                let cond = payload.get("cond").unwrap_or(&JsonValue::Null);
                let take_then = match self.eval_expr(cond, locals)? {
                    Ok(value) => truthy(&value),
                    Err(flow) => return Ok(Err(flow)),
                };
                let branch = if take_then {
                    payload.get("then_expr")
                } else {
                    payload.get("else_expr")
                };
                self.eval_expr(branch.unwrap_or(&JsonValue::Null), locals)
            }
            "Match" => {
                let scrutinee = payload.get("scrutinee").unwrap_or(&JsonValue::Null);
                let value = match self.eval_expr(scrutinee, locals)? {
                    Ok(value) => value,
                    Err(flow) => return Ok(Err(flow)),
                };
                if let Some(arms) = payload.get("arms").and_then(JsonValue::as_array) {
                    for arm in arms {
                        let pattern = arm.get("pattern").unwrap_or(&JsonValue::Null);
                        let mut arm_locals = locals.clone();
                        if match_pattern(pattern, &value, &mut arm_locals) {
                            if let Some(expr) = arm.get("expr").filter(|v| !v.is_null()) {
                                return self.eval_expr(expr, &mut arm_locals);
                            }
                            if let Some(block) = arm.get("block").filter(|v| !v.is_null()) {
                                return match self.eval_block(block, &mut arm_locals)? {
                                    Flow::Return(value) => Ok(Ok(value)),
                                    Flow::Next => Ok(Ok(JsonValue::Null)),
                                    other => Ok(Err(other)),
                                };
                            }
                            return Ok(Ok(JsonValue::Null));
                        }
                    }
                }
                Ok(Ok(JsonValue::Null))
            }
            "Question" | "Move" | "Ref" | "MutArg" => self.eval_expr(payload, locals),
            "Cast" => {
                let inner = payload.get("expr").unwrap_or(&JsonValue::Null);
                self.eval_expr(inner, locals)
            }
            "Pipe" => {
                let left = payload.get("left").unwrap_or(&JsonValue::Null);
                let right = payload.get("right").unwrap_or(&JsonValue::Null);
                match self.eval_expr(left, locals)? {
                    Ok(left_value) => {
                        let previous = self.state.current.clone();
                        self.state.current = left_value;
                        let result = self.eval_expr(right, locals);
                        if self.state.current == previous {
                            self.state.current = previous;
                        }
                        result
                    }
                    Err(flow) => Ok(Err(flow)),
                }
            }
            _ => Ok(Ok(expr.clone())),
        }
    }

    fn eval_call(
        &mut self,
        payload: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Result<JsonValue, Flow>, GraphemeError> {
        let module = payload.get("module").and_then(JsonValue::as_str);
        let name = payload
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let args = self.eval_named_args(payload.get("args"), locals)?;
        let args = match args {
            Ok(args) => args,
            Err(flow) => return Ok(Err(flow)),
        };
        if let Some(module) = module {
            if matches!(module, "char" | "bytes" | "str") {
                let ordered: Vec<JsonValue> = args.values().cloned().collect();
                return Ok(Ok(grapheme_artifact::expr::eval_builtin_op(
                    &format!("{module}.{name}"),
                    &ordered,
                )
                .unwrap_or(JsonValue::Null)));
            }
            return self.call_capability(Some(module), name, JsonValue::Object(args));
        }
        if let Some(target) = resolve_user_fn(self.function_index, name) {
            return self.call_user(&target, JsonValue::Object(args));
        }
        self.call_capability(None, name, JsonValue::Object(args))
    }

    fn eval_method_call(
        &mut self,
        payload: &JsonValue,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Result<JsonValue, Flow>, GraphemeError> {
        let receiver = payload.get("receiver").unwrap_or(&JsonValue::Null);
        let method = payload
            .get("method")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let raw_args = payload.get("args");
        if let Some(("Name", name)) = tagged(receiver)
            && let Some(module) = name.as_str()
            && !locals.contains_key(module)
            && (matches!(module, "char" | "bytes" | "str")
                || self.module_registry.has_module(module))
        {
            if matches!(module, "char" | "bytes" | "str") {
                let mut ordered = Vec::new();
                if let Some(args) = raw_args.and_then(JsonValue::as_array) {
                    for arg in args {
                        let expr = arg
                            .as_array()
                            .and_then(|pair| pair.get(1).or_else(|| pair.first()))
                            .unwrap_or(arg);
                        match self.eval_expr(expr, locals)? {
                            Ok(value) => ordered.push(value),
                            Err(flow) => return Ok(Err(flow)),
                        }
                    }
                }
                return Ok(Ok(grapheme_artifact::expr::eval_builtin_op(
                    &format!("{module}.{method}"),
                    &ordered,
                )
                .unwrap_or(JsonValue::Null)));
            }
            let args = self.eval_named_args(raw_args, locals)?;
            let args = match args {
                Ok(args) => args,
                Err(flow) => return Ok(Err(flow)),
            };
            return self.call_capability(Some(module), method, JsonValue::Object(args));
        }

        let recv = match self.eval_expr(receiver, locals)? {
            Ok(value) => value,
            Err(flow) => return Ok(Err(flow)),
        };
        let mut method_args = Vec::new();
        if let Some(args) = raw_args.and_then(JsonValue::as_array) {
            for arg in args {
                let expr = arg
                    .as_array()
                    .and_then(|pair| pair.get(1).or_else(|| pair.first()))
                    .unwrap_or(arg);
                match self.eval_expr(expr, locals)? {
                    Ok(value) => method_args.push(value),
                    Err(flow) => return Ok(Err(flow)),
                }
            }
        }
        let value = eval_stmt_method(&recv, method, &method_args);
        if let Some(message) = expr_error_message(&value) {
            return Ok(Err(Flow::Fail {
                error_type: None,
                message,
            }));
        }
        Ok(Ok(value))
    }

    fn eval_named_args(
        &mut self,
        args: Option<&JsonValue>,
        locals: &mut Map<String, JsonValue>,
    ) -> Result<Result<Map<String, JsonValue>, Flow>, GraphemeError> {
        let mut map = Map::new();
        let Some(args) = args.and_then(JsonValue::as_array) else {
            return Ok(Ok(map));
        };
        for (idx, arg) in args.iter().enumerate() {
            let (name, expr) = if let Some(pair) = arg.as_array() {
                let name = pair
                    .first()
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| idx.to_string());
                let expr = pair.get(1).unwrap_or(&JsonValue::Null);
                (name, expr)
            } else {
                (idx.to_string(), arg)
            };
            match self.eval_expr(expr, locals)? {
                Ok(value) => {
                    map.insert(name, value);
                }
                Err(flow) => return Ok(Err(flow)),
            }
        }
        Ok(Ok(map))
    }

    fn call_capability(
        &mut self,
        module: Option<&str>,
        op: &str,
        args: JsonValue,
    ) -> Result<Result<JsonValue, Flow>, GraphemeError> {
        let context = self.context();
        match self.engine.call_capability_value(
            self.module_registry,
            self.host,
            self.state,
            self.step_index,
            self.remaining_steps,
            module,
            op,
            args,
            context,
        )? {
            Ok(value) => Ok(Ok(value)),
            Err(result) => Ok(Err(Flow::Abort(result))),
        }
    }

    fn call_user(
        &mut self,
        name: &str,
        args: JsonValue,
    ) -> Result<Result<JsonValue, Flow>, GraphemeError> {
        let context = self.context();
        match self.engine.invoke_target(
            self.functions,
            self.function_index,
            self.module_registry,
            self.host,
            self.state,
            self.step_index,
            self.remaining_steps,
            self.call_depth,
            self.max_call_depth,
            name,
            &format!("call.{name}"),
            context,
            &args,
        )? {
            Some(result) => Ok(Err(Flow::Abort(result))),
            None => Ok(Ok(self.state.current.clone())),
        }
    }
}

fn tagged(value: &JsonValue) -> Option<(&str, &JsonValue)> {
    match value {
        JsonValue::String(tag) => Some((tag.as_str(), value)),
        JsonValue::Object(map) if map.len() == 1 => {
            let (key, inner) = map.iter().next()?;
            Some((key.as_str(), inner))
        }
        _ => None,
    }
}

fn eval_value(value: &JsonValue, locals: &Map<String, JsonValue>, state: &AgentState) -> JsonValue {
    let Some((kind, payload)) = tagged(value) else {
        return value.clone();
    };
    match kind {
        "Int" | "UInt" | "Float" | "Bool" | "String" => payload.clone(),
        "None" => JsonValue::Null,
        "Char" => payload.clone(),
        "Variable" => {
            let name = payload.as_str().unwrap_or_default();
            if let Some(found) = locals.get(name) {
                return found.clone();
            }
            if name == "current" {
                return state.current.clone();
            }
            if let Some(path) = name.strip_prefix("current.") {
                return grapheme_artifact::expr::select_path(&state.current, path)
                    .unwrap_or(JsonValue::Null);
            }
            JsonValue::Null
        }
        "Symbol" => payload.clone(),
        "Path" => {
            let path = payload.as_str().unwrap_or_default();
            if let Some((root, rest)) = path.split_once('.')
                && let Some(base) = locals.get(root)
            {
                return grapheme_artifact::expr::select_path(base, rest).unwrap_or(JsonValue::Null);
            }
            locals
                .get(path)
                .cloned()
                .unwrap_or_else(|| JsonValue::String(path.to_string()))
        }
        "List" | "Tuple" => JsonValue::Array(
            payload
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|item| eval_value(item, locals, state))
                        .collect()
                })
                .unwrap_or_default(),
        ),
        "Object" => {
            let mut map = Map::new();
            if let Some(fields) = payload.as_array() {
                for field in fields {
                    if let Some(pair) = field.as_array() {
                        let key = pair.first().and_then(JsonValue::as_str).unwrap_or_default();
                        map.insert(
                            key.to_string(),
                            eval_value(pair.get(1).unwrap_or(&JsonValue::Null), locals, state),
                        );
                    }
                }
            }
            JsonValue::Object(map)
        }
        "SizedInt" => payload
            .get("bits")
            .cloned()
            .unwrap_or_else(|| JsonValue::from(0)),
        "SizedFloat" => payload
            .get("value")
            .cloned()
            .unwrap_or_else(|| JsonValue::from(0.0)),
        _ => value.clone(),
    }
}

fn truthy(value: &JsonValue) -> bool {
    grapheme_artifact::expr::truthy(value)
}

fn expr_error_message(value: &JsonValue) -> Option<String> {
    grapheme_artifact::expr::first_error(value).map(str::to_string)
}

fn resolve_user_fn(index: &HashMap<String, usize>, name: &str) -> Option<String> {
    if index.contains_key(name) {
        return Some(name.to_string());
    }
    let prefix = format!("{name}__");
    let mut matches: Vec<&String> = index
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .collect();
    if matches.len() == 1 {
        return Some(matches.remove(0).clone());
    }
    None
}

fn eval_stmt_binary(op: &str, left: &JsonValue, right: &JsonValue) -> JsonValue {
    if matches!(op, "&" | "|" | "^" | "<<" | ">>") {
        let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) else {
            return serde_json::json!({ "$expr_error": format!("'{op}' expects Int operands") });
        };
        let result = match op {
            "&" => a & b,
            "|" => a | b,
            "^" => a ^ b,
            "<<" => {
                if !(0..64).contains(&b) {
                    return serde_json::json!({ "$expr_error": "shift amount out of range" });
                }
                a.wrapping_shl(b as u32)
            }
            ">>" => {
                if !(0..64).contains(&b) {
                    return serde_json::json!({ "$expr_error": "shift amount out of range" });
                }
                a.wrapping_shr(b as u32)
            }
            _ => unreachable!(),
        };
        return JsonValue::from(result);
    }
    grapheme_artifact::expr::evaluate(op, &[left.clone(), right.clone()], |v| v.clone())
}

fn bitwise_not(value: &JsonValue) -> JsonValue {
    match value.as_i64() {
        Some(n) => JsonValue::from(!n),
        None => serde_json::json!({ "$expr_error": "'~' expects an Int operand" }),
    }
}

fn eval_stmt_method(receiver: &JsonValue, method: &str, args: &[JsonValue]) -> JsonValue {
    if method == "to_string" {
        return match receiver {
            JsonValue::String(text) => JsonValue::String(text.clone()),
            JsonValue::Number(n) => JsonValue::String(n.to_string()),
            JsonValue::Bool(b) => JsonValue::String(b.to_string()),
            JsonValue::Null => JsonValue::String("None".to_string()),
            other => JsonValue::String(other.to_string()),
        };
    }
    if let Some(text) = receiver.as_str() {
        match method {
            "len" => return JsonValue::from(text.chars().count() as i64),
            "is_empty" => return JsonValue::Bool(text.is_empty()),
            "char_at" => {
                let idx = args.first().and_then(JsonValue::as_i64).unwrap_or(-1);
                if idx < 0 {
                    return JsonValue::Null;
                }
                return text
                    .chars()
                    .nth(idx as usize)
                    .map(|ch| JsonValue::String(ch.to_string()))
                    .unwrap_or(JsonValue::Null);
            }
            "slice_chars" => {
                let start = args.first().and_then(JsonValue::as_i64).unwrap_or(0).max(0) as usize;
                let end = args.get(1).and_then(JsonValue::as_i64).unwrap_or(0).max(0) as usize;
                if start >= end {
                    return JsonValue::String(String::new());
                }
                return JsonValue::String(text.chars().skip(start).take(end - start).collect());
            }
            _ => {}
        }
    }
    grapheme_artifact::expr::eval_json_method(receiver, method, args)
}

fn variant_unit(variant: &str) -> JsonValue {
    serde_json::json!({ "$variant": variant })
}

fn variant_matches(raw: &str, target: &str) -> bool {
    raw == target || raw.rsplit("::").next() == Some(target)
}

fn value_variant_matches(value: &JsonValue, target: &str) -> bool {
    value
        .get("$variant")
        .and_then(JsonValue::as_str)
        .is_some_and(|raw| variant_matches(raw, target))
        || value
            .as_str()
            .is_some_and(|raw| variant_matches(raw, target))
}

fn select_field(value: &JsonValue, field: &str) -> JsonValue {
    if let Ok(index) = field.parse::<usize>()
        && let Some(items) = value.as_array()
    {
        return items.get(index).cloned().unwrap_or(JsonValue::Null);
    }
    value
        .as_object()
        .and_then(|map| map.get(field).cloned())
        .or_else(|| {
            if field == "count" {
                match value {
                    JsonValue::Array(items) => Some(JsonValue::from(items.len())),
                    JsonValue::String(text) => Some(JsonValue::from(text.chars().count())),
                    _ => None,
                }
            } else {
                None
            }
        })
        .unwrap_or(JsonValue::Null)
}

fn assign_place(
    locals: &mut Map<String, JsonValue>,
    target: &str,
    fields: &[String],
    value: JsonValue,
) -> Result<(), String> {
    if fields.is_empty() {
        locals.insert(target.to_string(), value);
        return Ok(());
    }
    let Some(root) = locals.get_mut(target) else {
        return Err(format!("unknown assignment target '{target}'"));
    };
    let mut cursor = root;
    for (idx, field) in fields.iter().enumerate() {
        if idx + 1 == fields.len() {
            if let Some(map) = cursor.as_object_mut() {
                map.insert(field.clone(), value);
                return Ok(());
            }
            return Err(format!("cannot assign field '{field}' on {cursor}"));
        }
        cursor = cursor
            .as_object_mut()
            .and_then(|map| map.get_mut(field))
            .ok_or_else(|| format!("cannot assign through '{field}'"))?;
    }
    Ok(())
}

fn bind_for(binding: &JsonValue, item: JsonValue, idx: usize, locals: &mut Map<String, JsonValue>) {
    match tagged(binding) {
        Some(("Single", name)) | Some(("Ref", name)) => {
            if let Some(name) = name.as_str()
                && name != "_"
            {
                locals.insert(name.to_string(), item);
            }
        }
        Some(("Indexed", payload)) => {
            if let Some(name) = payload.get("item").and_then(JsonValue::as_str)
                && name != "_"
            {
                locals.insert(name.to_string(), item);
            }
            if let Some(name) = payload.get("index").and_then(JsonValue::as_str)
                && name != "_"
            {
                locals.insert(name.to_string(), JsonValue::from(idx as i64));
            }
        }
        Some(("Tuple", names)) => {
            if let (Some(names), Some(items)) = (names.as_array(), item.as_array()) {
                for (name, value) in names.iter().zip(items) {
                    if let Some(name) = name.as_str()
                        && name != "_"
                    {
                        locals.insert(name.to_string(), value.clone());
                    }
                }
            }
        }
        _ => {}
    }
}

fn match_pattern(
    pattern: &JsonValue,
    value: &JsonValue,
    locals: &mut Map<String, JsonValue>,
) -> bool {
    let Some((kind, payload)) = tagged(pattern) else {
        return false;
    };
    match kind {
        "Wildcard" => true,
        "None" => value.is_null(),
        "Null" => value.is_null(),
        "Literal" => eval_literal_eq(payload, value),
        "Or" => payload
            .as_array()
            .map(|alts| alts.iter().any(|alt| match_pattern(alt, value, locals)))
            .unwrap_or(false),
        "Type" => {
            let binding = payload
                .get("binding")
                .and_then(JsonValue::as_str)
                .unwrap_or("_");
            if binding != "_" {
                locals.insert(binding.to_string(), value.clone());
            }
            true
        }
        "VariantUnit" => {
            let variant = payload
                .get("variant")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            value_variant_matches(value, variant) || (variant == "Null" && value.is_null())
        }
        "VariantTuple" => {
            let variant = payload
                .get("variant")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            if !value_variant_matches(value, variant) {
                return false;
            }
            let values = value
                .get("$values")
                .and_then(JsonValue::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(bindings) = payload.get("bindings").and_then(JsonValue::as_array) {
                for (binding, item) in bindings.iter().zip(values) {
                    if let Some(name) = binding.as_str()
                        && name != "_"
                    {
                        locals.insert(name.to_string(), item);
                    }
                }
            }
            true
        }
        "VariantRecord" => {
            let variant = payload
                .get("variant")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            if !value_variant_matches(value, variant) {
                return false;
            }
            if let Some(fields) = payload.get("fields").and_then(JsonValue::as_array) {
                for field in fields {
                    let Some(pair) = field.as_array() else {
                        continue;
                    };
                    let key = pair.first().and_then(JsonValue::as_str).unwrap_or_default();
                    let binding = pair.get(1).and_then(JsonValue::as_str).unwrap_or("_");
                    if binding != "_" {
                        locals.insert(
                            binding.to_string(),
                            value.get(key).cloned().unwrap_or(JsonValue::Null),
                        );
                    }
                }
            }
            true
        }
        _ => false,
    }
}

fn eval_literal_eq(literal: &JsonValue, value: &JsonValue) -> bool {
    let evaluated = eval_value(
        literal,
        &Map::new(),
        &AgentState::with_trace_policy(Default::default()),
    );
    &evaluated == value || literal == value
}

fn unary_op(payload: &JsonValue) -> &'static str {
    let op = payload
        .as_array()
        .and_then(|pair| pair.first())
        .or_else(|| payload.get("0"));
    match tagged(op.unwrap_or(&JsonValue::Null)).map(|(k, _)| k) {
        Some("Not") => "!",
        Some("Neg") => "neg",
        Some("BitNot") => "~",
        _ => "!",
    }
}

fn unary_operand(payload: &JsonValue) -> &JsonValue {
    payload
        .as_array()
        .and_then(|pair| pair.get(1))
        .unwrap_or(payload)
}

fn binary_parts(payload: &JsonValue) -> (&'static str, &JsonValue, &JsonValue) {
    let op = payload
        .as_array()
        .and_then(|pair| pair.first())
        .unwrap_or(&JsonValue::Null);
    let left = payload
        .as_array()
        .and_then(|pair| pair.get(1))
        .unwrap_or(&JsonValue::Null);
    let right = payload
        .as_array()
        .and_then(|pair| pair.get(2))
        .unwrap_or(&JsonValue::Null);
    let op = match tagged(op).map(|(k, _)| k) {
        Some("Add") => "+",
        Some("Sub") => "-",
        Some("Mul") => "*",
        Some("Div") => "/",
        Some("Rem") => "%",
        Some("BitAnd") => "&",
        Some("BitOr") => "|",
        Some("BitXor") => "^",
        Some("Shl") => "<<",
        Some("Shr") => ">>",
        Some("Eq") => "==",
        Some("Ne") => "!=",
        Some("Lt") => "<",
        Some("Le") => "<=",
        Some("Gt") => ">",
        Some("Ge") => ">=",
        Some("And") => "&&",
        Some("Or") => "||",
        Some("Coalesce") => "??",
        _ => "+",
    };
    (op, left, right)
}
