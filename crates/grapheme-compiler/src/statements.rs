//! `let`, `throws`, `fail`, `?`, `is`, and `match` for statement bodies.
//!
//! 0.11 pipeline ops are unchanged: parameters stay `$name`, and a pipeline
//! step is not a `T | E` value. Statement bodies use bare names. `$` there is
//! only a program-level tag binding.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::ast::{
    BinaryOp, Cond, MatchArm, MatchPattern, SExpr, ScalarKind, Stmt, TypeRef, UnaryOp, Value,
};
use crate::error::{GraphemeError, SpanGuard};
use crate::hir::{HirExecutable, HirParam, HirProgram, HirStructField};

pub(crate) fn builtin_type_names() -> impl Iterator<Item = &'static str> {
    ["CapabilityError", "Timeout", "CapabilityStatus"].into_iter()
}

pub(crate) fn check(hir: &HirProgram) -> Result<(), GraphemeError> {
    let cx = Check::new(hir)?;
    cx.check_error_defs()?;
    for def in &hir.executable_defs {
        cx.check_executable(def)?;
    }
    Ok(())
}

struct Field {
    name: String,
    type_ref: TypeRef,
    optional: bool,
}

struct Check<'a> {
    hir: &'a HirProgram,
    errors: HashMap<String, Vec<Field>>,
    enums: HashMap<String, HashSet<String>>,
    structs: HashMap<String, Vec<Field>>,
    ops: HashMap<String, &'a HirExecutable>,
}

impl<'a> Check<'a> {
    fn new(hir: &'a HirProgram) -> Result<Self, GraphemeError> {
        let mut errors = builtins();
        for error in &hir.error_defs {
            if errors.contains_key(&error.name)
                || hir.struct_defs.iter().any(|item| item.name == error.name)
                || hir.enum_defs.iter().any(|item| item.name == error.name)
            {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_type]: '{name}' is already a type",
                    name = error.name
                )));
            }
            errors.insert(error.name.clone(), fields_of(&error.fields, false));
        }

        let mut seen = HashSet::new();
        for error in &hir.error_defs {
            if !seen.insert(error.name.clone()) {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_type]: error '{name}' is declared more than once",
                    name = error.name
                )));
            }
        }

        let enums = hir
            .enum_defs
            .iter()
            .map(|item| {
                (
                    item.name.clone(),
                    item.members.iter().cloned().collect::<HashSet<_>>(),
                )
            })
            .chain([(
                "CapabilityStatus".to_string(),
                HashSet::from(["failed".to_string(), "indeterminate".to_string()]),
            )])
            .collect();

        let structs = hir
            .struct_defs
            .iter()
            .map(|item| (item.name.clone(), fields_of(&item.fields, true)))
            .collect();

        let ops = hir
            .executable_defs
            .iter()
            .map(|def| (def.name.clone(), def))
            .collect();

        Ok(Self {
            hir,
            errors,
            enums,
            structs,
            ops,
        })
    }

    fn check_error_defs(&self) -> Result<(), GraphemeError> {
        for fields in self.errors.values() {
            for field in fields {
                self.known_type(&field.type_ref)?;
            }
        }
        Ok(())
    }

    fn known_type(&self, type_ref: &TypeRef) -> Result<(), GraphemeError> {
        match type_ref {
            TypeRef::Scalar(_, _) => Ok(()),
            TypeRef::List(inner, _) => self.known_type(inner),
            TypeRef::Named(name, _) => {
                if self.errors.contains_key(name)
                    || self.enums.contains_key(name)
                    || self.structs.contains_key(name)
                    || name.contains("::")
                {
                    Ok(())
                } else {
                    Err(GraphemeError::type_error(format!(
                        "error[unknown_type]: '{name}' is not a type"
                    )))
                }
            }
        }
    }

    fn check_executable(&self, def: &HirExecutable) -> Result<(), GraphemeError> {
        let _guard = def.span.map(SpanGuard::for_pos);
        let throws = self.throws_of(def)?;
        let statement_body = !def.statements.is_empty();
        if statement_body {
            for param in &def.params {
                if !param.bare {
                    return Err(GraphemeError::type_error(format!(
                        "error[dollar_param]: parameter '${name}' uses '$'; statement bodies declare '{name}' and read it as '{name}'",
                        name = param.name
                    )));
                }
            }
            let mut fun = FnCheck {
                cx: self,
                def,
                throws,
                fields: self.on_fields(def),
                locals: Vec::new(),
                depth: 0,
            };
            fun.check_params()?;
            fun.check_stmts(&def.statements)?;
        } else {
            for param in &def.params {
                if param.bare {
                    return Err(GraphemeError::type_error(format!(
                        "error[bare_param]: parameter '{name}' is bare; a pipeline op still declares '${name}'",
                        name = param.name
                    )));
                }
            }
            self.check_pipeline_calls(def)?;
        }
        Ok(())
    }

    fn throws_of(&self, def: &HirExecutable) -> Result<BTreeSet<String>, GraphemeError> {
        let mut names = BTreeSet::new();
        for type_ref in &def.throws {
            let TypeRef::Named(name, _) = type_ref else {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_type]: throws expects an error type, found {}",
                    type_label(type_ref)
                )));
            };
            if !self.errors.contains_key(name) {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_type]: '{name}' is not an error type"
                )));
            }
            if !names.insert(name.clone()) {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_type]: throws lists '{name}' more than once"
                )));
            }
        }
        Ok(names)
    }

    fn on_fields(&self, def: &HirExecutable) -> Vec<(String, TypeRef)> {
        let Some(TypeRef::Named(name, _)) = &def.input_type else {
            return Vec::new();
        };
        if let Some(store) = self.hir.stores.iter().find(|store| &store.name == name) {
            return store
                .fields
                .iter()
                .map(|field| (field.name.clone(), field.type_ref.clone()))
                .collect();
        }
        self.structs
            .get(name)
            .map(|fields| {
                fields
                    .iter()
                    .map(|field| (field.name.clone(), field.type_ref.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn check_pipeline_calls(&self, def: &HirExecutable) -> Result<(), GraphemeError> {
        for pipeline in &def.pipelines {
            for step in &pipeline.steps {
                if step.module.as_deref() != Some("call") {
                    continue;
                }
                let Some(callee) = self.ops.get(&step.op) else {
                    continue;
                };
                if callee.throws.is_empty() {
                    continue;
                }
                let thrown = self.error_list(callee);
                return Err(GraphemeError::type_error(format!(
                    "error[unchecked_error]: '{op}' returns {success} | {thrown}; a pipeline has no '?', 'is', or 'match' to handle it",
                    op = step.op,
                    success = success_label(&self.result_success(callee)),
                )));
            }
        }
        Ok(())
    }

    fn result_success(&self, def: &HirExecutable) -> Success {
        if let Some(output) = &def.output_type {
            success_of(output)
        } else if let Some(input) = &def.input_type {
            success_of(input)
        } else {
            Success::Any
        }
    }

    fn error_list(&self, def: &HirExecutable) -> String {
        def.throws
            .iter()
            .map(type_label)
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

struct Local {
    name: String,
    ty: Ty,
    depth: usize,
}

struct FnCheck<'a> {
    cx: &'a Check<'a>,
    def: &'a HirExecutable,
    throws: BTreeSet<String>,
    fields: Vec<(String, TypeRef)>,
    locals: Vec<Local>,
    depth: usize,
}

impl FnCheck<'_> {
    fn check_params(&self) -> Result<(), GraphemeError> {
        for param in &self.def.params {
            self.cx.known_type(&param.type_ref)?;
            if let Some(default) = &param.default {
                let got = success_of_json(default);
                if !assignable(&got, &success_of(&param.type_ref)) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: parameter '{name}' is {expected}, but its default is {got}",
                        name = param.name,
                        expected = success_label(&success_of(&param.type_ref)),
                        got = success_label(&got),
                    )));
                }
            }
        }
        Ok(())
    }

    fn check_stmts(&mut self, stmts: &[Stmt]) -> Result<(), GraphemeError> {
        for stmt in stmts {
            self.check_stmt(stmt)?;
        }
        Ok(())
    }

    fn check_stmt(&mut self, stmt: &Stmt) -> Result<(), GraphemeError> {
        match stmt {
            Stmt::Let {
                name,
                ty,
                expr,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                self.shadow(name)?;
                let mut got = self.eval(expr, Use::Bind)?;
                if let Some(annotation) = ty {
                    self.cx.known_type(annotation)?;
                    got.success = narrow(&got.success, annotation)?;
                }
                self.locals.push(Local {
                    name: name.clone(),
                    ty: got,
                    depth: self.depth,
                });
            }
            Stmt::Fail { name, fields, span } => {
                let _guard = SpanGuard::for_pos(*span);
                self.check_record(name, fields, true)?;
                self.require_declared(name, &format!("'fail {name}' raises {name}"))?;
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                self.check_if(cond, then_body, else_body.as_deref())?;
            }
            Stmt::Match {
                scrutinee,
                arms,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let ty = self.eval(scrutinee, Use::Scrutinee)?;
                self.check_match(scrutinee, &ty, arms, false)?;
            }
            Stmt::Return { expr, span } => {
                let _guard = SpanGuard::for_pos(*span);
                if let Some(expr) = expr {
                    let ty = self.eval(expr, Use::Value)?;
                    self.expect_output(&ty)?;
                }
            }
            Stmt::Assert {
                cond,
                message: _,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let ty = self.eval(cond, Use::Value)?;
                if !matches!(ty.success, Success::Bool | Success::Any | Success::Json) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: assert condition expects Bool, found {}",
                        ty.render()
                    )));
                }
            }
            Stmt::Expr { expr, span } => {
                let _guard = SpanGuard::for_pos(*span);
                self.eval(expr, Use::Value)?;
            }
        }
        Ok(())
    }

    fn check_if(
        &mut self,
        cond: &Cond,
        then_body: &[Stmt],
        else_body: Option<&[Stmt]>,
    ) -> Result<(), GraphemeError> {
        match cond {
            Cond::Expr(expr) => {
                let ty = self.eval(expr, Use::Value)?;
                if !matches!(ty.success, Success::Bool | Success::Any | Success::Json) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: if condition must be Bool, found {}",
                        ty.render()
                    )));
                }
                self.in_block(then_body, None)?;
                if let Some(else_body) = else_body {
                    self.in_block(else_body, None)?;
                }
            }
            Cond::Is {
                expr,
                ty_name,
                binding,
            } => {
                let ty = self.eval(expr, Use::Scrutinee)?;
                self.ensure_test(&ty, expr, ty_name)?;
                self.shadow(binding)?;
                let bound = Ty::error_value(ty_name);
                self.in_block(then_body, Some((binding.clone(), bound)))?;
                if let Some(else_body) = else_body {
                    let narrowed = self.narrowed_else(expr, &ty, ty_name);
                    self.in_block(else_body, narrowed)?;
                }
            }
        }
        Ok(())
    }

    fn narrowed_else(&self, expr: &SExpr, ty: &Ty, removed: &str) -> Option<(String, Ty)> {
        let SExpr::Name(name) = expr else {
            return None;
        };
        let mut next = ty.clone();
        next.errors.remove(removed);
        if matches!(&next.success, Success::Named(success) if success == removed) {
            next.success = Success::Never;
        }
        Some((name.clone(), next))
    }

    fn in_block(
        &mut self,
        stmts: &[Stmt],
        extra: Option<(String, Ty)>,
    ) -> Result<(), GraphemeError> {
        self.depth += 1;
        if let Some((name, ty)) = extra {
            self.locals.push(Local {
                name,
                ty,
                depth: self.depth,
            });
        }
        let result = self.check_stmts(stmts);
        self.locals.retain(|local| local.depth < self.depth);
        self.depth -= 1;
        result
    }

    fn check_match(
        &mut self,
        scrutinee: &SExpr,
        ty: &Ty,
        arms: &[MatchArm],
        expression: bool,
    ) -> Result<Ty, GraphemeError> {
        let mut seen = BTreeSet::new();
        let mut wildcard = false;
        for arm in arms {
            match &arm.pattern {
                MatchPattern::Wildcard => {
                    if wildcard {
                        return Err(GraphemeError::type_error(
                            "error[duplicate_type]: match has more than one '_' arm".to_string(),
                        ));
                    }
                    wildcard = true;
                }
                MatchPattern::Type { name, binding } => {
                    if !self.cx.errors.contains_key(name) {
                        return Err(GraphemeError::type_error(format!(
                            "error[unknown_type]: '{name}' is not an error type"
                        )));
                    }
                    if !seen.insert(name.clone()) {
                        return Err(GraphemeError::type_error(format!(
                            "error[duplicate_type]: match tests '{name}' more than once"
                        )));
                    }
                    self.ensure_test(ty, scrutinee, name)?;
                    self.shadow(binding)?;
                }
            }
        }
        if !wildcard {
            let rest = self.wildcard_type(ty, &seen);
            if rest.success != Success::Never || !rest.errors.is_empty() {
                return Err(GraphemeError::type_error(format!(
                    "error[non_exhaustive]: match does not cover {}",
                    rest.render()
                )));
            }
        }
        let mut arm_types = Vec::new();
        for arm in arms {
            arm_types.push(self.eval_arm(scrutinee, ty, &seen, arm, expression)?);
        }
        Ok(self.merge_types(&arm_types))
    }

    fn wildcard_type(&self, ty: &Ty, matched: &BTreeSet<String>) -> Ty {
        let mut rest = ty.clone();
        rest.errors.retain(|name| !matched.contains(name));
        if let Success::Named(name) = &rest.success
            && matched.contains(name)
            && self.cx.errors.contains_key(name)
        {
            rest.success = Success::Never;
        }
        rest
    }

    /// Type arms bind the payload. A `_` arm narrows a bare scrutinee to what
    /// the type arms did not take. The binding lives only in the arm.
    fn eval_arm(
        &mut self,
        scrutinee: &SExpr,
        ty: &Ty,
        matched: &BTreeSet<String>,
        arm: &MatchArm,
        expression: bool,
    ) -> Result<Ty, GraphemeError> {
        if expression && arm.expr.is_none() {
            return Err(GraphemeError::type_error(
                "error[match_arm]: a match expression needs an expression after '=>'".to_string(),
            ));
        }
        let extra = match &arm.pattern {
            MatchPattern::Wildcard => match scrutinee {
                SExpr::Name(name) => Some((name.clone(), self.wildcard_type(ty, matched))),
                _ => None,
            },
            MatchPattern::Type { name, binding } => Some((binding.clone(), Ty::error_value(name))),
        };
        self.depth += 1;
        if let Some((name, extra_ty)) = extra {
            self.locals.push(Local {
                name,
                ty: extra_ty,
                depth: self.depth,
            });
        }
        let result = match (&arm.expr, &arm.block) {
            (Some(expr), None) if expression => self.eval(expr, Use::Bind),
            (Some(expr), None) => self.eval(expr, Use::Value).map(|_| Ty::never()),
            (None, Some(block)) => self.check_stmts(block).map(|_| Ty::never()),
            _ => Err(GraphemeError::type_error(
                "error[match_arm]: match arm needs an expression or a block".to_string(),
            )),
        };
        self.locals.retain(|local| local.depth < self.depth);
        self.depth -= 1;
        result
    }

    fn ensure_test(&self, ty: &Ty, expr: &SExpr, error_name: &str) -> Result<(), GraphemeError> {
        let included = ty.errors.contains(error_name)
            || matches!(&ty.success, Success::Named(name) if name == error_name && self.cx.errors.contains_key(name));
        if included {
            return Ok(());
        }
        Err(GraphemeError::type_error(format!(
            "error[not_in_type]: {subject} has type {} and does not include {error_name}",
            ty.render(),
            subject = subject(expr),
        )))
    }

    fn require_declared(&self, error_name: &str, what: &str) -> Result<(), GraphemeError> {
        if self.throws.contains(error_name) {
            return Ok(());
        }
        Err(GraphemeError::type_error(format!(
            "error[undeclared_error]: {what}, which '{op}' does not declare in throws",
            op = self.def.name
        )))
    }

    fn expect_output(&self, ty: &Ty) -> Result<(), GraphemeError> {
        let expected = self.cx.result_success(self.def);
        if !assignable(&ty.success, &expected) {
            return Err(GraphemeError::type_error(format!(
                "error[type_mismatch]: expected {}, found {}",
                success_label(&expected),
                ty.render()
            )));
        }
        Ok(())
    }

    fn shadow(&self, name: &str) -> Result<(), GraphemeError> {
        let taken = self.locals.iter().any(|local| local.name == name)
            || self.def.params.iter().any(|param| param.name == name)
            || self.fields.iter().any(|(field, _)| field == name);
        if taken {
            Err(GraphemeError::type_error(format!(
                "error[shadow]: '{name}' is already in scope"
            )))
        } else {
            Ok(())
        }
    }

    fn eval(&mut self, expr: &SExpr, use_: Use) -> Result<Ty, GraphemeError> {
        let ty = self.eval_ty(expr)?;
        match use_ {
            Use::Value if !ty.errors.is_empty() => Err(GraphemeError::type_error(format!(
                "error[unchecked_error]: {place} {how} {ty}; handle it with '?', 'is', or 'match' before using it as {success}",
                place = subject(expr),
                how = if matches!(expr, SExpr::Call { .. } | SExpr::Question(_)) {
                    "returns"
                } else {
                    "has type"
                },
                ty = ty.render(),
                success = success_label(&ty.success),
            ))),
            Use::Value if ty.success == Success::Never => Err(GraphemeError::type_error(
                "error[unreachable_value]: this value cannot occur".to_string(),
            )),
            _ => Ok(ty),
        }
    }

    fn eval_ty(&mut self, expr: &SExpr) -> Result<Ty, GraphemeError> {
        match expr {
            SExpr::Value(value) => self.eval_value(value),
            SExpr::Name(name) => self.lookup(name, None),
            SExpr::Field { base, field } => {
                let ty = self.eval(base, Use::Value)?;
                self.field_type(&ty, field)
            }
            SExpr::Call { module, name, args } => self.eval_call(module.as_deref(), name, args),
            SExpr::Struct { name, fields } => {
                self.check_record(name, fields, false)?;
                Ok(Ty::named(name))
            }
            SExpr::Question(inner) => self.eval_question(inner),
            SExpr::Unary(op, inner) => {
                let ty = self.eval(inner, Use::Value)?;
                unary(*op, &ty)
            }
            SExpr::Binary(op, left, right) => {
                let left = self.eval(left, Use::Value)?;
                let right = self.eval(right, Use::Value)?;
                binary(*op, &left, &right)
            }
            SExpr::List(items) => {
                let mut element = Success::Any;
                for (index, item) in items.iter().enumerate() {
                    let ty = self.eval(item, Use::Value)?;
                    element = if index == 0 {
                        ty.success
                    } else if element == ty.success {
                        element
                    } else {
                        Success::Any
                    };
                }
                Ok(Ty::plain(Success::List(Box::new(element))))
            }
            SExpr::Object(fields) => {
                for (_, value) in fields {
                    self.eval(value, Use::Value)?;
                }
                Ok(Ty::any())
            }
            SExpr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                let cond = self.eval(cond, Use::Value)?;
                if !matches!(cond.success, Success::Bool | Success::Any | Success::Json) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: if condition must be Bool, found {}",
                        cond.render()
                    )));
                }
                let then_ty = self.eval(then_expr, Use::Bind)?;
                let else_ty = self.eval(else_expr, Use::Bind)?;
                Ok(self.merge_types(&[then_ty, else_ty]))
            }
            SExpr::Match { scrutinee, arms } => {
                let ty = self.eval(scrutinee, Use::Scrutinee)?;
                self.check_match(scrutinee, &ty, arms, true)
            }
        }
    }

    fn eval_question(&mut self, inner: &SExpr) -> Result<Ty, GraphemeError> {
        if self.throws.is_empty() {
            return Err(GraphemeError::type_error(
                "error[question_mark]: '?' is only legal inside an op that declares throws"
                    .to_string(),
            ));
        }
        let ty = self.eval(inner, Use::Scrutinee)?;
        if ty.errors.is_empty() {
            return Err(GraphemeError::type_error(format!(
                "error[question_mark]: '?' needs a value of type T | E, but this value is {}",
                ty.render()
            )));
        }
        let missing = ty
            .errors
            .iter()
            .filter(|name| !self.throws.contains(*name))
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(GraphemeError::type_error(format!(
                "error[undeclared_error]: '?' propagates {}, which '{op}' does not declare in throws",
                missing.join(" | "),
                op = self.def.name
            )));
        }
        Ok(Ty::plain(ty.success))
    }

    fn eval_call(
        &mut self,
        module: Option<&str>,
        name: &str,
        args: &[(String, SExpr)],
    ) -> Result<Ty, GraphemeError> {
        match module {
            Some("core") => {
                for (_, arg) in args {
                    self.eval(arg, Use::Value)?;
                }
                Ok(Ty::any())
            }
            Some(_) => {
                for (_, arg) in args {
                    self.eval(arg, Use::Value)?;
                }
                let mut ty = Ty::any();
                ty.errors.insert("CapabilityError".to_string());
                Ok(ty)
            }
            None => {
                let Some(callee) = self.cx.ops.get(name) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_op]: '{name}' is not an op"
                    )));
                };
                self.check_args(name, &callee.params, args)?;
                let mut ty = Ty::plain(self.cx.result_success(callee));
                for thrown in &callee.throws {
                    if let TypeRef::Named(error_name, _) = thrown {
                        ty.errors.insert(error_name.clone());
                    }
                }
                Ok(ty)
            }
        }
    }

    fn check_args(
        &mut self,
        name: &str,
        params: &[HirParam],
        args: &[(String, SExpr)],
    ) -> Result<(), GraphemeError> {
        let mut seen = HashSet::new();
        for (arg_name, expr) in args {
            if !seen.insert(arg_name.clone()) {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_type]: '{name}' argument '{arg_name}' is passed more than once"
                )));
            }
            let Some(param) = params.iter().find(|param| &param.name == arg_name) else {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_arg]: '{name}' has no parameter '{arg_name}'"
                )));
            };
            let ty = self.eval(expr, Use::Value)?;
            if !assignable(&ty.success, &success_of(&param.type_ref)) {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '{name}' parameter '{arg_name}' is {}, found {}",
                    type_label(&param.type_ref),
                    ty.render()
                )));
            }
        }
        for param in params {
            if param.required && !seen.contains(&param.name) {
                return Err(GraphemeError::type_error(format!(
                    "error[missing_arg]: '{name}' is missing parameter '{param}'",
                    param = param.name
                )));
            }
        }
        Ok(())
    }

    fn check_record(
        &mut self,
        name: &str,
        fields: &[(String, SExpr)],
        is_error: bool,
    ) -> Result<(), GraphemeError> {
        let record = if is_error {
            self.cx.errors.get(name)
        } else if let Some(error) = self.cx.errors.get(name) {
            Some(error)
        } else {
            self.cx.structs.get(name)
        };
        let Some(record) = record else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_type]: '{name}' is not a {}",
                if is_error { "error type" } else { "type" }
            )));
        };
        let mut seen = HashSet::new();
        for (field_name, expr) in fields {
            if !seen.insert(field_name.clone()) {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_type]: '{name}.{field_name}' is set more than once"
                )));
            }
            let Some(field) = record.iter().find(|field| &field.name == field_name) else {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_field]: '{name}' has no field '{field_name}'"
                )));
            };
            let expected = success_of(&field.type_ref);
            let ty = self.eval_expected(expr, Use::Value, Some(&expected))?;
            if !assignable(&ty.success, &expected) {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '{name}.{field_name}' is {}, found {}",
                    type_label(&field.type_ref),
                    ty.render()
                )));
            }
        }
        for field in record {
            if !field.optional && !seen.contains(&field.name) {
                return Err(GraphemeError::type_error(format!(
                    "error[missing_field]: '{name}' is missing field '{}'",
                    field.name
                )));
            }
        }
        Ok(())
    }

    fn eval_expected(
        &mut self,
        expr: &SExpr,
        use_: Use,
        expected: Option<&Success>,
    ) -> Result<Ty, GraphemeError> {
        if let (SExpr::Name(name), Some(expected)) = (expr, expected)
            && self.lookup_raw(name).is_none()
            && let Success::Named(enum_name) = expected
            && self
                .cx
                .enums
                .get(enum_name)
                .is_some_and(|members| members.contains(name))
        {
            return Ok(Ty::plain(expected.clone()));
        }
        self.eval(expr, use_)
    }

    fn field_type(&self, ty: &Ty, field: &str) -> Result<Ty, GraphemeError> {
        let Success::Named(name) = &ty.success else {
            return Ok(Ty::any());
        };
        let record = self
            .cx
            .errors
            .get(name)
            .or_else(|| self.cx.structs.get(name));
        let Some(record) = record else {
            return Ok(Ty::any());
        };
        let Some(found) = record.iter().find(|item| item.name == field) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_field]: '{name}' has no field '{field}'"
            )));
        };
        Ok(Ty::plain(success_of(&found.type_ref)))
    }

    fn lookup(&self, name: &str, _expected: Option<&Success>) -> Result<Ty, GraphemeError> {
        self.lookup_raw(name).ok_or_else(|| {
            GraphemeError::type_error(format!("error[unresolved_name]: '{name}' is not in scope"))
        })
    }

    fn lookup_raw(&self, name: &str) -> Option<Ty> {
        if let Some(local) = self.locals.iter().rev().find(|local| local.name == name) {
            return Some(local.ty.clone());
        }
        if let Some(param) = self.def.params.iter().find(|param| param.name == name) {
            return Some(Ty::plain(success_of(&param.type_ref)));
        }
        self.fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, type_ref)| Ty::plain(success_of(type_ref)))
    }

    fn eval_value(&self, value: &Value) -> Result<Ty, GraphemeError> {
        match value {
            Value::Int(_) => Ok(Ty::plain(Success::Int)),
            Value::Float(_) => Ok(Ty::plain(Success::Float)),
            Value::Bool(_) => Ok(Ty::plain(Success::Bool)),
            Value::String(_) => Ok(Ty::plain(Success::Str)),
            Value::Null => Ok(Ty::plain(Success::Null)),
            Value::Variable(path) => self.tag(path),
            Value::Symbol(name) => self.lookup(name, None),
            Value::List(_)
            | Value::Object(_)
            | Value::Expr(_)
            | Value::Path(_)
            | Value::Length(_) => Err(GraphemeError::type_error(
                "error[type_mismatch]: this expression is not supported in a statement body"
                    .to_string(),
            )),
        }
    }

    fn tag(&self, path: &str) -> Result<Ty, GraphemeError> {
        let (root, rest) = path.split_once('.').unwrap_or((path, ""));
        if let Some(binding) = self
            .cx
            .hir
            .tag_bindings
            .iter()
            .find(|binding| binding.handle == root)
        {
            if rest.is_empty() {
                return Ok(Ty::any());
            }
            let field = rest.split('.').next().unwrap_or(rest);
            if rest.contains('.') {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_tag]: '${path}' has more than one field"
                )));
            }
            return binding
                .fields
                .iter()
                .find(|item| item.name == field)
                .map(|item| Ty::plain(success_of(&item.type_ref)))
                .ok_or_else(|| {
                    GraphemeError::type_error(format!(
                        "error[unknown_tag]: '${path}' is not a field of tag '{}'",
                        binding.tag
                    ))
                });
        }
        if !rest.is_empty() {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_tag]: '${path}' is not a tag binding in scope; '$' names ambient tag context, not a parameter or local"
            )));
        }
        let mut found = Vec::new();
        for binding in &self.cx.hir.tag_bindings {
            if let Some(field) = binding.fields.iter().find(|item| item.name == root) {
                found.push(success_of(&field.type_ref));
            }
        }
        match found.as_slice() {
            [ty] => Ok(Ty::plain(ty.clone())),
            [] => Err(GraphemeError::type_error(format!(
                "error[unknown_tag]: '${root}' is not a tag binding in scope; '$' names ambient tag context, not a parameter or local"
            ))),
            _ => Err(GraphemeError::type_error(format!(
                "error[unknown_tag]: '${root}' matches more than one tag binding"
            ))),
        }
    }
}

#[derive(Clone, Copy)]
enum Use {
    Value,
    Bind,
    Scrutinee,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Success {
    Any,
    Json,
    Never,
    Int,
    Float,
    Str,
    Bool,
    Null,
    Named(String),
    List(Box<Success>),
}

#[derive(Clone, Debug)]
struct Ty {
    success: Success,
    errors: BTreeSet<String>,
}

impl Ty {
    fn plain(success: Success) -> Self {
        Self {
            success,
            errors: BTreeSet::new(),
        }
    }

    fn any() -> Self {
        Self::plain(Success::Any)
    }

    fn never() -> Self {
        Self::plain(Success::Never)
    }

    fn named(name: &str) -> Self {
        Self::plain(Success::Named(name.to_string()))
    }

    fn error_value(name: &str) -> Self {
        Self::named(name)
    }

    fn render(&self) -> String {
        let success = success_label(&self.success);
        if self.errors.is_empty() {
            success
        } else if self.success == Success::Never {
            self.errors.iter().cloned().collect::<Vec<_>>().join(" | ")
        } else {
            format!(
                "{success} | {}",
                self.errors.iter().cloned().collect::<Vec<_>>().join(" | ")
            )
        }
    }
}

impl FnCheck<'_> {
    fn merge_types(&self, types: &[Ty]) -> Ty {
        if types.is_empty() {
            return Ty::never();
        }
        let mut errors = BTreeSet::new();
        let mut success: Option<Success> = None;
        for ty in types {
            errors.extend(ty.errors.iter().cloned());
            if let Success::Named(name) = &ty.success
                && self.cx.errors.contains_key(name)
                && types.iter().any(|other| other.success != ty.success)
            {
                errors.insert(name.clone());
                continue;
            }
            match &ty.success {
                Success::Never => {}
                Success::Any | Success::Json => success = Some(ty.success.clone()),
                other => match &success {
                    None => success = Some(other.clone()),
                    Some(current) if current == other => {}
                    Some(Success::Any) | Some(Success::Json) => {}
                    Some(_) => success = Some(Success::Any),
                },
            }
        }
        Ty {
            success: success.unwrap_or(Success::Never),
            errors,
        }
    }
}

fn success_of(type_ref: &TypeRef) -> Success {
    match type_ref {
        TypeRef::Scalar(ScalarKind::String, _) => Success::Str,
        TypeRef::Scalar(ScalarKind::Int, _) => Success::Int,
        TypeRef::Scalar(ScalarKind::Float, _) => Success::Float,
        TypeRef::Scalar(ScalarKind::Bool, _) => Success::Bool,
        TypeRef::Scalar(ScalarKind::Any, _) => Success::Any,
        TypeRef::Scalar(ScalarKind::Json, _) => Success::Json,
        TypeRef::Named(name, _) => Success::Named(name.clone()),
        TypeRef::List(inner, _) => Success::List(Box::new(success_of(inner))),
    }
}

fn success_of_json(value: &serde_json::Value) -> Success {
    match value {
        serde_json::Value::Null => Success::Null,
        serde_json::Value::Bool(_) => Success::Bool,
        serde_json::Value::Number(number) if number.is_f64() => Success::Float,
        serde_json::Value::Number(_) => Success::Int,
        serde_json::Value::String(_) => Success::Str,
        serde_json::Value::Array(_) => Success::List(Box::new(Success::Any)),
        serde_json::Value::Object(_) => Success::Any,
    }
}

fn success_label(success: &Success) -> String {
    match success {
        Success::Any => "Any".to_string(),
        Success::Json => "Json".to_string(),
        Success::Never => "nothing".to_string(),
        Success::Int => "Int".to_string(),
        Success::Float => "Float".to_string(),
        Success::Str => "String".to_string(),
        Success::Bool => "Bool".to_string(),
        Success::Null => "Null".to_string(),
        Success::Named(name) => name.clone(),
        Success::List(inner) => format!("[{}]", success_label(inner)),
    }
}

fn type_label(type_ref: &TypeRef) -> String {
    success_label(&success_of(type_ref))
}

fn assignable(got: &Success, expected: &Success) -> bool {
    match (got, expected) {
        (Success::Any | Success::Json, _) | (_, Success::Any | Success::Json) => true,
        (Success::Never, _) => false,
        (Success::Int, Success::Float) => true,
        (Success::List(left), Success::List(right)) => assignable(left, right),
        (left, right) => left == right,
    }
}

fn narrow(got: &Success, annotation: &TypeRef) -> Result<Success, GraphemeError> {
    let expected = success_of(annotation);
    match got {
        Success::Any | Success::Json => Ok(expected),
        Success::List(inner)
            if matches!(inner.as_ref(), Success::Any | Success::Json)
                && matches!(expected, Success::List(_)) =>
        {
            Ok(expected)
        }
        got if assignable(got, &expected) && flexible_pair(got, &expected) => Ok(expected),
        got if got == &expected => Ok(expected),
        got => Err(GraphemeError::type_error(format!(
            "error[type_mismatch]: expected {}, found {}",
            success_label(&expected),
            success_label(got)
        ))),
    }
}

fn flexible_pair(got: &Success, expected: &Success) -> bool {
    matches!(
        (got, expected),
        (Success::Int, Success::Float) | (Success::Any | Success::Json, _)
    ) || matches!(expected, Success::Any | Success::Json)
}

fn unary(op: UnaryOp, ty: &Ty) -> Result<Ty, GraphemeError> {
    match op {
        UnaryOp::Not => {
            if matches!(ty.success, Success::Bool | Success::Any | Success::Json) {
                Ok(Ty::plain(Success::Bool))
            } else {
                Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '!' expects Bool, found {}",
                    ty.render()
                )))
            }
        }
        UnaryOp::Neg => {
            if matches!(
                ty.success,
                Success::Int | Success::Float | Success::Any | Success::Json
            ) {
                Ok(Ty::plain(ty.success.clone()))
            } else {
                Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '-' expects a number, found {}",
                    ty.render()
                )))
            }
        }
    }
}

fn binary(op: BinaryOp, left: &Ty, right: &Ty) -> Result<Ty, GraphemeError> {
    let flexible = matches!(left.success, Success::Any | Success::Json | Success::Never)
        || matches!(right.success, Success::Any | Success::Json | Success::Never);
    let result = match op {
        BinaryOp::And | BinaryOp::Or => {
            if flexible
                || (matches!(left.success, Success::Bool) && matches!(right.success, Success::Bool))
            {
                Success::Bool
            } else {
                return Err(op_error(op, left, right));
            }
        }
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            Success::Bool
        }
        BinaryOp::Add
            if matches!(left.success, Success::Str | Success::Any | Success::Json)
                && matches!(right.success, Success::Str | Success::Any | Success::Json) =>
        {
            Success::Str
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            match (&left.success, &right.success) {
                (Success::Int, Success::Int) => Success::Int,
                (Success::Int | Success::Float, Success::Int | Success::Float) => Success::Float,
                (Success::Any | Success::Json, _) | (_, Success::Any | Success::Json) => {
                    Success::Any
                }
                _ => return Err(op_error(op, left, right)),
            }
        }
    };
    Ok(Ty::plain(result))
}

fn op_error(op: BinaryOp, left: &Ty, right: &Ty) -> GraphemeError {
    GraphemeError::type_error(format!(
        "error[type_mismatch]: cannot apply '{}' to {} and {}",
        op.as_str(),
        left.render(),
        right.render()
    ))
}

fn subject(expr: &SExpr) -> String {
    match expr {
        SExpr::Name(name) => format!("'{name}'"),
        SExpr::Call { name, module, .. } => match module {
            Some(module) => format!("'{module}.{name}'"),
            None => format!("'{name}'"),
        },
        SExpr::Question(inner) => subject(inner),
        _ => "this value".to_string(),
    }
}

fn fields_of(fields: &[HirStructField], keep_optional: bool) -> Vec<Field> {
    fields
        .iter()
        .map(|field| Field {
            name: field.name.clone(),
            type_ref: field.type_ref.clone(),
            optional: keep_optional && field.optional,
        })
        .collect()
}

fn builtins() -> HashMap<String, Vec<Field>> {
    let string = TypeRef::Scalar(ScalarKind::String, false);
    let status = TypeRef::Named("CapabilityStatus".to_string(), false);
    HashMap::from([
        (
            "CapabilityError".to_string(),
            vec![
                Field {
                    name: "module".to_string(),
                    type_ref: string.clone(),
                    optional: false,
                },
                Field {
                    name: "op".to_string(),
                    type_ref: string.clone(),
                    optional: false,
                },
                Field {
                    name: "status".to_string(),
                    type_ref: status,
                    optional: false,
                },
                Field {
                    name: "message".to_string(),
                    type_ref: string.clone(),
                    optional: false,
                },
            ],
        ),
        (
            "Timeout".to_string(),
            vec![Field {
                name: "message".to_string(),
                type_ref: string,
                optional: false,
            }],
        ),
    ])
}
