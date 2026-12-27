//! Desugar expression-level `lhs |> Fn(...)` into a named-argument call.
//!
//! The left-hand value is always supplied as the callee's first parameter.
//! Duplicate or ambiguous specification of that parameter is a compile error.

use std::collections::HashMap;

use crate::ast::{Definition, MatchArm, Program, SExpr, Stmt};
use crate::error::GraphemeError;

pub fn desugar_program(program: &mut Program) -> Result<(), GraphemeError> {
    let sigs = collect_signatures(program);
    for def in &mut program.definitions {
        desugar_definition(def, &sigs)?;
    }
    Ok(())
}

fn collect_signatures(program: &Program) -> HashMap<String, Vec<String>> {
    let mut sigs = HashMap::new();
    for def in &program.definitions {
        match def {
            Definition::Query(q) => {
                sigs.insert(
                    q.name.clone(),
                    q.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Mutation(m) => {
                sigs.insert(
                    m.name.clone(),
                    m.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Task(t) => {
                sigs.insert(
                    t.name.clone(),
                    t.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Iterator(i) => {
                sigs.insert(
                    i.name.clone(),
                    i.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Subscription(s) => {
                sigs.insert(
                    s.name.clone(),
                    s.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Sign(sign) => {
                let owner = match &sign.target {
                    crate::ast::TypeRef::Named(name) => name.clone(),
                    _ => String::new(),
                };
                for method in &sign.methods {
                    let params: Vec<String> =
                        method.variables.iter().map(|v| v.name.clone()).collect();
                    sigs.insert(method.name.clone(), params.clone());
                    if !owner.is_empty() {
                        sigs.insert(format!("{owner}::{}", method.name), params);
                    }
                }
            }
            Definition::Contract(contract) => {
                for method in &contract.methods {
                    sigs.insert(
                        method.name.clone(),
                        method.variables.iter().map(|v| v.name.clone()).collect(),
                    );
                }
            }
            _ => {}
        }
    }
    sigs
}

fn desugar_definition(
    def: &mut Definition,
    sigs: &HashMap<String, Vec<String>>,
) -> Result<(), GraphemeError> {
    match def {
        Definition::Query(q) => desugar_stmts(&mut q.statements, sigs),
        Definition::Mutation(m) => desugar_stmts(&mut m.statements, sigs),
        Definition::Task(t) => desugar_stmts(&mut t.statements, sigs),
        Definition::Iterator(i) => desugar_stmts(&mut i.statements, sigs),
        Definition::Subscription(s) => desugar_stmts(&mut s.statements, sigs),
        Definition::Sign(sign) => {
            for method in &mut sign.methods {
                if let Some(body) = &mut method.body {
                    desugar_stmts(body, sigs)?;
                }
            }
            Ok(())
        }
        Definition::Contract(contract) => {
            for method in &mut contract.methods {
                if let Some(body) = &mut method.body {
                    desugar_stmts(body, sigs)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn desugar_stmts(
    stmts: &mut [Stmt],
    sigs: &HashMap<String, Vec<String>>,
) -> Result<(), GraphemeError> {
    for stmt in stmts {
        desugar_stmt(stmt, sigs)?;
    }
    Ok(())
}

fn desugar_stmt(stmt: &mut Stmt, sigs: &HashMap<String, Vec<String>>) -> Result<(), GraphemeError> {
    match stmt {
        Stmt::Let { expr, .. } | Stmt::LetTuple { expr, .. } | Stmt::Assign { expr, .. } => {
            desugar_sexpr(expr, sigs)
        }
        Stmt::While {
            cond, max, body, ..
        } => {
            desugar_sexpr(cond, sigs)?;
            if let Some(max) = max {
                desugar_sexpr(max, sigs)?;
            }
            desugar_stmts(body, sigs)
        }
        Stmt::Loop { max, body, .. } => {
            if let Some(max) = max {
                desugar_sexpr(max, sigs)?;
            }
            desugar_stmts(body, sigs)
        }
        Stmt::For { iterable, body, .. } => {
            desugar_for_iterable(iterable, sigs)?;
            desugar_stmts(body, sigs)
        }
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => {
            desugar_cond(cond, sigs)?;
            desugar_stmts(then_body, sigs)?;
            if let Some(else_body) = else_body {
                desugar_stmts(else_body, sigs)?;
            }
            Ok(())
        }
        Stmt::Match {
            scrutinee, arms, ..
        } => {
            desugar_sexpr(scrutinee, sigs)?;
            for arm in arms {
                desugar_arm(arm, sigs)?;
            }
            Ok(())
        }
        Stmt::Return { expr, .. } => {
            if let Some(expr) = expr {
                desugar_sexpr(expr, sigs)?;
            }
            Ok(())
        }
        Stmt::Fail { fields, .. } => {
            for (_, expr) in fields {
                desugar_sexpr(expr, sigs)?;
            }
            Ok(())
        }
        Stmt::Assert { cond, .. } => desugar_sexpr(cond, sigs),
        Stmt::Expr { expr, .. } => desugar_sexpr(expr, sigs),
        Stmt::Break { .. } | Stmt::Continue { .. } => Ok(()),
    }
}

fn desugar_for_iterable(
    iterable: &mut crate::ast::ForIterable,
    sigs: &HashMap<String, Vec<String>>,
) -> Result<(), GraphemeError> {
    match iterable {
        crate::ast::ForIterable::Collection(expr) => desugar_sexpr(expr, sigs),
        crate::ast::ForIterable::Range { start, end, .. } => {
            desugar_sexpr(start, sigs)?;
            desugar_sexpr(end, sigs)
        }
    }
}

fn desugar_cond(
    cond: &mut crate::ast::Cond,
    sigs: &HashMap<String, Vec<String>>,
) -> Result<(), GraphemeError> {
    match cond {
        crate::ast::Cond::Expr(expr)
        | crate::ast::Cond::IsNone { expr }
        | crate::ast::Cond::Is { expr, .. } => desugar_sexpr(expr, sigs),
    }
}

fn desugar_arm(
    arm: &mut MatchArm,
    sigs: &HashMap<String, Vec<String>>,
) -> Result<(), GraphemeError> {
    if let Some(expr) = &mut arm.expr {
        desugar_sexpr(expr, sigs)?;
    }
    if let Some(block) = &mut arm.block {
        desugar_stmts(block, sigs)?;
    }
    Ok(())
}

fn desugar_sexpr(
    expr: &mut SExpr,
    sigs: &HashMap<String, Vec<String>>,
) -> Result<(), GraphemeError> {
    match expr {
        SExpr::Pipe { left, right } => {
            desugar_sexpr(left, sigs)?;
            desugar_sexpr(right, sigs)?;
            let lhs = *left.clone();
            let rhs = *right.clone();
            *expr = apply_pipe(lhs, rhs, sigs)?;
            Ok(())
        }
        SExpr::Call { args, .. } | SExpr::Struct { fields: args, .. } | SExpr::Object(args) => {
            for (_, value) in args {
                desugar_sexpr(value, sigs)?;
            }
            Ok(())
        }
        SExpr::MethodCall { receiver, args, .. } => {
            desugar_sexpr(receiver, sigs)?;
            for (_, value) in args {
                desugar_sexpr(value, sigs)?;
            }
            Ok(())
        }
        SExpr::Field { base, .. }
        | SExpr::TupleIndex { tuple: base, .. }
        | SExpr::Question(base)
        | SExpr::Unary(_, base)
        | SExpr::Cast { expr: base, .. }
        | SExpr::Move(base)
        | SExpr::Ref(base)
        | SExpr::MutArg(base) => desugar_sexpr(base, sigs),
        SExpr::Binary(_, left, right) => {
            desugar_sexpr(left, sigs)?;
            desugar_sexpr(right, sigs)
        }
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            desugar_sexpr(cond, sigs)?;
            desugar_sexpr(then_expr, sigs)?;
            desugar_sexpr(else_expr, sigs)
        }
        SExpr::Match { scrutinee, arms } => {
            desugar_sexpr(scrutinee, sigs)?;
            for arm in arms {
                desugar_arm(arm, sigs)?;
            }
            Ok(())
        }
        SExpr::List(items) | SExpr::Tuple(items) | SExpr::Set { items, .. } => {
            for item in items {
                desugar_sexpr(item, sigs)?;
            }
            Ok(())
        }
        SExpr::Map { entries, .. } => {
            for (k, v) in entries {
                desugar_sexpr(k, sigs)?;
                desugar_sexpr(v, sigs)?;
            }
            Ok(())
        }
        SExpr::VariantTuple { args, .. } => {
            for arg in args {
                desugar_sexpr(arg, sigs)?;
            }
            Ok(())
        }
        SExpr::Value(_) | SExpr::Name(_) | SExpr::VariantUnit { .. } => Ok(()),
    }
}

fn apply_pipe(
    lhs: SExpr,
    rhs: SExpr,
    sigs: &HashMap<String, Vec<String>>,
) -> Result<SExpr, GraphemeError> {
    match rhs {
        SExpr::Question(inner) => {
            let piped = apply_pipe(lhs, *inner, sigs)?;
            Ok(SExpr::Question(Box::new(piped)))
        }
        SExpr::Call {
            module,
            name,
            type_args,
            mut args,
        } => {
            let first = first_param_name(&name, module.as_deref(), sigs)?;
            if args.iter().any(|(arg, _)| arg == &first) {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_pipe_arg]: '{name}' already specifies first parameter '{first}'; '|>' supplies that argument"
                )));
            }
            args.insert(0, (first, lhs));
            Ok(SExpr::Call {
                module,
                name,
                type_args,
                args,
            })
        }
        SExpr::MethodCall {
            receiver,
            method,
            mut args,
        } => {
            // `lhs |> recv.method(...)` is not a free-function pipe. Keep the
            // receiver form only when the method's first parameter can be named.
            let first =
                first_param_name(&method, None, sigs).unwrap_or_else(|_| "self".to_string());
            if args
                .iter()
                .any(|(arg, _)| arg.as_deref() == Some(first.as_str()))
            {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_pipe_arg]: '{method}' already specifies first parameter '{first}'; '|>' supplies that argument"
                )));
            }
            args.insert(0, (Some(first), lhs));
            Ok(SExpr::MethodCall {
                receiver,
                method,
                args,
            })
        }
        _ => Err(GraphemeError::parse_error(
            "error[invalid_pipe]: right-hand side of '|>' must be a function call".to_string(),
        )),
    }
}

fn first_param_name(
    name: &str,
    module: Option<&str>,
    sigs: &HashMap<String, Vec<String>>,
) -> Result<String, GraphemeError> {
    let key = match module {
        Some(module) => format!("{module}.{name}"),
        None => name.to_string(),
    };
    let params = sigs.get(name).or_else(|| sigs.get(&key)).or_else(|| {
        name.split_once("::")
            .and_then(|(_, method)| sigs.get(method))
    });
    let Some(params) = params else {
        return Err(GraphemeError::type_error(format!(
            "error[unknown_op]: '{name}' is not an op"
        )));
    };
    params.first().cloned().ok_or_else(|| {
        GraphemeError::type_error(format!(
            "error[invalid_pipe]: '{name}' has no parameters; '|>' supplies the first parameter"
        ))
    })
}
