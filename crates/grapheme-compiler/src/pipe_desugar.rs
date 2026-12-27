//! Desugar expression-level `lhs |> Fn(...)` into a named-argument call.
//!
//! The left-hand value is always supplied as the callee's first parameter.
//! Duplicate or ambiguous specification of that parameter is a compile error.
//! Free-function signatures and method signatures are stored separately so a
//! method cannot overwrite a free function of the same name, or vice versa.

use std::collections::{HashMap, HashSet};

use crate::ast::{Definition, MatchArm, Program, SExpr, Stmt};
use crate::error::GraphemeError;

#[derive(Default)]
struct PipeSigs {
    fns: HashMap<String, Vec<String>>,
    methods: HashMap<String, Vec<String>>,
    method_bare: HashMap<String, Vec<String>>,
    ambiguous_methods: HashSet<String>,
}

pub fn desugar_program(program: &mut Program) -> Result<(), GraphemeError> {
    let sigs = collect_signatures(program);
    for def in &mut program.definitions {
        desugar_definition(def, &sigs)?;
    }
    Ok(())
}

fn collect_signatures(program: &Program) -> PipeSigs {
    let mut sigs = PipeSigs::default();
    for def in &program.definitions {
        match def {
            Definition::Query(q) => {
                sigs.fns.insert(
                    q.name.clone(),
                    q.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Mutation(m) => {
                sigs.fns.insert(
                    m.name.clone(),
                    m.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Task(t) => {
                sigs.fns.insert(
                    t.name.clone(),
                    t.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Iterator(i) => {
                sigs.fns.insert(
                    i.name.clone(),
                    i.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Subscription(s) => {
                sigs.fns.insert(
                    s.name.clone(),
                    s.variables.iter().map(|v| v.name.clone()).collect(),
                );
            }
            Definition::Sign(sign) => {
                let owner = match &sign.target {
                    crate::ast::TypeRef::Named(name) => name.clone(),
                    crate::ast::TypeRef::Generic { name, .. } => name.clone(),
                    _ => String::new(),
                };
                for method in &sign.methods {
                    record_method(
                        &mut sigs,
                        &owner,
                        &method.name,
                        method.variables.iter().map(|v| v.name.clone()).collect(),
                    );
                }
            }
            Definition::Contract(contract) => {
                for method in &contract.methods {
                    record_method(
                        &mut sigs,
                        &contract.name,
                        &method.name,
                        method.variables.iter().map(|v| v.name.clone()).collect(),
                    );
                }
            }
            Definition::Glyph(_)
            | Definition::Test(_)
            | Definition::Proof(_)
            | Definition::Struct(_)
            | Definition::Error(_)
            | Definition::Enum(_)
            | Definition::StateMachine(_)
            | Definition::Store(_)
            | Definition::Database(_)
            | Definition::Const(_)
            | Definition::Theme(_)
            | Definition::NamedStyle(_)
            | Definition::View(_)
            | Definition::Tag(_)
            | Definition::Using(_)
            | Definition::Schema(_)
            | Definition::ModuleProposal(_)
            | Definition::Extension(_)
            | Definition::Fragment(_) => {}
        }
    }
    sigs
}

fn record_method(sigs: &mut PipeSigs, owner: &str, name: &str, params: Vec<String>) {
    if !owner.is_empty() {
        sigs.methods
            .insert(format!("{owner}::{name}"), params.clone());
    }
    if sigs.ambiguous_methods.contains(name) {
        return;
    }
    match sigs.method_bare.get(name) {
        None => {
            sigs.method_bare.insert(name.to_string(), params);
        }
        Some(existing) if existing.first() == params.first() => {}
        Some(_) => {
            sigs.ambiguous_methods.insert(name.to_string());
        }
    }
}

fn desugar_definition(def: &mut Definition, sigs: &PipeSigs) -> Result<(), GraphemeError> {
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
        Definition::Glyph(_)
        | Definition::Test(_)
        | Definition::Proof(_)
        | Definition::Struct(_)
        | Definition::Error(_)
        | Definition::Enum(_)
        | Definition::StateMachine(_)
        | Definition::Store(_)
        | Definition::Database(_)
        | Definition::Const(_)
        | Definition::Theme(_)
        | Definition::NamedStyle(_)
        | Definition::View(_)
        | Definition::Tag(_)
        | Definition::Using(_)
        | Definition::Schema(_)
        | Definition::ModuleProposal(_)
        | Definition::Extension(_)
        | Definition::Fragment(_) => Ok(()),
    }
}

fn desugar_stmts(stmts: &mut [Stmt], sigs: &PipeSigs) -> Result<(), GraphemeError> {
    for stmt in stmts {
        desugar_stmt(stmt, sigs)?;
    }
    Ok(())
}

fn desugar_stmt(stmt: &mut Stmt, sigs: &PipeSigs) -> Result<(), GraphemeError> {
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
    sigs: &PipeSigs,
) -> Result<(), GraphemeError> {
    match iterable {
        crate::ast::ForIterable::Collection(expr) => desugar_sexpr(expr, sigs),
        crate::ast::ForIterable::Range { start, end, .. } => {
            desugar_sexpr(start, sigs)?;
            desugar_sexpr(end, sigs)
        }
    }
}

fn desugar_cond(cond: &mut crate::ast::Cond, sigs: &PipeSigs) -> Result<(), GraphemeError> {
    match cond {
        crate::ast::Cond::Expr(expr)
        | crate::ast::Cond::IsNone { expr }
        | crate::ast::Cond::Is { expr, .. } => desugar_sexpr(expr, sigs),
    }
}

fn desugar_arm(arm: &mut MatchArm, sigs: &PipeSigs) -> Result<(), GraphemeError> {
    if let Some(expr) = &mut arm.expr {
        desugar_sexpr(expr, sigs)?;
    }
    if let Some(block) = &mut arm.block {
        desugar_stmts(block, sigs)?;
    }
    Ok(())
}

fn desugar_sexpr(expr: &mut SExpr, sigs: &PipeSigs) -> Result<(), GraphemeError> {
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

fn apply_pipe(lhs: SExpr, rhs: SExpr, sigs: &PipeSigs) -> Result<SExpr, GraphemeError> {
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
            let first = first_fn_param(&name, module.as_deref(), sigs)?;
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
            // `lhs |> recv.method(...)` fills the method's first explicit
            // parameter and keeps the original receiver. Method lookup never
            // consults free-function signatures.
            let first = match first_method_param(&method, sigs) {
                Ok(first) => first,
                Err(_)
                    if !sigs.ambiguous_methods.contains(&method)
                        && !sigs.method_bare.contains_key(&method) =>
                {
                    "self".to_string()
                }
                Err(err) => return Err(err),
            };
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

fn first_fn_param(
    name: &str,
    module: Option<&str>,
    sigs: &PipeSigs,
) -> Result<String, GraphemeError> {
    // Associated calls parse as `Type::Assoc(...)`. Resolve those through the
    // exact `Owner::Method` entry. A bare method name must not satisfy a
    // free-function call.
    let params = if name.contains("::") {
        sigs.methods.get(name).or_else(|| sigs.fns.get(name))
    } else {
        sigs.fns.get(name)
    }
    .or_else(|| module.and_then(|module| sigs.fns.get(&format!("{module}.{name}"))));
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

fn first_method_param(name: &str, sigs: &PipeSigs) -> Result<String, GraphemeError> {
    if sigs.ambiguous_methods.contains(name) {
        return Err(GraphemeError::type_error(format!(
            "error[invalid_pipe]: method '{name}' has conflicting signatures"
        )));
    }
    let params = sigs
        .method_bare
        .get(name)
        .or_else(|| {
            name.split_once("::")
                .and_then(|(_, method)| sigs.method_bare.get(method))
        })
        .or_else(|| sigs.methods.get(name));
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
