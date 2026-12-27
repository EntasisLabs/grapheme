//! RFC-0010 Parametric Generics v1:
//! - Definition-site bound & arity validation (`Eq`, `Ord`, `Key`)
//! - Structural type-argument inference (calls, struct literals, enum variants, `match` patterns, `test` blocks)
//! - Instantiation-site bound verification and RFC-0009 `ref` quarantine enforcement
//! - Fixed-point monomorphization into concrete HIR structs, `ref struct`s, enums, and executables

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::ast::{
    BinaryOp, Cond, Definition, EnumVariantDef, EnumVariantKind, ForBinding, ForIterable, MatchArm,
    MatchPattern, Program, SExpr, ScalarKind, Stmt, StructFieldDef, TestDef, TestExpr, TestRunCall,
    TestStmt, TypeBound, TypeParam, TypeRef, UnaryOp, Value,
};
use crate::error::GraphemeError;
use crate::hir::{HirEnumDef, HirExecutable, HirProgram, HirStructDef, HirStructField};
use crate::types::{Type, type_ref_label};

const MAX_MONO_DEPTH: usize = 64;
const MAX_MONO_ITEMS: usize = 1024;

/// Canonical mangled identifier for a concrete generic instantiation (e.g. `Result__Int__String`).
pub fn mangle_name(base: &str, args: &[TypeRef]) -> String {
    if args.is_empty() {
        return base.to_string();
    }
    let parts: Vec<String> = args.iter().map(mangle_type_atom).collect();
    format!("{base}__{}", parts.join("__"))
}

fn mangle_type_atom(ty: &TypeRef) -> String {
    match ty {
        TypeRef::Scalar(k) => k.as_str().to_string(),
        TypeRef::Named(n) => n.replace("::", "_"),
        TypeRef::Generic { name, args } => {
            let inner: Vec<String> = args.iter().map(mangle_type_atom).collect();
            format!("{}_Of_{}", name.replace("::", "_"), inner.join("_And_"))
        }
        TypeRef::List(inner) => format!("List_Of_{}", mangle_type_atom(inner)),
        TypeRef::Optional(inner) => format!("Opt_{}", mangle_type_atom(inner)),
        TypeRef::Ref(inner) => format!("Ref_{}", mangle_type_atom(inner)),
        TypeRef::Set(inner) => format!("Set_Of_{}", mangle_type_atom(inner)),
        TypeRef::Id(inner) => format!("Id_Of_{}", mangle_type_atom(inner)),
        TypeRef::Map(k, v) => format!("Map_Of_{}_To_{}", mangle_type_atom(k), mangle_type_atom(v)),
        TypeRef::Tuple(elems) => {
            let inner: Vec<String> = elems.iter().map(mangle_type_atom).collect();
            format!("Tuple{}_{}", elems.len(), inner.join("_And_"))
        }
    }
}

fn bind_method_args(
    method_name: &str,
    params: &[crate::hir::HirParam],
    args: &[(Option<String>, SExpr)],
    out: &mut Vec<(String, SExpr)>,
) -> Result<(), GraphemeError> {
    if args.len() > params.len() {
        return Err(GraphemeError::type_error(format!(
            "error[wrong_arity]: method '{method_name}' expects at most {} argument(s), found {}",
            params.len(),
            args.len()
        )));
    }
    let any_named = args.iter().any(|(n, _)| n.is_some());
    let any_pos = args.iter().any(|(n, _)| n.is_none());
    if any_named && any_pos {
        return Err(GraphemeError::type_error(format!(
            "error[invalid_call]: method '{method_name}' cannot mix positional and named arguments"
        )));
    }
    if any_named {
        for (name_opt, expr) in args {
            let pname = name_opt.as_ref().unwrap();
            if !params.iter().any(|p| p.name == *pname) {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_arg]: method '{method_name}' has no parameter named '{pname}'"
                )));
            }
            out.push((pname.clone(), expr.clone()));
        }
    } else {
        let required_count = params.iter().filter(|p| p.required).count();
        if args.len() < required_count {
            return Err(GraphemeError::type_error(format!(
                "error[wrong_arity]: method '{method_name}' expects at least {required_count} argument(s), found {}",
                args.len()
            )));
        }
        for (param, (_, expr)) in params.iter().zip(args.iter()) {
            out.push((param.name.clone(), expr.clone()));
        }
    }
    Ok(())
}

/// Substitute type parameters in a [`TypeRef`].
pub fn subst_type_ref(ty: &TypeRef, subst: &HashMap<String, TypeRef>) -> TypeRef {
    match ty {
        TypeRef::Named(name) => subst
            .get(name)
            .cloned()
            .unwrap_or_else(|| TypeRef::Named(name.clone())),
        TypeRef::Generic { name, args } => TypeRef::Generic {
            name: name.clone(),
            args: args.iter().map(|a| subst_type_ref(a, subst)).collect(),
        },
        TypeRef::List(inner) => TypeRef::List(Box::new(subst_type_ref(inner, subst))),
        TypeRef::Map(k, v) => TypeRef::Map(
            Box::new(subst_type_ref(k, subst)),
            Box::new(subst_type_ref(v, subst)),
        ),
        TypeRef::Set(inner) => TypeRef::Set(Box::new(subst_type_ref(inner, subst))),
        TypeRef::Id(inner) => TypeRef::Id(Box::new(subst_type_ref(inner, subst))),
        TypeRef::Tuple(elems) => {
            TypeRef::Tuple(elems.iter().map(|e| subst_type_ref(e, subst)).collect())
        }
        TypeRef::Optional(inner) => {
            let sub = subst_type_ref(inner, subst);
            match sub {
                TypeRef::Optional(_) | TypeRef::Scalar(ScalarKind::None) => sub,
                other => TypeRef::Optional(Box::new(other)),
            }
        }
        TypeRef::Ref(inner) => TypeRef::Ref(Box::new(subst_type_ref(inner, subst))),
        TypeRef::Scalar(s) => TypeRef::Scalar(*s),
    }
}

/// Structurally unify `pattern` (containing type parameters in `param_names`) against `concrete`.
fn unify_type_ref(
    pattern: &TypeRef,
    concrete: &TypeRef,
    param_names: &HashSet<&str>,
    subst: &mut HashMap<String, TypeRef>,
) {
    if matches!(
        concrete,
        TypeRef::Scalar(ScalarKind::Any | ScalarKind::None)
    ) {
        // `None` or `Any` alone cannot pin down an unconstrained type parameter.
        return;
    }
    match pattern {
        TypeRef::Named(name) if param_names.contains(name.as_str()) => match subst.get(name) {
            None => {
                subst.insert(name.clone(), concrete.clone());
            }
            Some(TypeRef::Scalar(ScalarKind::Int))
                if matches!(concrete, TypeRef::Scalar(ScalarKind::Float)) =>
            {
                subst.insert(name.clone(), concrete.clone());
            }
            Some(TypeRef::Scalar(ScalarKind::Any)) => {
                subst.insert(name.clone(), concrete.clone());
            }
            _ => {}
        },
        TypeRef::Ref(p_inner) => {
            let c_inner = match concrete {
                TypeRef::Ref(inner) => inner.as_ref(),
                other => other,
            };
            unify_type_ref(p_inner, c_inner, param_names, subst);
        }
        TypeRef::Optional(p_inner) => {
            let c_inner = match concrete {
                TypeRef::Optional(inner) => inner.as_ref(),
                other => other,
            };
            unify_type_ref(p_inner, c_inner, param_names, subst);
        }
        TypeRef::List(p_inner) => {
            if let TypeRef::List(c_inner) = concrete {
                unify_type_ref(p_inner, c_inner, param_names, subst);
            }
        }
        TypeRef::Set(p_inner) => {
            if let TypeRef::Set(c_inner) = concrete {
                unify_type_ref(p_inner, c_inner, param_names, subst);
            }
        }
        TypeRef::Id(p_inner) => {
            if let TypeRef::Id(c_inner) = concrete {
                unify_type_ref(p_inner, c_inner, param_names, subst);
            }
        }
        TypeRef::Map(pk, pv) => {
            if let TypeRef::Map(ck, cv) = concrete {
                unify_type_ref(pk, ck, param_names, subst);
                unify_type_ref(pv, cv, param_names, subst);
            }
        }
        TypeRef::Tuple(pe) => {
            if let TypeRef::Tuple(ce) = concrete
                && pe.len() == ce.len()
            {
                for (p, c) in pe.iter().zip(ce.iter()) {
                    unify_type_ref(p, c, param_names, subst);
                }
            }
        }
        TypeRef::Generic { name: pn, args: pa } => {
            if let TypeRef::Generic { name: cn, args: ca } = concrete
                && pn == cn
                && pa.len() == ca.len()
            {
                for (p, c) in pa.iter().zip(ca.iter()) {
                    unify_type_ref(p, c, param_names, subst);
                }
            }
        }
        _ => {}
    }
}

/// Validate all generic definitions (bounds, arity, definition-site constraints) and
/// monomorphize all reachable concrete instantiations in `hir` (and `test` calls in `ast`).
///
/// Returns `true` if the program contained any generic templates.
pub fn check_and_monomorphize(
    ast: &mut Program,
    hir: &mut HirProgram,
    contracts: &mut crate::contracts::ContractRegistry,
) -> Result<bool, GraphemeError> {
    let has_generics = hir.struct_defs.iter().any(|s| !s.type_params.is_empty())
        || hir.enum_defs.iter().any(|e| !e.type_params.is_empty())
        || hir
            .executable_defs
            .iter()
            .any(|f| !f.type_params.is_empty());

    if !has_generics && !contracts.active {
        // Still reject bogus generic type arguments applied to non-generic types/calls!
        reject_stray_generic_uses(ast, hir)?;
        return Ok(false);
    }

    let mut mono = Monomorphizer::new(hir, contracts)?;
    mono.validate_generic_definitions()?;
    mono.run(ast, hir)?;
    Ok(has_generics)
}

fn reject_stray_generic_uses(ast: &Program, hir: &HirProgram) -> Result<(), GraphemeError> {
    for s in &hir.struct_defs {
        for f in &s.fields {
            reject_generic_type_ref(&f.type_ref)?;
        }
    }
    for e in &hir.enum_defs {
        for v in &e.variants {
            match &v.kind {
                EnumVariantKind::Unit => {}
                EnumVariantKind::Tuple(ts) => {
                    for t in ts {
                        reject_generic_type_ref(t)?;
                    }
                }
                EnumVariantKind::Record(fs) => {
                    for f in fs {
                        reject_generic_type_ref(&f.type_ref)?;
                    }
                }
            }
        }
    }
    for f in &hir.executable_defs {
        for p in &f.params {
            reject_generic_type_ref(&p.type_ref)?;
        }
        if let Some(t) = &f.input_type {
            reject_generic_type_ref(t)?;
        }
        if let Some(t) = &f.output_type {
            reject_generic_type_ref(t)?;
        }
        reject_generic_in_stmts(&f.statements)?;
    }
    for def in &ast.definitions {
        if let Definition::Test(t) = def {
            reject_generic_in_test_stmts(&t.body)?;
        }
    }
    Ok(())
}

fn reject_generic_type_ref(ty: &TypeRef) -> Result<(), GraphemeError> {
    match ty {
        TypeRef::Generic { name, .. } => Err(GraphemeError::type_error(format!(
            "error[wrong_type_arity]: type '{name}' is not generic and takes 0 type arguments"
        ))),
        TypeRef::List(i)
        | TypeRef::Set(i)
        | TypeRef::Id(i)
        | TypeRef::Optional(i)
        | TypeRef::Ref(i) => reject_generic_type_ref(i),
        TypeRef::Map(k, v) => {
            reject_generic_type_ref(k)?;
            reject_generic_type_ref(v)
        }
        TypeRef::Tuple(es) => {
            for e in es {
                reject_generic_type_ref(e)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn reject_generic_in_stmts(stmts: &[Stmt]) -> Result<(), GraphemeError> {
    for stmt in stmts {
        match stmt {
            Stmt::Let { ty, expr, .. } | Stmt::LetTuple { ty, expr, .. } => {
                if let Some(t) = ty {
                    reject_generic_type_ref(t)?;
                }
                reject_generic_in_sexpr(expr)?;
            }
            Stmt::Assign { expr, .. } | Stmt::Expr { expr, .. } => reject_generic_in_sexpr(expr)?,
            Stmt::Return { expr, .. } => {
                if let Some(e) = expr {
                    reject_generic_in_sexpr(e)?;
                }
            }
            Stmt::While {
                cond, max, body, ..
            } => {
                if let Some(m) = max {
                    reject_generic_in_sexpr(m)?;
                }
                reject_generic_in_sexpr(cond)?;
                reject_generic_in_stmts(body)?;
            }
            Stmt::Loop { max, body, .. } => {
                if let Some(m) = max {
                    reject_generic_in_sexpr(m)?;
                }
                reject_generic_in_stmts(body)?;
            }
            Stmt::For { iterable, body, .. } => {
                match iterable {
                    ForIterable::Collection(e) => reject_generic_in_sexpr(e)?,
                    ForIterable::Range { start, end, .. } => {
                        reject_generic_in_sexpr(start)?;
                        reject_generic_in_sexpr(end)?;
                    }
                }
                reject_generic_in_stmts(body)?;
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                match cond {
                    Cond::Expr(e) | Cond::Is { expr: e, .. } | Cond::IsNone { expr: e } => {
                        reject_generic_in_sexpr(e)?;
                    }
                }
                reject_generic_in_stmts(then_body)?;
                if let Some(eb) = else_body {
                    reject_generic_in_stmts(eb)?;
                }
            }
            Stmt::Match {
                scrutinee, arms, ..
            } => {
                reject_generic_in_sexpr(scrutinee)?;
                for arm in arms {
                    if let Some(e) = &arm.expr {
                        reject_generic_in_sexpr(e)?;
                    }
                    if let Some(b) = &arm.block {
                        reject_generic_in_stmts(b)?;
                    }
                }
            }
            Stmt::Fail { fields, .. } => {
                for (_, e) in fields {
                    reject_generic_in_sexpr(e)?;
                }
            }
            Stmt::Assert { cond, .. } => reject_generic_in_sexpr(cond)?,
        }
    }
    Ok(())
}

fn reject_generic_in_sexpr(expr: &SExpr) -> Result<(), GraphemeError> {
    match expr {
        SExpr::Call {
            name,
            type_args,
            args,
            ..
        } => {
            if !type_args.is_empty() {
                return Err(GraphemeError::type_error(format!(
                    "error[wrong_type_arity]: '{name}' is not generic and takes 0 type arguments"
                )));
            }
            for (_, a) in args {
                reject_generic_in_sexpr(a)?;
            }
            Ok(())
        }
        SExpr::Struct {
            name,
            type_args,
            fields,
        } => {
            if !type_args.is_empty() {
                return Err(GraphemeError::type_error(format!(
                    "error[wrong_type_arity]: '{name}' is not generic and takes 0 type arguments"
                )));
            }
            for (_, v) in fields {
                reject_generic_in_sexpr(v)?;
            }
            Ok(())
        }
        SExpr::VariantUnit {
            enum_name,
            type_args,
            ..
        } if !type_args.is_empty() => Err(GraphemeError::type_error(format!(
            "error[wrong_type_arity]: enum '{enum_name}' is not generic and takes 0 type arguments"
        ))),
        SExpr::VariantTuple {
            enum_name,
            type_args,
            args,
            ..
        } => {
            if !type_args.is_empty() {
                return Err(GraphemeError::type_error(format!(
                    "error[wrong_type_arity]: enum '{enum_name}' is not generic and takes 0 type arguments"
                )));
            }
            for a in args {
                reject_generic_in_sexpr(a)?;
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
        | SExpr::MutArg(base) => reject_generic_in_sexpr(base),
        SExpr::Pipe { left, right } => {
            reject_generic_in_sexpr(left)?;
            reject_generic_in_sexpr(right)
        }
        SExpr::Binary(_, l, r) => {
            reject_generic_in_sexpr(l)?;
            reject_generic_in_sexpr(r)
        }
        SExpr::List(items) | SExpr::Tuple(items) | SExpr::Set { items, .. } => {
            for e in items {
                reject_generic_in_sexpr(e)?;
            }
            Ok(())
        }
        SExpr::Object(fields) => {
            for (_, v) in fields {
                reject_generic_in_sexpr(v)?;
            }
            Ok(())
        }
        SExpr::Map { entries, .. } => {
            for (k, v) in entries {
                reject_generic_in_sexpr(k)?;
                reject_generic_in_sexpr(v)?;
            }
            Ok(())
        }
        SExpr::MethodCall { receiver, args, .. } => {
            reject_generic_in_sexpr(receiver)?;
            for (_, a) in args {
                reject_generic_in_sexpr(a)?;
            }
            Ok(())
        }
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            reject_generic_in_sexpr(cond)?;
            reject_generic_in_sexpr(then_expr)?;
            reject_generic_in_sexpr(else_expr)
        }
        SExpr::Match { scrutinee, arms } => {
            reject_generic_in_sexpr(scrutinee)?;
            for arm in arms {
                if let Some(e) = &arm.expr {
                    reject_generic_in_sexpr(e)?;
                }
                if let Some(b) = &arm.block {
                    reject_generic_in_stmts(b)?;
                }
            }
            Ok(())
        }
        SExpr::Value(_) | SExpr::Name(_) | SExpr::VariantUnit { .. } => Ok(()),
    }
}

fn reject_generic_in_test_stmts(stmts: &[TestStmt]) -> Result<(), GraphemeError> {
    for s in stmts {
        match s {
            TestStmt::Let {
                run_call: Some(call),
                ..
            }
            | TestStmt::Run { call, .. }
                if !call.type_args.is_empty() =>
            {
                return Err(GraphemeError::type_error(format!(
                    "error[wrong_type_arity]: '{}' is not generic and takes 0 type arguments",
                    call.target.as_deref().unwrap_or("<target>")
                )));
            }
            TestStmt::Forall { body, .. } | TestStmt::Fuzz { body, .. } => {
                reject_generic_in_test_stmts(body)?;
            }
            _ => {}
        }
    }
    Ok(())
}

// ── Monomorphizer ─────────────────────────────────────────────

struct Monomorphizer<'a> {
    contracts: &'a mut crate::contracts::ContractRegistry,
    pending_proofs: Vec<Definition>,

    generic_structs: BTreeMap<String, HirStructDef>,
    generic_enums: BTreeMap<String, HirEnumDef>,
    generic_execs: BTreeMap<String, HirExecutable>,

    concrete_structs: BTreeMap<String, HirStructDef>,
    concrete_enums: BTreeMap<String, HirEnumDef>,
    concrete_execs: BTreeMap<String, HirExecutable>,

    /// Maps mangled struct/enum name -> `(original_generic_name, concrete_args)` for match & inference.
    origin_map: HashMap<String, (String, Vec<TypeRef>)>,

    /// All known `ref struct` names (both generic templates and concrete/monomorphized structs).
    ref_structs: HashSet<String>,

    /// Pending monomorphized executables whose bodies need rewriting & specialization discovery.
    exec_queue: VecDeque<(String, usize)>,
    total_specializations: usize,
}

impl<'a> Monomorphizer<'a> {
    fn new(
        hir: &HirProgram,
        contracts: &'a mut crate::contracts::ContractRegistry,
    ) -> Result<Self, GraphemeError> {
        let mut generic_structs = BTreeMap::new();
        let mut concrete_structs = BTreeMap::new();
        let mut ref_structs = HashSet::new();

        for s in &hir.struct_defs {
            if s.is_ref {
                ref_structs.insert(s.name.clone());
            }
            if s.type_params.is_empty() {
                concrete_structs.insert(s.name.clone(), s.clone());
            } else {
                generic_structs.insert(s.name.clone(), s.clone());
            }
        }

        let mut generic_enums = BTreeMap::new();
        let mut concrete_enums = BTreeMap::new();
        for e in &hir.enum_defs {
            if e.type_params.is_empty() {
                concrete_enums.insert(e.name.clone(), e.clone());
            } else {
                generic_enums.insert(e.name.clone(), e.clone());
            }
        }

        let mut generic_execs = BTreeMap::new();
        let mut concrete_execs = BTreeMap::new();
        for f in &hir.executable_defs {
            if f.type_params.is_empty() {
                concrete_execs.insert(f.name.clone(), f.clone());
            } else {
                generic_execs.insert(f.name.clone(), f.clone());
            }
        }

        Ok(Self {
            contracts,
            pending_proofs: Vec::new(),
            generic_structs,
            generic_enums,
            generic_execs,
            concrete_structs,
            concrete_enums,
            concrete_execs,
            origin_map: HashMap::new(),
            ref_structs,
            exec_queue: VecDeque::new(),
            total_specializations: 0,
        })
    }

    // ── Phase 1: Definition-site generic validation ───────────

    fn validate_type_param_bounds(
        &self,
        params: &[TypeParam],
        ctx: &str,
    ) -> Result<(), GraphemeError> {
        for tp in params {
            for b in &tp.bounds {
                if !self.contracts.is_known_bound(b) {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_type_bound]: in {ctx}, unknown type bound '{}' on type parameter '{}'; use built-in Eq, Ord, Key or a declared contract",
                        b.as_str(),
                        tp.name
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate_generic_definitions(&self) -> Result<(), GraphemeError> {
        for s in self.generic_structs.values() {
            let ctx = format!("struct '{}'", s.name);
            self.validate_type_param_bounds(&s.type_params, &ctx)?;
            let scope = type_param_scope(&s.type_params);
            for f in &s.fields {
                self.validate_type_ref_in_scope(&f.type_ref, &scope, &ctx)?;
            }
        }
        for e in self.generic_enums.values() {
            let ectx = format!("enum '{}'", e.name);
            self.validate_type_param_bounds(&e.type_params, &ectx)?;
            let scope = type_param_scope(&e.type_params);
            for v in &e.variants {
                let ctx = format!("enum '{}::{}'", e.name, v.name);
                match &v.kind {
                    EnumVariantKind::Unit => {}
                    EnumVariantKind::Tuple(elems) => {
                        for el in elems {
                            self.validate_type_ref_in_scope(el, &scope, &ctx)?;
                        }
                    }
                    EnumVariantKind::Record(fields) => {
                        for f in fields {
                            self.validate_type_ref_in_scope(&f.type_ref, &scope, &ctx)?;
                        }
                    }
                }
            }
        }
        for f in self.generic_execs.values() {
            let ctx = format!("operation '{}'", f.name);
            self.validate_type_param_bounds(&f.type_params, &ctx)?;
            let scope = type_param_scope(&f.type_params);
            for p in &f.params {
                self.validate_type_ref_in_scope(&p.type_ref, &scope, &ctx)?;
            }
            if let Some(inp) = &f.input_type {
                self.validate_type_ref_in_scope(inp, &scope, &ctx)?;
            }
            if let Some(out) = &f.output_type {
                self.validate_type_ref_in_scope(out, &scope, &ctx)?;
            }
            self.validate_generic_body_bounds(f, &scope)?;
        }
        Ok(())
    }

    fn validate_type_ref_in_scope(
        &self,
        ty: &TypeRef,
        scope: &HashMap<String, Vec<TypeBound>>,
        ctx: &str,
    ) -> Result<(), GraphemeError> {
        match ty {
            TypeRef::Id(entity) => self.validate_type_ref_in_scope(entity, scope, ctx),
            TypeRef::Map(k, v) => {
                self.require_type_satisfies_in_scope(k, &TypeBound::Key, scope, ctx, "Map key")?;
                self.validate_type_ref_in_scope(k, scope, ctx)?;
                self.validate_type_ref_in_scope(v, scope, ctx)
            }
            TypeRef::Set(elem) => {
                self.require_type_satisfies_in_scope(
                    elem,
                    &TypeBound::Key,
                    scope,
                    ctx,
                    "Set element",
                )?;
                self.validate_type_ref_in_scope(elem, scope, ctx)
            }
            TypeRef::Generic { name, args } => {
                let expected_params = self
                    .generic_structs
                    .get(name)
                    .map(|s| &s.type_params)
                    .or_else(|| self.generic_enums.get(name).map(|e| &e.type_params));
                let Some(tparams) = expected_params else {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: {ctx} applies type arguments to non-generic type '{name}'"
                    )));
                };
                if args.len() != tparams.len() {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: generic type '{name}' expects {} type argument(s), found {}",
                        tparams.len(),
                        args.len()
                    )));
                }
                for (arg, tp) in args.iter().zip(tparams.iter()) {
                    self.validate_type_ref_in_scope(arg, scope, ctx)?;
                    if self.type_ref_contains_ref(arg) {
                        return Err(GraphemeError::type_error(format!(
                            "error[ref_type_arg]: borrowed type '{}' cannot be used as type argument for owned type parameter '{}'",
                            type_ref_label(arg),
                            tp.name
                        )));
                    }
                    for bound in &tp.bounds {
                        self.require_type_satisfies_in_scope(
                            arg,
                            bound,
                            scope,
                            ctx,
                            &format!("type parameter '{}' of '{}'", tp.name, name),
                        )?;
                    }
                }
                Ok(())
            }
            TypeRef::Named(name) => {
                if self.generic_structs.contains_key(name) || self.generic_enums.contains_key(name)
                {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: {ctx} references generic type '{name}' without type arguments"
                    )));
                }
                Ok(())
            }
            TypeRef::List(i) | TypeRef::Optional(i) | TypeRef::Ref(i) => {
                self.validate_type_ref_in_scope(i, scope, ctx)
            }
            TypeRef::Tuple(es) => {
                for e in es {
                    self.validate_type_ref_in_scope(e, scope, ctx)?;
                }
                Ok(())
            }
            TypeRef::Scalar(_) => Ok(()),
        }
    }

    fn require_type_satisfies_in_scope(
        &self,
        ty: &TypeRef,
        bound: &TypeBound,
        scope: &HashMap<String, Vec<TypeBound>>,
        ctx: &str,
        reason: &str,
    ) -> Result<(), GraphemeError> {
        if let TypeRef::Named(name) = ty
            && let Some(declared) = scope.get(name)
        {
            if !self.contracts.bounds_imply(declared, bound) {
                return Err(GraphemeError::type_error(format!(
                    "error[missing_type_bound]: in {ctx}, type parameter '{name}' must declare bound '{}' to be used as {reason}",
                    bound.as_str()
                )));
            }
            return Ok(());
        }
        // If `ty` mentions no type params, check concrete bound immediately.
        if !type_ref_uses_params(ty, scope) {
            self.check_concrete_bound(ty, bound, ctx, reason)?;
        }
        Ok(())
    }

    fn validate_generic_body_bounds(
        &self,
        def: &HirExecutable,
        scope: &HashMap<String, Vec<TypeBound>>,
    ) -> Result<(), GraphemeError> {
        let mut env: HashMap<String, TypeRef> = HashMap::new();
        for p in &def.params {
            env.insert(p.name.clone(), p.type_ref.clone());
        }
        self.check_stmts_bounds(&def.statements, &mut env, scope, &def.name)
    }

    fn check_stmts_bounds(
        &self,
        stmts: &[Stmt],
        env: &mut HashMap<String, TypeRef>,
        scope: &HashMap<String, Vec<TypeBound>>,
        fn_name: &str,
    ) -> Result<(), GraphemeError> {
        let ctx = format!("operation '{fn_name}'");
        for stmt in stmts {
            match stmt {
                Stmt::Let { name, ty, expr, .. } => {
                    if let Some(t) = ty {
                        self.validate_type_ref_in_scope(t, scope, &ctx)?;
                    }
                    let inferred = self.check_sexpr_bounds(expr, env, scope, fn_name)?;
                    let bound_ty = ty.clone().unwrap_or(inferred);
                    env.insert(name.clone(), bound_ty);
                }
                Stmt::LetTuple {
                    names, ty, expr, ..
                } => {
                    if let Some(t) = ty {
                        self.validate_type_ref_in_scope(t, scope, &ctx)?;
                    }
                    let inferred = self.check_sexpr_bounds(expr, env, scope, fn_name)?;
                    let tup_ty = ty.clone().unwrap_or(inferred);
                    if let TypeRef::Tuple(elems) = tup_ty {
                        for (n, e) in names.iter().zip(elems) {
                            if n != "_" {
                                env.insert(n.clone(), e);
                            }
                        }
                    }
                }
                Stmt::Assign { expr, .. } | Stmt::Expr { expr, .. } => {
                    self.check_sexpr_bounds(expr, env, scope, fn_name)?;
                }
                Stmt::Return { expr, .. } => {
                    if let Some(e) = expr {
                        self.check_sexpr_bounds(e, env, scope, fn_name)?;
                    }
                }
                Stmt::While {
                    cond, max, body, ..
                } => {
                    if let Some(m) = max {
                        self.check_sexpr_bounds(m, env, scope, fn_name)?;
                    }
                    self.check_sexpr_bounds(cond, env, scope, fn_name)?;
                    let mut inner = env.clone();
                    self.check_stmts_bounds(body, &mut inner, scope, fn_name)?;
                }
                Stmt::Loop { max, body, .. } => {
                    if let Some(m) = max {
                        self.check_sexpr_bounds(m, env, scope, fn_name)?;
                    }
                    let mut inner = env.clone();
                    self.check_stmts_bounds(body, &mut inner, scope, fn_name)?;
                }
                Stmt::For {
                    binding,
                    iterable,
                    body,
                    ..
                } => {
                    let elem_ty = match iterable {
                        ForIterable::Collection(e) => {
                            let iter_ty = self.check_sexpr_bounds(e, env, scope, fn_name)?;
                            for_element_type(&iter_ty)
                        }
                        ForIterable::Range { start, end, .. } => {
                            self.check_sexpr_bounds(start, env, scope, fn_name)?;
                            self.check_sexpr_bounds(end, env, scope, fn_name)?;
                            TypeRef::Scalar(ScalarKind::Int)
                        }
                    };
                    let mut inner = env.clone();
                    bind_for_vars(binding, &elem_ty, &mut inner);
                    self.check_stmts_bounds(body, &mut inner, scope, fn_name)?;
                }
                Stmt::Break { .. } | Stmt::Continue { .. } => {}
                Stmt::If {
                    cond,
                    then_body,
                    else_body,
                    ..
                } => {
                    let mut then_env = env.clone();
                    let mut else_env = env.clone();
                    match cond {
                        Cond::Expr(e) => {
                            self.check_sexpr_bounds(e, env, scope, fn_name)?;
                        }
                        Cond::IsNone { expr } => {
                            self.check_sexpr_bounds(expr, env, scope, fn_name)?;
                            if let SExpr::Name(n) = expr
                                && let Some(TypeRef::Optional(inner)) = else_env.get(n).cloned()
                            {
                                else_env.insert(n.clone(), *inner);
                            }
                        }
                        Cond::Is { expr, .. } => {
                            self.check_sexpr_bounds(expr, env, scope, fn_name)?;
                        }
                    }
                    self.check_stmts_bounds(then_body, &mut then_env, scope, fn_name)?;
                    if let Some(eb) = else_body {
                        self.check_stmts_bounds(eb, &mut else_env, scope, fn_name)?;
                    }
                }
                Stmt::Match {
                    scrutinee, arms, ..
                } => {
                    let scr_ty = self.check_sexpr_bounds(scrutinee, env, scope, fn_name)?;
                    for arm in arms {
                        let mut arm_env = env.clone();
                        self.bind_pattern_types(&arm.pattern, &scr_ty, &mut arm_env);
                        if let Some(e) = &arm.expr {
                            self.check_sexpr_bounds(e, &arm_env, scope, fn_name)?;
                        }
                        if let Some(b) = &arm.block {
                            self.check_stmts_bounds(b, &mut arm_env, scope, fn_name)?;
                        }
                    }
                }
                Stmt::Fail { fields, .. } => {
                    for (_, e) in fields {
                        self.check_sexpr_bounds(e, env, scope, fn_name)?;
                    }
                }
                Stmt::Assert { cond, .. } => {
                    self.check_sexpr_bounds(cond, env, scope, fn_name)?;
                }
            }
        }
        Ok(())
    }

    fn check_sexpr_bounds(
        &self,
        expr: &SExpr,
        env: &HashMap<String, TypeRef>,
        scope: &HashMap<String, Vec<TypeBound>>,
        fn_name: &str,
    ) -> Result<TypeRef, GraphemeError> {
        let ctx = format!("operation '{fn_name}'");
        match expr {
            SExpr::Value(v) => Ok(infer_plain_value_type(v)),
            SExpr::Name(n) => Ok(env
                .get(n)
                .cloned()
                .unwrap_or(TypeRef::Scalar(ScalarKind::Any))),
            SExpr::Field { base, field } => {
                let bty = self.check_sexpr_bounds(base, env, scope, fn_name)?;
                Ok(self.field_type_of(&bty, field))
            }
            SExpr::TupleIndex { tuple, index } => {
                let tty = self.check_sexpr_bounds(tuple, env, scope, fn_name)?;
                let unwrapped = unwrap_ref_and_opt(&tty);
                if let TypeRef::Tuple(elems) = unwrapped
                    && let Some(el) = elems.get(*index)
                {
                    return Ok(el.clone());
                }
                Ok(TypeRef::Scalar(ScalarKind::Any))
            }
            SExpr::Binary(op, l, r) => {
                let lt = self.check_sexpr_bounds(l, env, scope, fn_name)?;
                let rt = self.check_sexpr_bounds(r, env, scope, fn_name)?;
                match op {
                    BinaryOp::Eq | BinaryOp::Ne => {
                        for operand in [&lt, &rt] {
                            let bare = unwrap_ref_and_opt(operand);
                            if let TypeRef::Named(tp) = bare
                                && let Some(declared) = scope.get(tp)
                                && !self.contracts.bounds_imply(declared, &TypeBound::Eq)
                            {
                                return Err(GraphemeError::type_error(format!(
                                    "error[missing_type_bound]: in {ctx}, operator '{}' requires type parameter '{tp}' to satisfy bound 'Eq'",
                                    op.as_str()
                                )));
                            }
                        }
                        Ok(TypeRef::Scalar(ScalarKind::Bool))
                    }
                    BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                        for operand in [&lt, &rt] {
                            let bare = unwrap_ref_and_opt(operand);
                            if let TypeRef::Named(tp) = bare
                                && let Some(declared) = scope.get(tp)
                                && !self.contracts.bounds_imply(declared, &TypeBound::Ord)
                            {
                                return Err(GraphemeError::type_error(format!(
                                    "error[missing_type_bound]: in {ctx}, operator '{}' requires type parameter '{tp}' to satisfy bound 'Ord'",
                                    op.as_str()
                                )));
                            }
                        }
                        Ok(TypeRef::Scalar(ScalarKind::Bool))
                    }
                    BinaryOp::And | BinaryOp::Or => Ok(TypeRef::Scalar(ScalarKind::Bool)),
                    BinaryOp::Coalesce => Ok(match lt {
                        TypeRef::Optional(inner) => *inner,
                        _ => rt,
                    }),
                    _ => Ok(lt),
                }
            }
            SExpr::Unary(op, inner) => {
                let it = self.check_sexpr_bounds(inner, env, scope, fn_name)?;
                match op {
                    UnaryOp::Not => Ok(TypeRef::Scalar(ScalarKind::Bool)),
                    UnaryOp::Neg | UnaryOp::BitNot => Ok(it),
                }
            }
            SExpr::Cast { expr, target_ty } => {
                self.check_sexpr_bounds(expr, env, scope, fn_name)?;
                Ok(target_ty.clone())
            }
            SExpr::Move(inner) | SExpr::MutArg(inner) => {
                self.check_sexpr_bounds(inner, env, scope, fn_name)
            }
            SExpr::Ref(inner) => {
                let it = self.check_sexpr_bounds(inner, env, scope, fn_name)?;
                Ok(TypeRef::Ref(Box::new(it)))
            }
            SExpr::Question(inner) => self.check_sexpr_bounds(inner, env, scope, fn_name),
            SExpr::List(items) => {
                let mut elem = TypeRef::Scalar(ScalarKind::Any);
                for item in items {
                    let t = self.check_sexpr_bounds(item, env, scope, fn_name)?;
                    if matches!(elem, TypeRef::Scalar(ScalarKind::Any)) {
                        elem = t;
                    }
                }
                Ok(TypeRef::List(Box::new(elem)))
            }
            SExpr::Tuple(items) => {
                let mut ts = Vec::with_capacity(items.len());
                for item in items {
                    ts.push(self.check_sexpr_bounds(item, env, scope, fn_name)?);
                }
                Ok(TypeRef::Tuple(ts))
            }
            SExpr::Map {
                key_ty,
                val_ty,
                entries,
            } => {
                if let Some(kt) = key_ty {
                    self.require_type_satisfies_in_scope(
                        kt,
                        &TypeBound::Key,
                        scope,
                        &ctx,
                        "Map key",
                    )?;
                    self.validate_type_ref_in_scope(kt, scope, &ctx)?;
                }
                if let Some(vt) = val_ty {
                    self.validate_type_ref_in_scope(vt, scope, &ctx)?;
                }
                let mut kt_inferred = key_ty.clone().unwrap_or(TypeRef::Scalar(ScalarKind::Any));
                let mut vt_inferred = val_ty.clone().unwrap_or(TypeRef::Scalar(ScalarKind::Any));
                for (k, v) in entries {
                    let kt = self.check_sexpr_bounds(k, env, scope, fn_name)?;
                    let vt = self.check_sexpr_bounds(v, env, scope, fn_name)?;
                    self.require_type_satisfies_in_scope(
                        &kt,
                        &TypeBound::Key,
                        scope,
                        &ctx,
                        "Map key",
                    )?;
                    if matches!(kt_inferred, TypeRef::Scalar(ScalarKind::Any)) {
                        kt_inferred = kt;
                    }
                    if matches!(vt_inferred, TypeRef::Scalar(ScalarKind::Any)) {
                        vt_inferred = vt;
                    }
                }
                Ok(TypeRef::Map(Box::new(kt_inferred), Box::new(vt_inferred)))
            }
            SExpr::Set { elem_ty, items } => {
                if let Some(et) = elem_ty {
                    self.require_type_satisfies_in_scope(
                        et,
                        &TypeBound::Key,
                        scope,
                        &ctx,
                        "Set element",
                    )?;
                    self.validate_type_ref_in_scope(et, scope, &ctx)?;
                }
                let mut et_inferred = elem_ty.clone().unwrap_or(TypeRef::Scalar(ScalarKind::Any));
                for item in items {
                    let t = self.check_sexpr_bounds(item, env, scope, fn_name)?;
                    self.require_type_satisfies_in_scope(
                        &t,
                        &TypeBound::Key,
                        scope,
                        &ctx,
                        "Set element",
                    )?;
                    if matches!(et_inferred, TypeRef::Scalar(ScalarKind::Any)) {
                        et_inferred = t;
                    }
                }
                Ok(TypeRef::Set(Box::new(et_inferred)))
            }
            SExpr::MethodCall {
                receiver,
                method,
                args,
            } => {
                let rty = self.check_sexpr_bounds(receiver, env, scope, fn_name)?;
                let mut arg_tys = Vec::with_capacity(args.len());
                for (_, a) in args {
                    arg_tys.push(self.check_sexpr_bounds(a, env, scope, fn_name)?);
                }
                let bare = crate::contracts::unwrap_ref(&rty);
                if let TypeRef::Named(tp) = bare
                    && let Some(declared) = scope.get(tp)
                {
                    if method == "to_owned" {
                        return Ok(bare.clone());
                    }
                    if let Some(sig) = self
                        .contracts
                        .resolve_method_on_type_param(tp, declared, method)?
                    {
                        if sig.receiver == crate::contracts::ReceiverMode::Mut
                            && matches!(rty, TypeRef::Ref(_))
                        {
                            return Err(GraphemeError::type_error(format!(
                                "error[immutable_receiver]: in {ctx}, cannot call mutating method '{method}' on read-only borrow '{}'",
                                type_ref_label(&rty)
                            )));
                        }
                        if args.len() != sig.params.len() {
                            return Err(GraphemeError::type_error(format!(
                                "error[wrong_arity]: in {ctx}, method '{method}' on '{tp}' expects {} argument(s), found {}",
                                sig.params.len(),
                                args.len()
                            )));
                        }
                        return Ok(sig.output.unwrap_or(TypeRef::Scalar(ScalarKind::Any)));
                    }
                    // Also check if a free generic receiver op matches this method name.
                    if let Some(fop) = self.contracts.free_receiver_ops.get(method) {
                        return Ok(fop.output.clone());
                    }
                    return Err(GraphemeError::type_error(format!(
                        "error[missing_type_bound]: in {ctx}, type parameter '{tp}' has no contract bound providing method '{method}'"
                    )));
                }
                Ok(infer_method_return_type(&rty, method, &arg_tys))
            }
            SExpr::Call {
                module,
                name,
                type_args,
                args,
            } => {
                if let Some(recv_name) = module
                    && type_args.is_empty()
                    && env.contains_key(recv_name)
                {
                    let synthetic = SExpr::MethodCall {
                        receiver: Box::new(SExpr::Name(recv_name.clone())),
                        method: name.clone(),
                        args: args
                            .iter()
                            .map(|(k, v)| (Some(k.clone()), v.clone()))
                            .collect(),
                    };
                    return self.check_sexpr_bounds(&synthetic, env, scope, fn_name);
                }
                for ta in type_args {
                    self.validate_type_ref_in_scope(ta, scope, &ctx)?;
                }
                let mut arg_tys = HashMap::new();
                for (k, a) in args {
                    let at = self.check_sexpr_bounds(a, env, scope, fn_name)?;
                    arg_tys.insert(k.clone(), at);
                }
                if module.is_none()
                    && let Some(callee) = self.generic_execs.get(name)
                {
                    let subst =
                        self.resolve_callee_subst_in_scope(callee, type_args, &arg_tys, None)?;
                    for tp in &callee.type_params {
                        if let Some(arg_ty) = subst.get(&tp.name) {
                            for b in &tp.bounds {
                                self.require_type_satisfies_in_scope(
                                    arg_ty,
                                    b,
                                    scope,
                                    &ctx,
                                    &format!("type parameter '{}' of '{}'", tp.name, callee.name),
                                )?;
                            }
                        }
                    }
                    return Ok(callee
                        .output_type
                        .as_ref()
                        .map(|o| subst_type_ref(o, &subst))
                        .unwrap_or(TypeRef::Scalar(ScalarKind::Any)));
                }
                if module.is_none()
                    && let Some(callee) = self.concrete_execs.get(name)
                {
                    return Ok(callee
                        .output_type
                        .clone()
                        .unwrap_or(TypeRef::Scalar(ScalarKind::Any)));
                }
                Ok(TypeRef::Scalar(ScalarKind::Any))
            }
            SExpr::Struct {
                name,
                type_args,
                fields,
            } => {
                for ta in type_args {
                    self.validate_type_ref_in_scope(ta, scope, &ctx)?;
                }
                for (_, v) in fields {
                    self.check_sexpr_bounds(v, env, scope, fn_name)?;
                }
                let base = name.split_once("::").map(|(e, _)| e).unwrap_or(name);
                if !type_args.is_empty() {
                    Ok(TypeRef::Generic {
                        name: base.to_string(),
                        args: type_args.clone(),
                    })
                } else {
                    Ok(TypeRef::Named(base.to_string()))
                }
            }
            SExpr::VariantUnit {
                enum_name,
                type_args,
                ..
            } => {
                for ta in type_args {
                    self.validate_type_ref_in_scope(ta, scope, &ctx)?;
                }
                if !type_args.is_empty() {
                    Ok(TypeRef::Generic {
                        name: enum_name.clone(),
                        args: type_args.clone(),
                    })
                } else {
                    Ok(TypeRef::Named(enum_name.clone()))
                }
            }
            SExpr::VariantTuple {
                enum_name,
                type_args,
                args,
                ..
            } => {
                for ta in type_args {
                    self.validate_type_ref_in_scope(ta, scope, &ctx)?;
                }
                for a in args {
                    self.check_sexpr_bounds(a, env, scope, fn_name)?;
                }
                if !type_args.is_empty() {
                    Ok(TypeRef::Generic {
                        name: enum_name.clone(),
                        args: type_args.clone(),
                    })
                } else {
                    Ok(TypeRef::Named(enum_name.clone()))
                }
            }
            SExpr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.check_sexpr_bounds(cond, env, scope, fn_name)?;
                let tt = self.check_sexpr_bounds(then_expr, env, scope, fn_name)?;
                let _ = self.check_sexpr_bounds(else_expr, env, scope, fn_name)?;
                Ok(tt)
            }
            SExpr::Match { scrutinee, arms } => {
                let scr_ty = self.check_sexpr_bounds(scrutinee, env, scope, fn_name)?;
                let mut res = TypeRef::Scalar(ScalarKind::Any);
                for arm in arms {
                    let mut arm_env = env.clone();
                    self.bind_pattern_types(&arm.pattern, &scr_ty, &mut arm_env);
                    if let Some(e) = &arm.expr {
                        let t = self.check_sexpr_bounds(e, &arm_env, scope, fn_name)?;
                        if matches!(res, TypeRef::Scalar(ScalarKind::Any)) {
                            res = t;
                        }
                    }
                    if let Some(b) = &arm.block {
                        self.check_stmts_bounds(b, &mut arm_env, scope, fn_name)?;
                    }
                }
                Ok(res)
            }
            SExpr::Pipe { left, right } => {
                self.check_sexpr_bounds(left, env, scope, fn_name)?;
                self.check_sexpr_bounds(right, env, scope, fn_name)
            }
            SExpr::Object(fields) => {
                for (_, v) in fields {
                    self.check_sexpr_bounds(v, env, scope, fn_name)?;
                }
                Ok(TypeRef::Scalar(ScalarKind::Any))
            }
        }
    }

    // ── Phase 2: Fixed-Point Monomorphization ─────────────────

    fn run(&mut self, ast: &mut Program, hir: &mut HirProgram) -> Result<(), GraphemeError> {
        // 1. Rewrite concrete structs, enums, errors, and stores to instantiate any generic types they reference.
        let concrete_struct_names: Vec<String> = self.concrete_structs.keys().cloned().collect();
        for name in concrete_struct_names {
            let mut s = self.concrete_structs[&name].clone();
            for field in &mut s.fields {
                field.type_ref = self.monomorphize_type_ref(&field.type_ref, 0)?;
            }
            self.concrete_structs.insert(name, s);
        }

        let concrete_enum_names: Vec<String> = self.concrete_enums.keys().cloned().collect();
        for name in concrete_enum_names {
            let mut e = self.concrete_enums[&name].clone();
            for v in &mut e.variants {
                match &mut v.kind {
                    EnumVariantKind::Unit => {}
                    EnumVariantKind::Tuple(elems) => {
                        for el in elems {
                            *el = self.monomorphize_type_ref(el, 0)?;
                        }
                    }
                    EnumVariantKind::Record(fields) => {
                        for f in fields {
                            f.type_ref = self.monomorphize_type_ref(&f.type_ref, 0)?;
                        }
                    }
                }
            }
            self.concrete_enums.insert(name, e);
        }

        for err in &mut hir.error_defs {
            for f in &mut err.fields {
                f.type_ref = self.monomorphize_type_ref(&f.type_ref, 0)?;
            }
        }

        for store in &mut hir.stores {
            for f in &mut store.fields {
                f.type_ref = self.monomorphize_type_ref(&f.type_ref, 0)?;
            }
        }

        // 2. Rewrite concrete executables' signatures and queue their bodies for specialization discovery.
        let concrete_exec_names: Vec<String> = self.concrete_execs.keys().cloned().collect();
        for name in concrete_exec_names {
            let mut f = self.concrete_execs[&name].clone();
            self.monomorphize_exec_signature(&mut f, 0)?;
            self.concrete_execs.insert(name.clone(), f);
            self.exec_queue.push_back((name, 0));
        }

        // 3. Scan `test` blocks in AST to discover & rewrite calls to generic executables/structs/variants!
        for def in &mut ast.definitions {
            if let Definition::Test(test) = def {
                self.monomorphize_test_def(test)?;
            }
        }

        // 4. Drain worklist of concrete & newly monomorphized executables until fixed point.
        while let Some((exec_name, depth)) = self.exec_queue.pop_front() {
            let mut exec = self.concrete_execs[&exec_name].clone();
            if !exec.statements.is_empty() {
                let mut env: HashMap<String, TypeRef> = HashMap::new();
                for p in &exec.params {
                    env.insert(p.name.clone(), p.type_ref.clone());
                }
                let ret_ty = exec.output_type.clone();
                let mut stmts = std::mem::take(&mut exec.statements);
                self.monomorphize_stmts(&mut stmts, &mut env, ret_ty.as_ref(), depth)?;
                exec.statements = stmts;
            }
            self.concrete_execs.insert(exec_name, exec);
        }

        // 5. Verify structural `@sign(Eq | Ord | Key)` derive assertions on concrete structs/enums.
        let derive_checks = self.contracts.structural_derive_checks.clone();
        for (type_name, bound) in &derive_checks {
            self.check_concrete_bound(
                &TypeRef::Named(type_name.clone()),
                bound,
                &format!("@sign({}) on '{type_name}'", bound.as_str()),
                &format!("@sign({})", bound.as_str()),
            )?;
        }

        // 6. Commit fully monomorphized concrete definitions and synthesized contract proofs.
        hir.struct_defs = self.concrete_structs.values().cloned().collect();
        hir.enum_defs = self.concrete_enums.values().cloned().collect();
        hir.executable_defs = self.concrete_execs.values().cloned().collect();
        ast.definitions.append(&mut self.pending_proofs);

        Ok(())
    }

    fn monomorphize_exec_signature(
        &mut self,
        f: &mut HirExecutable,
        depth: usize,
    ) -> Result<(), GraphemeError> {
        for p in &mut f.params {
            p.type_ref = self.monomorphize_type_ref(&p.type_ref, depth)?;
        }
        if let Some(inp) = &mut f.input_type {
            *inp = self.monomorphize_type_ref(inp, depth)?;
        }
        if let Some(out) = &mut f.output_type {
            *out = self.monomorphize_type_ref(out, depth)?;
        }
        Ok(())
    }

    /// Replace every `TypeRef::Generic { name, args }` with its concrete monomorphized `TypeRef::Named(mangled)`.
    fn monomorphize_type_ref(
        &mut self,
        ty: &TypeRef,
        depth: usize,
    ) -> Result<TypeRef, GraphemeError> {
        if depth > MAX_MONO_DEPTH {
            return Err(GraphemeError::type_error(format!(
                "error[monomorphization_limit]: exceeded maximum generic instantiation depth ({MAX_MONO_DEPTH}) while specializing '{}'",
                type_ref_label(ty)
            )));
        }
        match ty {
            TypeRef::Generic { name, args } => {
                let mut concrete_args = Vec::with_capacity(args.len());
                for a in args {
                    concrete_args.push(self.monomorphize_type_ref(a, depth + 1)?);
                }
                let mangled = self.instantiate_type(name, &concrete_args, depth + 1)?;
                Ok(TypeRef::Named(mangled))
            }
            TypeRef::List(i) => Ok(TypeRef::List(Box::new(
                self.monomorphize_type_ref(i, depth)?,
            ))),
            TypeRef::Set(i) => Ok(TypeRef::Set(Box::new(
                self.monomorphize_type_ref(i, depth)?,
            ))),
            TypeRef::Id(i) => Ok(TypeRef::Id(Box::new(self.monomorphize_type_ref(i, depth)?))),
            TypeRef::Map(k, v) => Ok(TypeRef::Map(
                Box::new(self.monomorphize_type_ref(k, depth)?),
                Box::new(self.monomorphize_type_ref(v, depth)?),
            )),
            TypeRef::Tuple(es) => Ok(TypeRef::Tuple(
                es.iter()
                    .map(|e| self.monomorphize_type_ref(e, depth))
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            TypeRef::Optional(i) => Ok(TypeRef::Optional(Box::new(
                self.monomorphize_type_ref(i, depth)?,
            ))),
            TypeRef::Ref(i) => Ok(TypeRef::Ref(Box::new(
                self.monomorphize_type_ref(i, depth)?,
            ))),
            TypeRef::Named(name) => {
                if self.generic_structs.contains_key(name) || self.generic_enums.contains_key(name)
                {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: generic type '{name}' requires type arguments"
                    )));
                }
                Ok(TypeRef::Named(name.clone()))
            }
            TypeRef::Scalar(s) => Ok(TypeRef::Scalar(*s)),
        }
    }

    fn instantiate_type(
        &mut self,
        name: &str,
        concrete_args: &[TypeRef],
        depth: usize,
    ) -> Result<String, GraphemeError> {
        if depth > MAX_MONO_DEPTH {
            return Err(GraphemeError::type_error(format!(
                "error[monomorphization_limit]: exceeded maximum generic instantiation depth ({MAX_MONO_DEPTH}) on type '{name}'"
            )));
        }
        let concrete_args: Vec<TypeRef> = concrete_args
            .iter()
            .map(|a| self.monomorphize_type_ref(a, depth + 1))
            .collect::<Result<Vec<_>, _>>()?;
        let concrete_args = concrete_args.as_slice();

        if let Some(template) = self.generic_structs.get(name).cloned() {
            self.validate_instantiation_args(&template.name, &template.type_params, concrete_args)?;
            let mangled = mangle_name(&template.name, concrete_args);
            if self.concrete_structs.contains_key(&mangled) {
                return Ok(mangled);
            }
            self.bump_specialization_count(&mangled)?;

            let subst = build_subst(&template.type_params, concrete_args);
            self.origin_map.insert(
                mangled.clone(),
                (template.name.clone(), concrete_args.to_vec()),
            );
            if template.is_ref {
                self.ref_structs.insert(mangled.clone());
            }
            // Insert placeholder before recursing on fields so self-references resolve cleanly.
            self.concrete_structs.insert(
                mangled.clone(),
                HirStructDef {
                    name: mangled.clone(),
                    type_params: Vec::new(),
                    fields: Vec::new(),
                    is_ref: template.is_ref,
                },
            );

            let mut mono_fields = Vec::with_capacity(template.fields.len());
            for f in &template.fields {
                let substituted = subst_type_ref(&f.type_ref, &subst);
                let resolved = self.monomorphize_type_ref(&substituted, depth + 1)?;
                mono_fields.push(HirStructField {
                    name: f.name.clone(),
                    type_ref: resolved,
                    optional: f.optional,
                });
            }
            self.concrete_structs.insert(
                mangled.clone(),
                HirStructDef {
                    name: mangled.clone(),
                    type_params: Vec::new(),
                    fields: mono_fields,
                    is_ref: template.is_ref,
                },
            );
            return Ok(mangled);
        }

        if let Some(template) = self.generic_enums.get(name).cloned() {
            self.validate_instantiation_args(&template.name, &template.type_params, concrete_args)?;
            let mangled = mangle_name(&template.name, concrete_args);
            if self.concrete_enums.contains_key(&mangled) {
                return Ok(mangled);
            }
            self.bump_specialization_count(&mangled)?;

            let subst = build_subst(&template.type_params, concrete_args);
            self.origin_map.insert(
                mangled.clone(),
                (template.name.clone(), concrete_args.to_vec()),
            );
            // Insert placeholder BEFORE recursing so recursive ADTs like `enum Tree<T> { Branch(Tree<T>, Tree<T>) }` terminate!
            self.concrete_enums.insert(
                mangled.clone(),
                HirEnumDef {
                    name: mangled.clone(),
                    type_params: Vec::new(),
                    members: template.members.clone(),
                    variants: Vec::new(),
                },
            );

            let mut mono_variants = Vec::with_capacity(template.variants.len());
            for v in &template.variants {
                let kind = match &v.kind {
                    EnumVariantKind::Unit => EnumVariantKind::Unit,
                    EnumVariantKind::Tuple(elems) => {
                        let mut out = Vec::with_capacity(elems.len());
                        for el in elems {
                            let sub = subst_type_ref(el, &subst);
                            out.push(self.monomorphize_type_ref(&sub, depth + 1)?);
                        }
                        EnumVariantKind::Tuple(out)
                    }
                    EnumVariantKind::Record(fields) => {
                        let mut out = Vec::with_capacity(fields.len());
                        for f in fields {
                            let sub = subst_type_ref(&f.type_ref, &subst);
                            out.push(StructFieldDef {
                                name: f.name.clone(),
                                type_ref: self.monomorphize_type_ref(&sub, depth + 1)?,
                                optional: f.optional,
                            });
                        }
                        EnumVariantKind::Record(out)
                    }
                };
                mono_variants.push(EnumVariantDef {
                    name: v.name.clone(),
                    kind,
                });
            }
            self.concrete_enums.insert(
                mangled.clone(),
                HirEnumDef {
                    name: mangled.clone(),
                    type_params: Vec::new(),
                    members: template.members.clone(),
                    variants: mono_variants,
                },
            );
            return Ok(mangled);
        }

        Err(GraphemeError::type_error(format!(
            "error[wrong_type_arity]: type '{name}' is not generic"
        )))
    }

    fn instantiate_executable(
        &mut self,
        name: &str,
        concrete_args: &[TypeRef],
        depth: usize,
    ) -> Result<String, GraphemeError> {
        if depth > MAX_MONO_DEPTH {
            return Err(GraphemeError::type_error(format!(
                "error[monomorphization_limit]: exceeded maximum generic instantiation depth ({MAX_MONO_DEPTH}) on operation '{name}' (possible infinite polymorphic recursion)"
            )));
        }
        let Some(template) = self.generic_execs.get(name).cloned() else {
            return Err(GraphemeError::type_error(format!(
                "error[wrong_type_arity]: operation '{name}' is not generic"
            )));
        };
        self.validate_instantiation_args(&template.name, &template.type_params, concrete_args)?;
        let mangled = mangle_name(&template.name, concrete_args);
        if self.concrete_execs.contains_key(&mangled) {
            return Ok(mangled);
        }
        self.bump_specialization_count(&mangled)?;

        let subst = build_subst(&template.type_params, concrete_args);
        let mut specialized = template.clone();
        specialized.name = mangled.clone();
        specialized.type_params.clear();
        for p in &mut specialized.params {
            let sub = subst_type_ref(&p.type_ref, &subst);
            p.type_ref = self.monomorphize_type_ref(&sub, depth + 1)?;
        }
        if let Some(inp) = &mut specialized.input_type {
            let sub = subst_type_ref(inp, &subst);
            *inp = self.monomorphize_type_ref(&sub, depth + 1)?;
        }
        if let Some(out) = &mut specialized.output_type {
            let sub = subst_type_ref(out, &subst);
            *out = self.monomorphize_type_ref(&sub, depth + 1)?;
        }
        // Substitute type parameters appearing inside statement type annotations & explicit type_args.
        subst_stmts(&mut specialized.statements, &subst);

        self.concrete_execs.insert(mangled.clone(), specialized);
        self.exec_queue.push_back((mangled.clone(), depth + 1));
        Ok(mangled)
    }

    fn bump_specialization_count(&mut self, name: &str) -> Result<(), GraphemeError> {
        self.total_specializations += 1;
        if self.total_specializations > MAX_MONO_ITEMS {
            return Err(GraphemeError::type_error(format!(
                "error[monomorphization_limit]: exceeded maximum generic specializations ({MAX_MONO_ITEMS}) while instantiating '{name}'"
            )));
        }
        Ok(())
    }

    fn validate_instantiation_args(
        &self,
        item_name: &str,
        type_params: &[TypeParam],
        concrete_args: &[TypeRef],
    ) -> Result<(), GraphemeError> {
        if concrete_args.len() != type_params.len() {
            return Err(GraphemeError::type_error(format!(
                "error[wrong_type_arity]: '{item_name}' expects {} type argument(s), found {}",
                type_params.len(),
                concrete_args.len()
            )));
        }
        let ctx = format!("instantiation of '{item_name}'");
        for (arg, tp) in concrete_args.iter().zip(type_params.iter()) {
            if self.type_ref_contains_ref(arg) {
                return Err(GraphemeError::type_error(format!(
                    "error[ref_type_arg]: borrowed type '{}' cannot be substituted for owned type parameter '{}' of '{item_name}'",
                    type_ref_label(arg),
                    tp.name
                )));
            }
            for bound in &tp.bounds {
                self.check_concrete_bound(
                    arg,
                    bound,
                    &ctx,
                    &format!("type parameter '{}'", tp.name),
                )?;
            }
        }
        Ok(())
    }

    fn check_concrete_bound(
        &self,
        ty: &TypeRef,
        bound: &TypeBound,
        ctx: &str,
        param_desc: &str,
    ) -> Result<(), GraphemeError> {
        let mut visited = HashSet::new();
        let ok = match bound {
            TypeBound::Key => self.is_concrete_key(ty),
            TypeBound::Ord => self.is_concrete_ord(ty),
            TypeBound::Eq => self.is_concrete_eq(ty, &mut visited),
            TypeBound::Contract { name, args } => {
                self.contracts
                    .type_satisfies_contract(ty, name, args, &self.origin_map)
            }
        };
        if !ok {
            return Err(GraphemeError::type_error(format!(
                "error[unsatisfied_type_bound]: in {ctx}, concrete type '{}' does not satisfy bound '{}' required by {param_desc}",
                type_ref_label(ty),
                bound.as_str()
            )));
        }
        Ok(())
    }

    fn is_concrete_unit_enum(&self, name: &str) -> bool {
        self.concrete_enums
            .get(name)
            .is_some_and(HirEnumDef::is_unit_only)
            || self
                .generic_enums
                .get(name)
                .is_some_and(HirEnumDef::is_unit_only)
            || name == "CapabilityStatus"
    }

    fn is_concrete_key(&self, ty: &TypeRef) -> bool {
        match ty {
            TypeRef::Scalar(k)
                if matches!(k, ScalarKind::String | ScalarKind::Bool | ScalarKind::Char)
                    || k.is_integer() =>
            {
                true
            }
            TypeRef::Named(name) => self.is_concrete_unit_enum(name),
            TypeRef::Tuple(elems) => elems.iter().all(|e| self.is_concrete_key(e)),
            _ => false,
        }
    }

    fn is_concrete_ord(&self, ty: &TypeRef) -> bool {
        match ty {
            TypeRef::Scalar(k)
                if matches!(k, ScalarKind::String | ScalarKind::Bool | ScalarKind::Char)
                    || k.is_numeric() =>
            {
                true
            }
            TypeRef::Named(name) => self.is_concrete_unit_enum(name),
            TypeRef::Tuple(elems) => elems.iter().all(|e| self.is_concrete_ord(e)),
            _ => false,
        }
    }

    fn is_concrete_eq(&self, ty: &TypeRef, visited: &mut HashSet<String>) -> bool {
        match ty {
            TypeRef::Scalar(_) => true,
            TypeRef::Optional(i) | TypeRef::List(i) | TypeRef::Set(i) => {
                self.is_concrete_eq(i, visited)
            }
            TypeRef::Id(_) => true,
            TypeRef::Map(k, v) => {
                self.is_concrete_eq(k, visited) && self.is_concrete_eq(v, visited)
            }
            TypeRef::Tuple(elems) => elems.iter().all(|e| self.is_concrete_eq(e, visited)),
            TypeRef::Ref(_) => false,
            TypeRef::Named(name) => {
                if self.ref_structs.contains(name) {
                    return false;
                }
                if !visited.insert(name.clone()) {
                    return true;
                }
                if let Some(s) = self.concrete_structs.get(name) {
                    return s
                        .fields
                        .iter()
                        .all(|f| self.is_concrete_eq(&f.type_ref, visited));
                }
                if let Some(e) = self.concrete_enums.get(name) {
                    return e.variants.iter().all(|v| match &v.kind {
                        EnumVariantKind::Unit => true,
                        EnumVariantKind::Tuple(ts) => {
                            ts.iter().all(|t| self.is_concrete_eq(t, visited))
                        }
                        EnumVariantKind::Record(fs) => {
                            fs.iter().all(|f| self.is_concrete_eq(&f.type_ref, visited))
                        }
                    });
                }
                true
            }
            TypeRef::Generic { name, args } => {
                if self.ref_structs.contains(name) {
                    return false;
                }
                args.iter().all(|a| self.is_concrete_eq(a, visited))
            }
        }
    }

    fn type_ref_contains_ref(&self, ty: &TypeRef) -> bool {
        let resolved = Type::from_type_ref(ty);
        resolved.contains_ref(&|name| self.ref_structs.contains(name))
    }

    // ── Statement & Expression Monomorphization + Inference ───

    fn monomorphize_stmts(
        &mut self,
        stmts: &mut [Stmt],
        env: &mut HashMap<String, TypeRef>,
        ret_ty: Option<&TypeRef>,
        depth: usize,
    ) -> Result<(), GraphemeError> {
        for stmt in stmts {
            match stmt {
                Stmt::Let { name, ty, expr, .. } => {
                    if let Some(t) = ty {
                        *t = self.monomorphize_type_ref(t, depth)?;
                    }
                    let inferred = self.monomorphize_sexpr(expr, env, ty.as_ref(), depth)?;
                    let bound = ty.clone().unwrap_or(inferred);
                    env.insert(name.clone(), bound);
                }
                Stmt::LetTuple {
                    names, ty, expr, ..
                } => {
                    if let Some(t) = ty {
                        *t = self.monomorphize_type_ref(t, depth)?;
                    }
                    let inferred = self.monomorphize_sexpr(expr, env, ty.as_ref(), depth)?;
                    let bound = ty.clone().unwrap_or(inferred);
                    if let TypeRef::Tuple(elems) = bound {
                        for (n, e) in names.iter().zip(elems) {
                            if n != "_" {
                                env.insert(n.clone(), e);
                            }
                        }
                    }
                }
                Stmt::Assign {
                    target,
                    fields,
                    expr,
                    ..
                } => {
                    let expected = if fields.is_empty() {
                        env.get(target).cloned()
                    } else {
                        env.get(target).map(|base| {
                            let mut cur = base.clone();
                            for f in fields.iter() {
                                cur = self.field_type_of(&cur, f);
                            }
                            cur
                        })
                    };
                    self.monomorphize_sexpr(expr, env, expected.as_ref(), depth)?;
                }
                Stmt::Return { expr, .. } => {
                    if let Some(e) = expr {
                        self.monomorphize_sexpr(e, env, ret_ty, depth)?;
                    }
                }
                Stmt::While {
                    cond, max, body, ..
                } => {
                    if let Some(m) = max {
                        self.monomorphize_sexpr(m, env, None, depth)?;
                    }
                    self.monomorphize_sexpr(cond, env, None, depth)?;
                    let mut inner = env.clone();
                    self.monomorphize_stmts(body, &mut inner, ret_ty, depth)?;
                }
                Stmt::Loop { max, body, .. } => {
                    if let Some(m) = max {
                        self.monomorphize_sexpr(m, env, None, depth)?;
                    }
                    let mut inner = env.clone();
                    self.monomorphize_stmts(body, &mut inner, ret_ty, depth)?;
                }
                Stmt::For {
                    binding,
                    iterable,
                    body,
                    ..
                } => {
                    let elem_ty = match iterable {
                        ForIterable::Collection(e) => {
                            let iter_ty = self.monomorphize_sexpr(e, env, None, depth)?;
                            for_element_type(&iter_ty)
                        }
                        ForIterable::Range { start, end, .. } => {
                            self.monomorphize_sexpr(start, env, None, depth)?;
                            self.monomorphize_sexpr(end, env, None, depth)?;
                            TypeRef::Scalar(ScalarKind::Int)
                        }
                    };
                    let mut inner = env.clone();
                    bind_for_vars(binding, &elem_ty, &mut inner);
                    self.monomorphize_stmts(body, &mut inner, ret_ty, depth)?;
                }
                Stmt::Break { .. } | Stmt::Continue { .. } => {}
                Stmt::If {
                    cond,
                    then_body,
                    else_body,
                    ..
                } => {
                    let mut then_env = env.clone();
                    let mut else_env = env.clone();
                    match cond {
                        Cond::Expr(e) => {
                            self.monomorphize_sexpr(e, env, None, depth)?;
                        }
                        Cond::IsNone { expr } => {
                            self.monomorphize_sexpr(expr, env, None, depth)?;
                            if let SExpr::Name(n) = expr
                                && let Some(TypeRef::Optional(inner)) = else_env.get(n).cloned()
                            {
                                else_env.insert(n.clone(), *inner);
                            }
                        }
                        Cond::Is { expr, .. } => {
                            self.monomorphize_sexpr(expr, env, None, depth)?;
                        }
                    }
                    self.monomorphize_stmts(then_body, &mut then_env, ret_ty, depth)?;
                    if let Some(eb) = else_body {
                        self.monomorphize_stmts(eb, &mut else_env, ret_ty, depth)?;
                    }
                }
                Stmt::Match {
                    scrutinee, arms, ..
                } => {
                    let scr_ty = self.monomorphize_sexpr(scrutinee, env, None, depth)?;
                    self.monomorphize_match_arms(arms, &scr_ty, env, ret_ty, None, depth)?;
                }
                Stmt::Fail { fields, .. } => {
                    for (_, e) in fields {
                        self.monomorphize_sexpr(e, env, None, depth)?;
                    }
                }
                Stmt::Assert { cond, .. } => {
                    self.monomorphize_sexpr(cond, env, None, depth)?;
                }
                Stmt::Expr { expr, .. } => {
                    self.monomorphize_sexpr(expr, env, None, depth)?;
                }
            }
        }
        Ok(())
    }

    fn monomorphize_match_arms(
        &mut self,
        arms: &mut [MatchArm],
        scr_ty: &TypeRef,
        env: &HashMap<String, TypeRef>,
        ret_ty: Option<&TypeRef>,
        expected_arm_ty: Option<&TypeRef>,
        depth: usize,
    ) -> Result<TypeRef, GraphemeError> {
        let scr_enum_name = match unwrap_ref_and_opt(scr_ty) {
            TypeRef::Named(n) => Some(n.as_str()),
            _ => None,
        };
        let scr_generic_base: Option<String> = scr_enum_name
            .and_then(|n| self.origin_map.get(n))
            .map(|(base, _)| base.clone());

        let mut result_ty = TypeRef::Scalar(ScalarKind::Any);
        for arm in arms {
            // Rewrite generic enum pattern names (`Result::Ok(v)` -> `Result__Int__String::Ok(v)`)
            // whenever the scrutinee is a monomorphized specialization of that generic enum!
            if let (Some(concrete_enum), Some(base_enum)) =
                (scr_enum_name, scr_generic_base.as_deref())
            {
                rewrite_pattern_enum_name(&mut arm.pattern, base_enum, concrete_enum);
            }

            let mut arm_env = env.clone();
            self.bind_pattern_types(&arm.pattern, scr_ty, &mut arm_env);
            if let Some(e) = &mut arm.expr {
                let t = self.monomorphize_sexpr(e, &arm_env, expected_arm_ty, depth)?;
                if matches!(result_ty, TypeRef::Scalar(ScalarKind::Any)) {
                    result_ty = t;
                }
            }
            if let Some(b) = &mut arm.block {
                self.monomorphize_stmts(b, &mut arm_env, ret_ty, depth)?;
            }
        }
        Ok(result_ty)
    }

    fn monomorphize_sexpr(
        &mut self,
        expr: &mut SExpr,
        env: &HashMap<String, TypeRef>,
        expected: Option<&TypeRef>,
        depth: usize,
    ) -> Result<TypeRef, GraphemeError> {
        // Named-argument method calls on an in-scope variable or `self` (`self.Emit(kind: ...)`)
        // share surface syntax with capability calls (`http.get(url: ...)`) and parse as
        // `SExpr::Call { module: Some(recv), .. }`. When `recv` is bound in `env`, normalize it
        // to `SExpr::MethodCall` so inherent `on` and `sign` contract dispatch applies.
        if let SExpr::Call {
            module: Some(recv_name),
            type_args,
            ..
        } = expr
            && type_args.is_empty()
            && env.contains_key(recv_name)
        {
            let SExpr::Call {
                module: Some(recv_name),
                name,
                args,
                ..
            } = std::mem::replace(expr, SExpr::Value(Value::None))
            else {
                unreachable!()
            };
            *expr = SExpr::MethodCall {
                receiver: Box::new(SExpr::Name(recv_name)),
                method: name,
                args: args.into_iter().map(|(k, v)| (Some(k), v)).collect(),
            };
        }
        if matches!(expr, SExpr::MethodCall { .. }) {
            return self.monomorphize_method_call(expr, env, expected, depth);
        }
        if matches!(expr, SExpr::VariantTuple { .. }) {
            return self.monomorphize_variant_tuple(expr, env, expected, depth);
        }
        match expr {
            SExpr::Value(v) => Ok(infer_plain_value_type(v)),
            SExpr::Name(name) => {
                // Support inferred unit variant of a generic enum: e.g., `let x: Maybe<Int> = Maybe::Empty`.
                if let Some((enum_name, variant)) = name.split_once("::")
                    && self.generic_enums.contains_key(enum_name)
                {
                    let concrete_args =
                        self.infer_generic_enum_args(enum_name, variant, &[], &[], expected)?;
                    let mangled = self.instantiate_type(enum_name, &concrete_args, depth + 1)?;
                    *name = format!("{mangled}::{variant}");
                    return Ok(TypeRef::Named(mangled));
                }
                Ok(env
                    .get(name)
                    .cloned()
                    .unwrap_or(TypeRef::Scalar(ScalarKind::Any)))
            }
            SExpr::Field { base, field } => {
                let bty = self.monomorphize_sexpr(base, env, None, depth)?;
                Ok(self.field_type_of(&bty, field))
            }
            SExpr::TupleIndex { tuple, index } => {
                let tty = self.monomorphize_sexpr(tuple, env, None, depth)?;
                if let TypeRef::Tuple(elems) = unwrap_ref_and_opt(&tty)
                    && let Some(el) = elems.get(*index)
                {
                    return Ok(el.clone());
                }
                Ok(TypeRef::Scalar(ScalarKind::Any))
            }
            SExpr::Move(inner) | SExpr::MutArg(inner) => {
                self.monomorphize_sexpr(inner, env, expected, depth)
            }
            SExpr::Ref(inner) => {
                let inner_exp = expected.and_then(|e| match e {
                    TypeRef::Ref(i) => Some(i.as_ref()),
                    TypeRef::Optional(o) => match o.as_ref() {
                        TypeRef::Ref(i) => Some(i.as_ref()),
                        _ => None,
                    },
                    _ => None,
                });
                let it = self.monomorphize_sexpr(inner, env, inner_exp, depth)?;
                Ok(TypeRef::Ref(Box::new(it)))
            }
            SExpr::Question(inner) => self.monomorphize_sexpr(inner, env, expected, depth),
            SExpr::Unary(op, inner) => {
                let it = self.monomorphize_sexpr(inner, env, None, depth)?;
                match op {
                    UnaryOp::Not => Ok(TypeRef::Scalar(ScalarKind::Bool)),
                    UnaryOp::Neg | UnaryOp::BitNot => Ok(it),
                }
            }
            SExpr::Cast { expr, target_ty } => {
                self.monomorphize_sexpr(expr, env, None, depth)?;
                *target_ty = self.monomorphize_type_ref(target_ty, depth)?;
                Ok(target_ty.clone())
            }
            SExpr::Binary(op, l, r) => {
                let lt = self.monomorphize_sexpr(l, env, None, depth)?;
                let rt = self.monomorphize_sexpr(r, env, None, depth)?;
                match op {
                    BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
                    | BinaryOp::And
                    | BinaryOp::Or => Ok(TypeRef::Scalar(ScalarKind::Bool)),
                    BinaryOp::Coalesce => Ok(match lt {
                        TypeRef::Optional(inner) => *inner,
                        _ => rt,
                    }),
                    _ => Ok(lt),
                }
            }
            SExpr::List(items) => {
                let elem_exp = expected.and_then(|e| match unwrap_ref_and_opt(e) {
                    TypeRef::List(inner) => Some(inner.as_ref()),
                    _ => None,
                });
                let mut elem = elem_exp
                    .cloned()
                    .unwrap_or(TypeRef::Scalar(ScalarKind::Any));
                for item in items {
                    let t = self.monomorphize_sexpr(item, env, elem_exp, depth)?;
                    if matches!(elem, TypeRef::Scalar(ScalarKind::Any)) {
                        elem = t;
                    }
                }
                Ok(TypeRef::List(Box::new(elem)))
            }
            SExpr::Tuple(items) => {
                let tup_exp = expected.and_then(|e| match unwrap_ref_and_opt(e) {
                    TypeRef::Tuple(es) if es.len() == items.len() => Some(es.as_slice()),
                    _ => None,
                });
                let mut out = Vec::with_capacity(items.len());
                for (i, item) in items.iter_mut().enumerate() {
                    let e_ty = tup_exp.and_then(|es| es.get(i));
                    out.push(self.monomorphize_sexpr(item, env, e_ty, depth)?);
                }
                Ok(TypeRef::Tuple(out))
            }
            SExpr::Map {
                key_ty,
                val_ty,
                entries,
            } => {
                if let Some(kt) = key_ty {
                    *kt = self.monomorphize_type_ref(kt, depth)?;
                }
                if let Some(vt) = val_ty {
                    *vt = self.monomorphize_type_ref(vt, depth)?;
                }
                let mut kt_res = key_ty.clone().unwrap_or(TypeRef::Scalar(ScalarKind::Any));
                let mut vt_res = val_ty.clone().unwrap_or(TypeRef::Scalar(ScalarKind::Any));
                for (k, v) in entries {
                    let kt = self.monomorphize_sexpr(k, env, key_ty.as_ref(), depth)?;
                    let vt = self.monomorphize_sexpr(v, env, val_ty.as_ref(), depth)?;
                    if matches!(kt_res, TypeRef::Scalar(ScalarKind::Any)) {
                        kt_res = kt;
                    }
                    if matches!(vt_res, TypeRef::Scalar(ScalarKind::Any)) {
                        vt_res = vt;
                    }
                }
                Ok(TypeRef::Map(Box::new(kt_res), Box::new(vt_res)))
            }
            SExpr::Set { elem_ty, items } => {
                if let Some(et) = elem_ty {
                    *et = self.monomorphize_type_ref(et, depth)?;
                }
                let mut et_res = elem_ty.clone().unwrap_or(TypeRef::Scalar(ScalarKind::Any));
                for item in items {
                    let t = self.monomorphize_sexpr(item, env, elem_ty.as_ref(), depth)?;
                    if matches!(et_res, TypeRef::Scalar(ScalarKind::Any)) {
                        et_res = t;
                    }
                }
                Ok(TypeRef::Set(Box::new(et_res)))
            }
            SExpr::MethodCall {
                receiver,
                method,
                args,
            } => {
                let rty = self.monomorphize_sexpr(receiver, env, None, depth)?;
                let mut arg_tys = Vec::with_capacity(args.len());
                for (_, a) in args {
                    arg_tys.push(self.monomorphize_sexpr(a, env, None, depth)?);
                }
                Ok(infer_method_return_type(&rty, method, &arg_tys))
            }
            SExpr::Call {
                module,
                name,
                type_args,
                args,
            } => {
                let mut mono_explicit_args = Vec::with_capacity(type_args.len());
                for ta in type_args.iter() {
                    mono_explicit_args.push(self.monomorphize_type_ref(ta, depth)?);
                }

                // Associated / disambiguated call with named args (`Parser::New(source: "hi")`, `Display::Format(self: ref p)`).
                if module.is_none()
                    && let Some((lhs, method)) = name
                        .split_once("::")
                        .map(|(a, b)| (a.to_string(), b.to_string()))
                {
                    let mut first_arg_ty = None;
                    for (idx, (_, arg_expr)) in args.iter_mut().enumerate() {
                        let at = self.monomorphize_sexpr(arg_expr, env, None, depth)?;
                        if idx == 0 {
                            first_arg_ty = Some(at);
                        }
                    }
                    if !mono_explicit_args.is_empty() && self.generic_structs.contains_key(&lhs) {
                        let _ = self.instantiate_type(&lhs, &mono_explicit_args, depth + 1)?;
                    }
                    let (resolved_opt, new_names) = self.contracts.resolve_associated_call(
                        &lhs,
                        &mono_explicit_args,
                        &method,
                        first_arg_ty.as_ref(),
                        &self.origin_map,
                        &mut self.concrete_execs,
                        &mut self.pending_proofs,
                    )?;
                    self.enqueue_new_contract_execs(new_names, depth)?;
                    if let Some(target) = resolved_opt {
                        *name = target.callee_name;
                        type_args.clear();
                        return self.monomorphize_type_ref(&target.output, depth);
                    }
                }

                if module.is_none()
                    && let Some(callee) = self.generic_execs.get(name.as_str()).cloned()
                {
                    // If explicit type args were supplied, build expected arg types right away so nested literals infer too!
                    let pre_subst: Option<HashMap<String, TypeRef>> = if !mono_explicit_args
                        .is_empty()
                        && mono_explicit_args.len() == callee.type_params.len()
                    {
                        Some(build_subst(&callee.type_params, &mono_explicit_args))
                    } else {
                        None
                    };

                    let mut arg_tys = HashMap::new();
                    for (arg_name, arg_expr) in args.iter_mut() {
                        let arg_exp = if let Some(ps) = &pre_subst {
                            callee
                                .params
                                .iter()
                                .find(|p| p.name == *arg_name)
                                .map(|p| subst_type_ref(&p.type_ref, ps))
                                .map(|t| self.monomorphize_type_ref(&t, depth))
                                .transpose()?
                        } else {
                            None
                        };
                        let at = self.monomorphize_sexpr(arg_expr, env, arg_exp.as_ref(), depth)?;
                        arg_tys.insert(arg_name.clone(), at);
                    }

                    let concrete_targs = if !mono_explicit_args.is_empty() {
                        mono_explicit_args
                    } else {
                        let expected_as_generic = expected.map(|e| self.expand_origin_type(e));
                        let subst = self.resolve_callee_subst_in_scope(
                            &callee,
                            &[],
                            &arg_tys,
                            expected_as_generic.as_ref(),
                        )?;
                        let mut out = Vec::with_capacity(callee.type_params.len());
                        for tp in &callee.type_params {
                            let Some(bound) = subst.get(&tp.name) else {
                                return Err(GraphemeError::type_error(format!(
                                    "error[cannot_infer_type_args]: cannot infer type parameter '{}' for call to '{}'; supply explicit type arguments like '{}<...>(...)'",
                                    tp.name, callee.name, callee.name
                                )));
                            };
                            out.push(self.monomorphize_type_ref(bound, depth)?);
                        }
                        out
                    };

                    let mangled =
                        self.instantiate_executable(&callee.name, &concrete_targs, depth + 1)?;
                    *name = mangled.clone();
                    type_args.clear();
                    return Ok(self.concrete_execs[&mangled]
                        .output_type
                        .clone()
                        .unwrap_or(TypeRef::Scalar(ScalarKind::Any)));
                }

                if !mono_explicit_args.is_empty() {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: '{}' is not generic and takes 0 type arguments",
                        name
                    )));
                }

                let param_map: HashMap<String, TypeRef> = if module.is_none() {
                    self.concrete_execs
                        .get(name.as_str())
                        .map(|c| {
                            c.params
                                .iter()
                                .map(|p| (p.name.clone(), p.type_ref.clone()))
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    HashMap::new()
                };
                for (arg_name, arg_expr) in args.iter_mut() {
                    let exp = param_map.get(arg_name);
                    self.monomorphize_sexpr(arg_expr, env, exp, depth)?;
                }
                if module.is_none()
                    && let Some(c) = self.concrete_execs.get(name.as_str())
                {
                    return Ok(c
                        .output_type
                        .clone()
                        .unwrap_or(TypeRef::Scalar(ScalarKind::Any)));
                }
                Ok(TypeRef::Scalar(ScalarKind::Any))
            }
            SExpr::Struct {
                name,
                type_args,
                fields,
            } => {
                let mut mono_explicit = Vec::with_capacity(type_args.len());
                for ta in type_args.iter() {
                    mono_explicit.push(self.monomorphize_type_ref(ta, depth)?);
                }

                // Case 1: Generic enum record variant `Enum::Variant { ... }`
                if let Some((enum_name, variant)) = name
                    .split_once("::")
                    .map(|(e, v)| (e.to_string(), v.to_string()))
                    && self.generic_enums.contains_key(&enum_name)
                {
                    let mut field_tys = Vec::with_capacity(fields.len());
                    for (fname, fexpr) in fields.iter_mut() {
                        let ft = self.monomorphize_sexpr(fexpr, env, None, depth)?;
                        field_tys.push((fname.clone(), ft));
                    }
                    let concrete_args = if !mono_explicit.is_empty() {
                        mono_explicit
                    } else {
                        self.infer_generic_enum_args(
                            &enum_name,
                            &variant,
                            &[],
                            &field_tys,
                            expected,
                        )?
                    };
                    let mangled = self.instantiate_type(&enum_name, &concrete_args, depth + 1)?;
                    *name = format!("{mangled}::{variant}");
                    type_args.clear();
                    return Ok(TypeRef::Named(mangled));
                }

                // Case 2: Generic struct / `ref struct` literal `Box { value: 42 }` or `Box<Int> { value: 42 }`
                if let Some(template) = self.generic_structs.get(name.as_str()).cloned() {
                    let mut field_tys = Vec::with_capacity(fields.len());
                    for (fname, fexpr) in fields.iter_mut() {
                        let ft = self.monomorphize_sexpr(fexpr, env, None, depth)?;
                        field_tys.push((fname.clone(), ft));
                    }
                    let concrete_args = if !mono_explicit.is_empty() {
                        mono_explicit
                    } else {
                        self.infer_generic_struct_args(&template, &field_tys, expected)?
                    };
                    let mangled =
                        self.instantiate_type(&template.name, &concrete_args, depth + 1)?;
                    *name = mangled.clone();
                    type_args.clear();
                    return Ok(TypeRef::Named(mangled));
                }

                if !mono_explicit.is_empty() {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: '{}' is not generic and takes 0 type arguments",
                        name
                    )));
                }
                for (_, fexpr) in fields.iter_mut() {
                    self.monomorphize_sexpr(fexpr, env, None, depth)?;
                }
                let ty_name = name.split_once("::").map(|(e, _)| e).unwrap_or(name);
                Ok(TypeRef::Named(ty_name.to_string()))
            }
            SExpr::VariantUnit {
                enum_name,
                type_args,
                variant,
            } => {
                let mut mono_explicit = Vec::with_capacity(type_args.len());
                for ta in type_args.iter() {
                    mono_explicit.push(self.monomorphize_type_ref(ta, depth)?);
                }
                if self.generic_enums.contains_key(enum_name.as_str()) {
                    let concrete_args = if !mono_explicit.is_empty() {
                        mono_explicit
                    } else {
                        self.infer_generic_enum_args(enum_name, variant, &[], &[], expected)?
                    };
                    let mangled = self.instantiate_type(enum_name, &concrete_args, depth + 1)?;
                    *enum_name = mangled.clone();
                    type_args.clear();
                    return Ok(TypeRef::Named(mangled));
                }
                if !mono_explicit.is_empty() {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: enum '{enum_name}' is not generic and takes 0 type arguments"
                    )));
                }
                Ok(TypeRef::Named(enum_name.clone()))
            }
            SExpr::VariantTuple {
                enum_name,
                type_args,
                variant,
                args,
            } => {
                let mut mono_explicit = Vec::with_capacity(type_args.len());
                for ta in type_args.iter() {
                    mono_explicit.push(self.monomorphize_type_ref(ta, depth)?);
                }
                if self.generic_enums.contains_key(enum_name.as_str()) {
                    let mut arg_tys = Vec::with_capacity(args.len());
                    for a in args.iter_mut() {
                        arg_tys.push(self.monomorphize_sexpr(a, env, None, depth)?);
                    }
                    let concrete_args = if !mono_explicit.is_empty() {
                        mono_explicit
                    } else {
                        self.infer_generic_enum_args(enum_name, variant, &arg_tys, &[], expected)?
                    };
                    let mangled = self.instantiate_type(enum_name, &concrete_args, depth + 1)?;
                    *enum_name = mangled.clone();
                    type_args.clear();
                    return Ok(TypeRef::Named(mangled));
                }
                if !mono_explicit.is_empty() {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: enum '{enum_name}' is not generic and takes 0 type arguments"
                    )));
                }
                for a in args.iter_mut() {
                    self.monomorphize_sexpr(a, env, None, depth)?;
                }
                Ok(TypeRef::Named(enum_name.clone()))
            }
            SExpr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.monomorphize_sexpr(cond, env, None, depth)?;
                let tt = self.monomorphize_sexpr(then_expr, env, expected, depth)?;
                let _ = self.monomorphize_sexpr(else_expr, env, expected, depth)?;
                Ok(tt)
            }
            SExpr::Match { scrutinee, arms } => {
                let scr_ty = self.monomorphize_sexpr(scrutinee, env, None, depth)?;
                self.monomorphize_match_arms(arms, &scr_ty, env, None, expected, depth)
            }
            SExpr::Pipe { left, right } => {
                self.monomorphize_sexpr(left, env, None, depth)?;
                self.monomorphize_sexpr(right, env, expected, depth)
            }
            SExpr::Object(fields) => {
                for (_, v) in fields {
                    self.monomorphize_sexpr(v, env, None, depth)?;
                }
                Ok(TypeRef::Scalar(ScalarKind::Any))
            }
        }
    }

    fn enqueue_new_contract_execs(
        &mut self,
        new_names: Vec<String>,
        depth: usize,
    ) -> Result<(), GraphemeError> {
        for n in new_names {
            if let Some(mut f) = self.concrete_execs.get(&n).cloned() {
                self.monomorphize_exec_signature(&mut f, depth + 1)?;
                self.concrete_execs.insert(n.clone(), f);
                self.exec_queue.push_back((n, depth + 1));
            }
        }
        Ok(())
    }

    fn monomorphize_method_call(
        &mut self,
        expr: &mut SExpr,
        env: &HashMap<String, TypeRef>,
        expected: Option<&TypeRef>,
        depth: usize,
    ) -> Result<TypeRef, GraphemeError> {
        let (rty, arg_tys, method_name, recv_clone, args_clone) = {
            let SExpr::MethodCall {
                receiver,
                method,
                args,
            } = expr
            else {
                unreachable!()
            };
            let rty = self.monomorphize_sexpr(receiver, env, None, depth)?;
            let mut arg_tys = Vec::with_capacity(args.len());
            for (_, a) in args.iter_mut() {
                arg_tys.push(self.monomorphize_sexpr(a, env, None, depth)?);
            }
            if is_builtin_method(&rty, method) {
                return Ok(infer_method_return_type(&rty, method, &arg_tys));
            }
            (
                rty,
                arg_tys,
                method.clone(),
                receiver.as_ref().clone(),
                args.clone(),
            )
        };

        // Built-in scalar Display/Debug/Clone convenience when calling `.Format()`/`.Inspect()`/`.Clone()` on primitives.
        if matches!(
            crate::contracts::unwrap_ref(&rty),
            TypeRef::Scalar(k)
                if matches!(k, ScalarKind::String | ScalarKind::Bool | ScalarKind::Char)
                    || k.is_numeric()
        ) && args_clone.is_empty()
        {
            if matches!(method_name.as_str(), "Format" | "Inspect") {
                if matches!(
                    crate::contracts::unwrap_ref(&rty),
                    TypeRef::Scalar(ScalarKind::String)
                ) {
                    *expr = recv_clone;
                } else {
                    *expr = SExpr::MethodCall {
                        receiver: Box::new(recv_clone),
                        method: "to_string".to_string(),
                        args: Vec::new(),
                    };
                }
                return Ok(TypeRef::Scalar(ScalarKind::String));
            }
            if method_name == "Clone" {
                *expr = recv_clone;
                return Ok(crate::contracts::unwrap_ref(&rty).clone());
            }
        }

        let (resolved_opt, new_names) = self.contracts.resolve_concrete_method(
            &rty,
            &method_name,
            &self.origin_map,
            &mut self.concrete_execs,
            &mut self.pending_proofs,
        )?;
        self.enqueue_new_contract_execs(new_names, depth)?;

        if let Some(target) = resolved_opt {
            let recv_arg = match target.receiver {
                crate::contracts::ReceiverMode::None => {
                    return Err(GraphemeError::type_error(format!(
                        "error[invalid_method_call]: '{method_name}' is an associated function with no receiver; call it via Type::{method_name}(...)"
                    )));
                }
                crate::contracts::ReceiverMode::Mut => {
                    if matches!(rty, TypeRef::Ref(_)) {
                        return Err(GraphemeError::type_error(format!(
                            "error[immutable_receiver]: cannot call mutating method '{method_name}' on read-only borrow '{}'",
                            type_ref_label(&rty)
                        )));
                    }
                    SExpr::MutArg(Box::new(recv_clone))
                }
                crate::contracts::ReceiverMode::Ref => {
                    if matches!(rty, TypeRef::Ref(_)) {
                        recv_clone
                    } else {
                        SExpr::Ref(Box::new(recv_clone))
                    }
                }
                crate::contracts::ReceiverMode::Owned => recv_clone,
            };

            let extra_params = if target.params.first().is_some_and(|p| p.name == "self") {
                &target.params[1..]
            } else {
                &target.params[..]
            };
            let mut named_args = Vec::with_capacity(args_clone.len() + 1);
            named_args.push(("self".to_string(), recv_arg));
            bind_method_args(&method_name, extra_params, &args_clone, &mut named_args)?;

            *expr = SExpr::Call {
                module: None,
                name: target.callee_name,
                type_args: Vec::new(),
                args: named_args,
            };
            if target.is_generic_free_op {
                return self.monomorphize_sexpr(expr, env, expected, depth + 1);
            }
            return self.monomorphize_type_ref(&target.output, depth);
        }

        Ok(infer_method_return_type(&rty, &method_name, &arg_tys))
    }

    fn monomorphize_variant_tuple(
        &mut self,
        expr: &mut SExpr,
        env: &HashMap<String, TypeRef>,
        expected: Option<&TypeRef>,
        depth: usize,
    ) -> Result<TypeRef, GraphemeError> {
        let (lhs, method, mono_explicit, arg_tys, args_clone) = {
            let SExpr::VariantTuple {
                enum_name,
                type_args,
                variant,
                args,
            } = expr
            else {
                unreachable!()
            };
            let mut mono_explicit = Vec::with_capacity(type_args.len());
            for ta in type_args.iter() {
                mono_explicit.push(self.monomorphize_type_ref(ta, depth)?);
            }
            if self.generic_enums.contains_key(enum_name.as_str()) {
                let mut arg_tys = Vec::with_capacity(args.len());
                for a in args.iter_mut() {
                    arg_tys.push(self.monomorphize_sexpr(a, env, None, depth)?);
                }
                let concrete_args = if !mono_explicit.is_empty() {
                    mono_explicit
                } else {
                    self.infer_generic_enum_args(enum_name, variant, &arg_tys, &[], expected)?
                };
                let mangled = self.instantiate_type(enum_name, &concrete_args, depth + 1)?;
                *enum_name = mangled.clone();
                type_args.clear();
                return Ok(TypeRef::Named(mangled));
            }
            if self.concrete_enums.contains_key(enum_name.as_str()) {
                if !mono_explicit.is_empty() {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_type_arity]: enum '{enum_name}' is not generic and takes 0 type arguments"
                    )));
                }
                for a in args.iter_mut() {
                    self.monomorphize_sexpr(a, env, None, depth)?;
                }
                return Ok(TypeRef::Named(enum_name.clone()));
            }
            let mut arg_tys = Vec::with_capacity(args.len());
            for a in args.iter_mut() {
                arg_tys.push(self.monomorphize_sexpr(a, env, None, depth)?);
            }
            (
                enum_name.clone(),
                variant.clone(),
                mono_explicit,
                arg_tys,
                args.clone(),
            )
        };

        if !mono_explicit.is_empty() && self.generic_structs.contains_key(&lhs) {
            let _ = self.instantiate_type(&lhs, &mono_explicit, depth + 1)?;
        }
        let (resolved_opt, new_names) = self.contracts.resolve_associated_call(
            &lhs,
            &mono_explicit,
            &method,
            arg_tys.first(),
            &self.origin_map,
            &mut self.concrete_execs,
            &mut self.pending_proofs,
        )?;
        self.enqueue_new_contract_execs(new_names, depth)?;

        if let Some(target) = resolved_opt {
            if args_clone.len() != target.params.len() {
                return Err(GraphemeError::type_error(format!(
                    "error[wrong_arity]: '{lhs}::{method}' expects {} argument(s), found {}",
                    target.params.len(),
                    args_clone.len()
                )));
            }
            let mut named_args = Vec::with_capacity(args_clone.len());
            for (idx, (param, arg_expr)) in target.params.iter().zip(args_clone.iter()).enumerate()
            {
                let mut a = arg_expr.clone();
                if idx == 0 && param.name == "self" {
                    match target.receiver {
                        crate::contracts::ReceiverMode::Ref
                            if !matches!(arg_tys.first(), Some(TypeRef::Ref(_)))
                                && !matches!(a, SExpr::Ref(_)) =>
                        {
                            a = SExpr::Ref(Box::new(a));
                        }
                        crate::contracts::ReceiverMode::Mut if !matches!(a, SExpr::MutArg(_)) => {
                            a = SExpr::MutArg(Box::new(a));
                        }
                        _ => {}
                    }
                }
                named_args.push((param.name.clone(), a));
            }
            *expr = SExpr::Call {
                module: None,
                name: target.callee_name,
                type_args: Vec::new(),
                args: named_args,
            };
            return self.monomorphize_type_ref(&target.output, depth);
        }

        if !mono_explicit.is_empty() {
            return Err(GraphemeError::type_error(format!(
                "error[wrong_type_arity]: '{lhs}' is not generic and takes 0 type arguments"
            )));
        }
        Ok(TypeRef::Named(lhs))
    }

    // ── Test Block Monomorphization ───────────────────────────

    fn monomorphize_test_def(&mut self, test: &mut TestDef) -> Result<(), GraphemeError> {
        let mut locals: HashMap<String, TypeRef> = HashMap::new();
        self.monomorphize_test_stmts(&mut test.body, &mut locals)
    }

    fn monomorphize_test_stmts(
        &mut self,
        stmts: &mut [TestStmt],
        locals: &mut HashMap<String, TypeRef>,
    ) -> Result<(), GraphemeError> {
        for stmt in stmts {
            match stmt {
                TestStmt::Let {
                    name,
                    run_call,
                    expr,
                    ..
                } => {
                    if let Some(call) = run_call {
                        let ret_ty = self.monomorphize_test_run_call(call, locals)?;
                        locals.insert(name.clone(), ret_ty);
                    } else if let Some(e) = expr {
                        let t = self.monomorphize_test_expr(e, locals)?;
                        locals.insert(name.clone(), t);
                    }
                }
                TestStmt::Run { call, .. } => {
                    self.monomorphize_test_run_call(call, locals)?;
                }
                TestStmt::Assert { expr, .. } => {
                    self.monomorphize_test_expr(expr, locals)?;
                }
                TestStmt::Forall { body, .. } | TestStmt::Fuzz { body, .. } => {
                    let mut inner = locals.clone();
                    self.monomorphize_test_stmts(body, &mut inner)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn monomorphize_test_run_call(
        &mut self,
        call: &mut TestRunCall,
        locals: &HashMap<String, TypeRef>,
    ) -> Result<TypeRef, GraphemeError> {
        let mut arg_tys = HashMap::new();
        for (k, v) in &mut call.args {
            let t = self.monomorphize_test_expr(v, locals)?;
            arg_tys.insert(k.clone(), t);
        }
        let Some(target) = call.target.as_deref() else {
            return Ok(TypeRef::Scalar(ScalarKind::Any));
        };
        if let Some(callee) = self.generic_execs.get(target).cloned() {
            let concrete_args = if !call.type_args.is_empty() {
                let mut out = Vec::with_capacity(call.type_args.len());
                for ta in &call.type_args {
                    out.push(self.monomorphize_type_ref(ta, 0)?);
                }
                out
            } else {
                let subst = self.resolve_callee_subst_in_scope(&callee, &[], &arg_tys, None)?;
                let mut out = Vec::with_capacity(callee.type_params.len());
                for tp in &callee.type_params {
                    let Some(bound) = subst.get(&tp.name) else {
                        return Err(GraphemeError::type_error(format!(
                            "error[cannot_infer_type_args]: cannot infer type parameter '{}' for `run {}`; pass explicit type arguments like `run {}<...>(...)`",
                            tp.name, callee.name, callee.name
                        )));
                    };
                    out.push(self.monomorphize_type_ref(bound, 0)?);
                }
                out
            };
            let mangled = self.instantiate_executable(&callee.name, &concrete_args, 0)?;
            call.target = Some(mangled.clone());
            call.type_args.clear();
            return Ok(self.concrete_execs[&mangled]
                .output_type
                .clone()
                .unwrap_or(TypeRef::Scalar(ScalarKind::Any)));
        }
        if !call.type_args.is_empty() {
            return Err(GraphemeError::type_error(format!(
                "error[wrong_type_arity]: '{}' is not generic and takes 0 type arguments",
                target
            )));
        }
        Ok(self
            .concrete_execs
            .get(target)
            .and_then(|e| e.output_type.clone())
            .unwrap_or(TypeRef::Scalar(ScalarKind::Any)))
    }

    fn monomorphize_test_expr(
        &mut self,
        expr: &mut TestExpr,
        locals: &HashMap<String, TypeRef>,
    ) -> Result<TypeRef, GraphemeError> {
        match expr {
            TestExpr::Value(v) => Ok(match v {
                Value::Symbol(s) => locals
                    .get(s)
                    .cloned()
                    .unwrap_or_else(|| infer_plain_value_type(v)),
                other => infer_plain_value_type(other),
            }),
            TestExpr::List(items) => {
                let mut elem = TypeRef::Scalar(ScalarKind::Any);
                for it in items {
                    let t = self.monomorphize_test_expr(it, locals)?;
                    if matches!(elem, TypeRef::Scalar(ScalarKind::Any)) {
                        elem = t;
                    }
                }
                Ok(TypeRef::List(Box::new(elem)))
            }
            TestExpr::Tuple(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(self.monomorphize_test_expr(it, locals)?);
                }
                Ok(TypeRef::Tuple(out))
            }
            TestExpr::Fails(call) | TestExpr::Throws { call, .. } => {
                self.monomorphize_test_run_call(call, locals)?;
                Ok(TypeRef::Scalar(ScalarKind::Bool))
            }
            TestExpr::Binary { left, right, .. } => {
                self.monomorphize_test_expr(left, locals)?;
                self.monomorphize_test_expr(right, locals)?;
                Ok(TypeRef::Scalar(ScalarKind::Bool))
            }
            TestExpr::Unary { expr, .. } => self.monomorphize_test_expr(expr, locals),
            TestExpr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.monomorphize_test_expr(cond, locals)?;
                let tt = self.monomorphize_test_expr(then_expr, locals)?;
                self.monomorphize_test_expr(else_expr, locals)?;
                Ok(tt)
            }
            TestExpr::StructLit { name, fields } => {
                let mut ftys = Vec::with_capacity(fields.len());
                for (k, v) in fields {
                    let t = self.monomorphize_test_expr(v, locals)?;
                    ftys.push((k.clone(), t));
                }
                if let Some(template) = self.generic_structs.get(name.as_str()).cloned() {
                    let args = self.infer_generic_struct_args(&template, &ftys, None)?;
                    let mangled = self.instantiate_type(&template.name, &args, 0)?;
                    *name = mangled.clone();
                    return Ok(TypeRef::Named(mangled));
                }
                Ok(TypeRef::Named(name.clone()))
            }
            TestExpr::VariantTuple {
                enum_name,
                variant,
                args,
            } => {
                let mut atys = Vec::with_capacity(args.len());
                for a in args {
                    atys.push(self.monomorphize_test_expr(a, locals)?);
                }
                if self.generic_enums.contains_key(enum_name.as_str())
                    && let Ok(cargs) =
                        self.infer_generic_enum_args(enum_name, variant, &atys, &[], None)
                {
                    let mangled = self.instantiate_type(enum_name, &cargs, 0)?;
                    *enum_name = mangled.clone();
                    return Ok(TypeRef::Named(mangled));
                }
                Ok(TypeRef::Named(enum_name.clone()))
            }
            TestExpr::VariantRecord {
                enum_name,
                variant,
                fields,
            } => {
                let mut ftys = Vec::with_capacity(fields.len());
                for (k, v) in fields {
                    let t = self.monomorphize_test_expr(v, locals)?;
                    ftys.push((k.clone(), t));
                }
                if self.generic_enums.contains_key(enum_name.as_str())
                    && let Ok(cargs) =
                        self.infer_generic_enum_args(enum_name, variant, &[], &ftys, None)
                {
                    let mangled = self.instantiate_type(enum_name, &cargs, 0)?;
                    *enum_name = mangled.clone();
                    return Ok(TypeRef::Named(mangled));
                }
                Ok(TypeRef::Named(enum_name.clone()))
            }
            TestExpr::MethodCall {
                receiver,
                method,
                args,
            } => {
                let rty = self.monomorphize_test_expr(receiver, locals)?;
                let mut atys = Vec::with_capacity(args.len());
                for a in args {
                    atys.push(self.monomorphize_test_expr(a, locals)?);
                }
                Ok(infer_method_return_type(&rty, method, &atys))
            }
            TestExpr::Map(entries) => {
                let mut kt = TypeRef::Scalar(ScalarKind::Any);
                let mut vt = TypeRef::Scalar(ScalarKind::Any);
                for (k, v) in entries {
                    let k_t = self.monomorphize_test_expr(k, locals)?;
                    let v_t = self.monomorphize_test_expr(v, locals)?;
                    if matches!(kt, TypeRef::Scalar(ScalarKind::Any)) {
                        kt = k_t;
                    }
                    if matches!(vt, TypeRef::Scalar(ScalarKind::Any)) {
                        vt = v_t;
                    }
                }
                Ok(TypeRef::Map(Box::new(kt), Box::new(vt)))
            }
            TestExpr::Set(items) => {
                let mut et = TypeRef::Scalar(ScalarKind::Any);
                for it in items {
                    let t = self.monomorphize_test_expr(it, locals)?;
                    if matches!(et, TypeRef::Scalar(ScalarKind::Any)) {
                        et = t;
                    }
                }
                Ok(TypeRef::Set(Box::new(et)))
            }
            TestExpr::Object(fields) => {
                for (_, v) in fields {
                    self.monomorphize_test_expr(v, locals)?;
                }
                Ok(TypeRef::Scalar(ScalarKind::Any))
            }
            TestExpr::TupleIndex { tuple, index } => {
                let tty = self.monomorphize_test_expr(tuple, locals)?;
                if let TypeRef::Tuple(es) = tty
                    && let Some(el) = es.get(*index)
                {
                    return Ok(el.clone());
                }
                Ok(TypeRef::Scalar(ScalarKind::Any))
            }
            _ => Ok(TypeRef::Scalar(ScalarKind::Any)),
        }
    }

    // ── Inference Helpers ─────────────────────────────────────

    /// Expand a mangled concrete type `Result__Int__String` back to `TypeRef::Generic { name: "Result", args: [Int, String] }`
    /// so structural unification matches generic parameter/return signatures seamlessly!
    fn expand_origin_type(&self, ty: &TypeRef) -> TypeRef {
        match ty {
            TypeRef::Named(name) => {
                if let Some((base, args)) = self.origin_map.get(name) {
                    TypeRef::Generic {
                        name: base.clone(),
                        args: args.iter().map(|a| self.expand_origin_type(a)).collect(),
                    }
                } else {
                    TypeRef::Named(name.clone())
                }
            }
            TypeRef::List(i) => TypeRef::List(Box::new(self.expand_origin_type(i))),
            TypeRef::Optional(i) => TypeRef::Optional(Box::new(self.expand_origin_type(i))),
            TypeRef::Ref(i) => TypeRef::Ref(Box::new(self.expand_origin_type(i))),
            TypeRef::Set(i) => TypeRef::Set(Box::new(self.expand_origin_type(i))),
            TypeRef::Id(i) => TypeRef::Id(Box::new(self.expand_origin_type(i))),
            TypeRef::Map(k, v) => TypeRef::Map(
                Box::new(self.expand_origin_type(k)),
                Box::new(self.expand_origin_type(v)),
            ),
            TypeRef::Tuple(es) => {
                TypeRef::Tuple(es.iter().map(|e| self.expand_origin_type(e)).collect())
            }
            TypeRef::Generic { name, args } => TypeRef::Generic {
                name: name.clone(),
                args: args.iter().map(|a| self.expand_origin_type(a)).collect(),
            },
            TypeRef::Scalar(s) => TypeRef::Scalar(*s),
        }
    }

    fn resolve_callee_subst_in_scope(
        &self,
        callee: &HirExecutable,
        explicit: &[TypeRef],
        arg_tys: &HashMap<String, TypeRef>,
        expected_ret: Option<&TypeRef>,
    ) -> Result<HashMap<String, TypeRef>, GraphemeError> {
        if !explicit.is_empty() {
            if explicit.len() != callee.type_params.len() {
                return Err(GraphemeError::type_error(format!(
                    "error[wrong_type_arity]: '{}' expects {} type argument(s), found {}",
                    callee.name,
                    callee.type_params.len(),
                    explicit.len()
                )));
            }
            return Ok(build_subst(&callee.type_params, explicit));
        }

        let param_names: HashSet<&str> =
            callee.type_params.iter().map(|p| p.name.as_str()).collect();
        let mut subst = HashMap::new();
        for p in &callee.params {
            if let Some(at) = arg_tys.get(&p.name) {
                let expanded = self.expand_origin_type(at);
                unify_type_ref(&p.type_ref, &expanded, &param_names, &mut subst);
            }
        }
        if let (Some(out_pat), Some(exp)) = (&callee.output_type, expected_ret) {
            let expanded = self.expand_origin_type(exp);
            unify_type_ref(out_pat, &expanded, &param_names, &mut subst);
        }
        Ok(subst)
    }

    fn infer_generic_struct_args(
        &self,
        template: &HirStructDef,
        field_tys: &[(String, TypeRef)],
        expected: Option<&TypeRef>,
    ) -> Result<Vec<TypeRef>, GraphemeError> {
        let param_names: HashSet<&str> = template
            .type_params
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let mut subst = HashMap::new();
        if let Some(exp) = expected {
            let expanded = self.expand_origin_type(unwrap_ref_and_opt(exp));
            let self_pat = TypeRef::Generic {
                name: template.name.clone(),
                args: template
                    .type_params
                    .iter()
                    .map(|p| TypeRef::Named(p.name.clone()))
                    .collect(),
            };
            unify_type_ref(&self_pat, &expanded, &param_names, &mut subst);
        }
        for (fname, fty) in field_tys {
            if let Some(fdef) = template.fields.iter().find(|f| f.name == *fname) {
                let expanded = self.expand_origin_type(fty);
                unify_type_ref(&fdef.type_ref, &expanded, &param_names, &mut subst);
            }
        }
        let mut out = Vec::with_capacity(template.type_params.len());
        for tp in &template.type_params {
            let Some(bound) = subst.get(&tp.name) else {
                return Err(GraphemeError::type_error(format!(
                    "error[cannot_infer_type_args]: cannot infer type parameter '{}' for struct '{}'; supply explicit type arguments like '{}<...> {{ ... }}'",
                    tp.name, template.name, template.name
                )));
            };
            out.push(bound.clone());
        }
        Ok(out)
    }

    fn infer_generic_enum_args(
        &self,
        enum_name: &str,
        variant: &str,
        tuple_arg_tys: &[TypeRef],
        record_field_tys: &[(String, TypeRef)],
        expected: Option<&TypeRef>,
    ) -> Result<Vec<TypeRef>, GraphemeError> {
        let Some(template) = self.generic_enums.get(enum_name) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_type]: unknown generic enum '{enum_name}'"
            )));
        };
        let param_names: HashSet<&str> = template
            .type_params
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let mut subst = HashMap::new();

        if let Some(exp) = expected {
            let expanded = self.expand_origin_type(unwrap_ref_and_opt(exp));
            let self_pat = TypeRef::Generic {
                name: template.name.clone(),
                args: template
                    .type_params
                    .iter()
                    .map(|p| TypeRef::Named(p.name.clone()))
                    .collect(),
            };
            unify_type_ref(&self_pat, &expanded, &param_names, &mut subst);
        }

        if let Some(vdef) = template.variants.iter().find(|v| v.name == variant) {
            match &vdef.kind {
                EnumVariantKind::Tuple(elems) => {
                    for (pat, got) in elems.iter().zip(tuple_arg_tys.iter()) {
                        let expanded = self.expand_origin_type(got);
                        unify_type_ref(pat, &expanded, &param_names, &mut subst);
                    }
                }
                EnumVariantKind::Record(fields) => {
                    for (fname, got) in record_field_tys {
                        if let Some(fdef) = fields.iter().find(|f| f.name == *fname) {
                            let expanded = self.expand_origin_type(got);
                            unify_type_ref(&fdef.type_ref, &expanded, &param_names, &mut subst);
                        }
                    }
                }
                EnumVariantKind::Unit => {}
            }
        }

        let mut out = Vec::with_capacity(template.type_params.len());
        for tp in &template.type_params {
            let Some(bound) = subst.get(&tp.name) else {
                return Err(GraphemeError::type_error(format!(
                    "error[cannot_infer_type_args]: cannot infer type parameter '{}' for '{enum_name}::{variant}'; annotate the target type or write '{enum_name}<...>::{variant}'",
                    tp.name
                )));
            };
            out.push(bound.clone());
        }
        Ok(out)
    }

    fn field_type_of(&self, base_ty: &TypeRef, field: &str) -> TypeRef {
        match unwrap_ref_and_opt(base_ty) {
            TypeRef::Named(name) => self
                .concrete_structs
                .get(name)
                .and_then(|s| s.fields.iter().find(|f| f.name == field))
                .map(|f| f.type_ref.clone())
                .unwrap_or(TypeRef::Scalar(ScalarKind::Any)),
            TypeRef::Generic { name, args } => {
                if let Some(s) = self.generic_structs.get(name)
                    && s.type_params.len() == args.len()
                    && let Some(f) = s.fields.iter().find(|f| f.name == field)
                {
                    let subst = build_subst(&s.type_params, args);
                    return subst_type_ref(&f.type_ref, &subst);
                }
                TypeRef::Scalar(ScalarKind::Any)
            }
            _ => TypeRef::Scalar(ScalarKind::Any),
        }
    }

    fn bind_pattern_types(
        &self,
        pattern: &MatchPattern,
        scr_ty: &TypeRef,
        env: &mut HashMap<String, TypeRef>,
    ) {
        let base_scr = unwrap_ref_and_opt(scr_ty);
        match pattern {
            MatchPattern::VariantTuple {
                enum_name,
                variant,
                bindings,
            } => {
                let elems = self.variant_tuple_types(base_scr, enum_name, variant);
                for (b, t) in bindings.iter().zip(elems) {
                    if b != "_" {
                        env.insert(b.clone(), t);
                    }
                }
            }
            MatchPattern::VariantRecord {
                enum_name,
                variant,
                fields,
            } => {
                let rec = self.variant_record_types(base_scr, enum_name, variant);
                for (fname, bind) in fields {
                    if bind != "_"
                        && let Some(t) = rec.get(fname)
                    {
                        env.insert(bind.clone(), t.clone());
                    }
                }
            }
            MatchPattern::Type { name, binding } if binding != "_" => {
                env.insert(binding.clone(), TypeRef::Named(name.clone()));
            }
            _ => {}
        }
    }

    fn variant_tuple_types(&self, scr_ty: &TypeRef, pat_enum: &str, variant: &str) -> Vec<TypeRef> {
        match scr_ty {
            TypeRef::Named(name) => {
                if let Some(e) = self.concrete_enums.get(name)
                    && let Some(v) = e.variants.iter().find(|v| v.name == variant)
                    && let EnumVariantKind::Tuple(ts) = &v.kind
                {
                    return ts.clone();
                }
            }
            TypeRef::Generic { name, args } => {
                if let Some(e) = self.generic_enums.get(name)
                    && e.type_params.len() == args.len()
                    && let Some(v) = e.variants.iter().find(|v| v.name == variant)
                    && let EnumVariantKind::Tuple(ts) = &v.kind
                {
                    let subst = build_subst(&e.type_params, args);
                    return ts.iter().map(|t| subst_type_ref(t, &subst)).collect();
                }
            }
            _ => {}
        }
        if let Some(e) = self.concrete_enums.get(pat_enum)
            && let Some(v) = e.variants.iter().find(|v| v.name == variant)
            && let EnumVariantKind::Tuple(ts) = &v.kind
        {
            return ts.clone();
        }
        Vec::new()
    }

    fn variant_record_types(
        &self,
        scr_ty: &TypeRef,
        pat_enum: &str,
        variant: &str,
    ) -> HashMap<String, TypeRef> {
        match scr_ty {
            TypeRef::Named(name) => {
                if let Some(e) = self.concrete_enums.get(name)
                    && let Some(v) = e.variants.iter().find(|v| v.name == variant)
                    && let EnumVariantKind::Record(fs) = &v.kind
                {
                    return fs
                        .iter()
                        .map(|f| (f.name.clone(), f.type_ref.clone()))
                        .collect();
                }
            }
            TypeRef::Generic { name, args } => {
                if let Some(e) = self.generic_enums.get(name)
                    && e.type_params.len() == args.len()
                    && let Some(v) = e.variants.iter().find(|v| v.name == variant)
                    && let EnumVariantKind::Record(fs) = &v.kind
                {
                    let subst = build_subst(&e.type_params, args);
                    return fs
                        .iter()
                        .map(|f| (f.name.clone(), subst_type_ref(&f.type_ref, &subst)))
                        .collect();
                }
            }
            _ => {}
        }
        if let Some(e) = self.concrete_enums.get(pat_enum)
            && let Some(v) = e.variants.iter().find(|v| v.name == variant)
            && let EnumVariantKind::Record(fs) = &v.kind
        {
            return fs
                .iter()
                .map(|f| (f.name.clone(), f.type_ref.clone()))
                .collect();
        }
        HashMap::new()
    }
}

// ── Pure Utilities ────────────────────────────────────────────

fn type_param_scope(params: &[TypeParam]) -> HashMap<String, Vec<TypeBound>> {
    params
        .iter()
        .map(|p| (p.name.clone(), p.bounds.clone()))
        .collect()
}

fn build_subst(params: &[TypeParam], args: &[TypeRef]) -> HashMap<String, TypeRef> {
    params
        .iter()
        .zip(args.iter())
        .map(|(p, a)| (p.name.clone(), a.clone()))
        .collect()
}

fn type_ref_uses_params(ty: &TypeRef, scope: &HashMap<String, Vec<TypeBound>>) -> bool {
    match ty {
        TypeRef::Named(n) => scope.contains_key(n),
        TypeRef::Generic { args, .. } | TypeRef::Tuple(args) => {
            args.iter().any(|a| type_ref_uses_params(a, scope))
        }
        TypeRef::List(i)
        | TypeRef::Set(i)
        | TypeRef::Id(i)
        | TypeRef::Optional(i)
        | TypeRef::Ref(i) => type_ref_uses_params(i, scope),
        TypeRef::Map(k, v) => type_ref_uses_params(k, scope) || type_ref_uses_params(v, scope),
        TypeRef::Scalar(_) => false,
    }
}

fn unwrap_ref_and_opt(ty: &TypeRef) -> &TypeRef {
    match ty {
        TypeRef::Ref(i) | TypeRef::Optional(i) => unwrap_ref_and_opt(i),
        other => other,
    }
}

fn infer_plain_value_type(v: &Value) -> TypeRef {
    match v {
        Value::String(_) => TypeRef::Scalar(ScalarKind::String),
        Value::Char(_) => TypeRef::Scalar(ScalarKind::Char),
        Value::Int(_) => TypeRef::Scalar(ScalarKind::Int),
        Value::UInt(_) => TypeRef::Scalar(ScalarKind::U64),
        Value::SizedInt { kind, .. } => TypeRef::Scalar(*kind),
        Value::Float(_) => TypeRef::Scalar(ScalarKind::Float),
        Value::SizedFloat { kind, .. } => TypeRef::Scalar(*kind),
        Value::Bool(_) => TypeRef::Scalar(ScalarKind::Bool),
        Value::None => TypeRef::Scalar(ScalarKind::None),
        Value::List(items) => {
            let el = items
                .first()
                .map(infer_plain_value_type)
                .unwrap_or(TypeRef::Scalar(ScalarKind::Any));
            TypeRef::List(Box::new(el))
        }
        Value::Tuple(items) => TypeRef::Tuple(items.iter().map(infer_plain_value_type).collect()),
        Value::Map {
            key_ty,
            val_ty,
            entries,
        } => {
            let kt = key_ty
                .as_deref()
                .cloned()
                .or_else(|| entries.first().map(|(k, _)| infer_plain_value_type(k)))
                .unwrap_or(TypeRef::Scalar(ScalarKind::Any));
            let vt = val_ty
                .as_deref()
                .cloned()
                .or_else(|| entries.first().map(|(_, v)| infer_plain_value_type(v)))
                .unwrap_or(TypeRef::Scalar(ScalarKind::Any));
            TypeRef::Map(Box::new(kt), Box::new(vt))
        }
        Value::Set { elem_ty, items } => {
            let et = elem_ty
                .as_deref()
                .cloned()
                .or_else(|| items.first().map(infer_plain_value_type))
                .unwrap_or(TypeRef::Scalar(ScalarKind::Any));
            TypeRef::Set(Box::new(et))
        }
        Value::Variant { enum_name, .. } => TypeRef::Named(enum_name.clone()),
        _ => TypeRef::Scalar(ScalarKind::Any),
    }
}

fn is_builtin_method(recv: &TypeRef, method: &str) -> bool {
    if method == "to_owned" {
        return true;
    }
    match unwrap_ref_and_opt(recv) {
        TypeRef::List(_) => matches!(
            method,
            "len"
                | "is_empty"
                | "contains"
                | "get"
                | "first"
                | "last"
                | "push"
                | "set"
                | "slice"
                | "concat"
                | "reverse"
        ),
        TypeRef::Map(_, _) => matches!(
            method,
            "len"
                | "is_empty"
                | "has"
                | "contains_key"
                | "get"
                | "set"
                | "remove"
                | "keys"
                | "values"
                | "entries"
        ),
        TypeRef::Set(_) => matches!(
            method,
            "len"
                | "is_empty"
                | "has"
                | "contains"
                | "insert"
                | "remove"
                | "union"
                | "intersection"
                | "difference"
                | "to_list"
        ),
        TypeRef::Scalar(ScalarKind::String) => matches!(
            method,
            "len"
                | "len_bytes"
                | "byte_at"
                | "char_at"
                | "char_at_byte"
                | "next_char_offset"
                | "slice_bytes"
                | "slice_chars"
                | "slice_ref"
                | "to_bytes"
                | "to_string"
                | "is_empty"
        ),
        TypeRef::Scalar(ScalarKind::Bytes) => matches!(
            method,
            "len" | "is_empty" | "to_utf8" | "get" | "slice" | "concat"
        ),
        TypeRef::Scalar(ScalarKind::Char) => matches!(
            method,
            "to_int"
                | "is_ascii_digit"
                | "is_ascii_alpha"
                | "is_ascii_alnum"
                | "is_whitespace"
                | "to_string"
        ),
        TypeRef::Scalar(k) if k.is_integer() => matches!(
            method,
            "to_string"
                | "wrapping_add"
                | "wrapping_sub"
                | "wrapping_mul"
                | "saturating_add"
                | "saturating_sub"
                | "saturating_mul"
                | "checked_add"
                | "checked_sub"
                | "checked_mul"
        ),
        TypeRef::Scalar(k) if k.is_float() || matches!(k, ScalarKind::Bool) => {
            method == "to_string"
        }
        _ => false,
    }
}

fn infer_method_return_type(recv: &TypeRef, method: &str, _args: &[TypeRef]) -> TypeRef {
    if method == "to_owned" {
        return match recv {
            TypeRef::Ref(inner) => (**inner).clone(),
            other => other.clone(),
        };
    }
    match unwrap_ref_and_opt(recv) {
        TypeRef::List(elem) => match method {
            "len" => TypeRef::Scalar(ScalarKind::Int),
            "is_empty" | "contains" => TypeRef::Scalar(ScalarKind::Bool),
            "get" | "first" | "last" => TypeRef::Optional(elem.clone()),
            "push" | "set" | "slice" | "concat" | "reverse" => TypeRef::List(elem.clone()),
            _ => TypeRef::Scalar(ScalarKind::Any),
        },
        TypeRef::Map(k, v) => match method {
            "len" => TypeRef::Scalar(ScalarKind::Int),
            "is_empty" | "has" | "contains_key" => TypeRef::Scalar(ScalarKind::Bool),
            "get" => TypeRef::Optional(v.clone()),
            "set" | "remove" => TypeRef::Map(k.clone(), v.clone()),
            "keys" => TypeRef::List(k.clone()),
            "values" => TypeRef::List(v.clone()),
            "entries" => {
                TypeRef::List(Box::new(TypeRef::Tuple(vec![(**k).clone(), (**v).clone()])))
            }
            _ => TypeRef::Scalar(ScalarKind::Any),
        },
        TypeRef::Set(elem) => match method {
            "len" => TypeRef::Scalar(ScalarKind::Int),
            "is_empty" | "has" | "contains" => TypeRef::Scalar(ScalarKind::Bool),
            "insert" | "remove" | "union" | "intersection" | "difference" => {
                TypeRef::Set(elem.clone())
            }
            "to_list" => TypeRef::List(elem.clone()),
            _ => TypeRef::Scalar(ScalarKind::Any),
        },
        TypeRef::Scalar(ScalarKind::String) => match method {
            "len" | "len_bytes" => TypeRef::Scalar(ScalarKind::Int),
            "is_empty" => TypeRef::Scalar(ScalarKind::Bool),
            "to_string" | "slice_chars" => TypeRef::Scalar(ScalarKind::String),
            "to_bytes" => TypeRef::Scalar(ScalarKind::Bytes),
            "slice_ref" => TypeRef::Optional(Box::new(TypeRef::Ref(Box::new(TypeRef::Scalar(
                ScalarKind::String,
            ))))),
            "slice_bytes" => TypeRef::Optional(Box::new(TypeRef::Scalar(ScalarKind::String))),
            "char_at" | "char_at_byte" => {
                TypeRef::Optional(Box::new(TypeRef::Scalar(ScalarKind::Char)))
            }
            "byte_at" | "next_char_offset" => {
                TypeRef::Optional(Box::new(TypeRef::Scalar(ScalarKind::Int)))
            }
            _ => TypeRef::Scalar(ScalarKind::Any),
        },
        TypeRef::Scalar(ScalarKind::Char) => match method {
            "to_int" => TypeRef::Scalar(ScalarKind::Int),
            "to_string" => TypeRef::Scalar(ScalarKind::String),
            "is_ascii_digit" | "is_ascii_alpha" | "is_ascii_alnum" | "is_whitespace" => {
                TypeRef::Scalar(ScalarKind::Bool)
            }
            _ => TypeRef::Scalar(ScalarKind::Any),
        },
        TypeRef::Scalar(k) if k.is_integer() => match method {
            "to_string" => TypeRef::Scalar(ScalarKind::String),
            "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "saturating_add"
            | "saturating_sub" | "saturating_mul" => TypeRef::Scalar(*k),
            "checked_add" | "checked_sub" | "checked_mul" => {
                TypeRef::Optional(Box::new(TypeRef::Scalar(*k)))
            }
            _ => TypeRef::Scalar(ScalarKind::Any),
        },
        TypeRef::Scalar(k) if k.is_float() || matches!(k, ScalarKind::Bool) => match method {
            "to_string" => TypeRef::Scalar(ScalarKind::String),
            _ => TypeRef::Scalar(ScalarKind::Any),
        },
        _ => TypeRef::Scalar(ScalarKind::Any),
    }
}

fn for_element_type(iter_ty: &TypeRef) -> TypeRef {
    let base = match iter_ty {
        TypeRef::Ref(inner) => inner.as_ref(),
        other => other,
    };
    match base {
        TypeRef::List(inner) | TypeRef::Set(inner) => (**inner).clone(),
        TypeRef::Map(k, v) => TypeRef::Tuple(vec![(**k).clone(), (**v).clone()]),
        TypeRef::Scalar(ScalarKind::String) => TypeRef::Scalar(ScalarKind::Char),
        TypeRef::Scalar(ScalarKind::Bytes) => TypeRef::Scalar(ScalarKind::Int),
        _ => TypeRef::Scalar(ScalarKind::Any),
    }
}

fn bind_for_vars(binding: &ForBinding, elem_ty: &TypeRef, env: &mut HashMap<String, TypeRef>) {
    match binding {
        ForBinding::Single(name) => {
            if name != "_" {
                env.insert(name.clone(), elem_ty.clone());
            }
        }
        ForBinding::Ref(name) => {
            if name != "_" {
                env.insert(name.clone(), TypeRef::Ref(Box::new(elem_ty.clone())));
            }
        }
        ForBinding::Indexed { item, index } => {
            if item != "_" {
                env.insert(item.clone(), elem_ty.clone());
            }
            if index != "_" {
                env.insert(index.clone(), TypeRef::Scalar(ScalarKind::Int));
            }
        }
        ForBinding::Tuple(names) => {
            if let TypeRef::Tuple(ts) = elem_ty {
                for (name, ty) in names.iter().zip(ts.iter()) {
                    if name != "_" {
                        env.insert(name.clone(), ty.clone());
                    }
                }
            } else {
                for name in names {
                    if name != "_" {
                        env.insert(name.clone(), TypeRef::Scalar(ScalarKind::Any));
                    }
                }
            }
        }
    }
}

fn rewrite_pattern_enum_name(pattern: &mut MatchPattern, base_enum: &str, concrete_enum: &str) {
    match pattern {
        MatchPattern::VariantUnit { enum_name, .. }
        | MatchPattern::VariantTuple { enum_name, .. }
        | MatchPattern::VariantRecord { enum_name, .. }
            if enum_name == base_enum =>
        {
            *enum_name = concrete_enum.to_string();
        }
        MatchPattern::Or(alts) => {
            for alt in alts {
                rewrite_pattern_enum_name(alt, base_enum, concrete_enum);
            }
        }
        _ => {}
    }
}

/// Recursively substitute type parameters across all `TypeRef`s inside a statement list.
pub(crate) fn subst_stmts(stmts: &mut [Stmt], subst: &HashMap<String, TypeRef>) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { ty, expr, .. } | Stmt::LetTuple { ty, expr, .. } => {
                if let Some(t) = ty {
                    *t = subst_type_ref(t, subst);
                }
                subst_sexpr(expr, subst);
            }
            Stmt::Assign { expr, .. } | Stmt::Expr { expr, .. } => subst_sexpr(expr, subst),
            Stmt::Return { expr, .. } => {
                if let Some(e) = expr {
                    subst_sexpr(e, subst);
                }
            }
            Stmt::While {
                cond, max, body, ..
            } => {
                if let Some(m) = max {
                    subst_sexpr(m, subst);
                }
                subst_sexpr(cond, subst);
                subst_stmts(body, subst);
            }
            Stmt::Loop { max, body, .. } => {
                if let Some(m) = max {
                    subst_sexpr(m, subst);
                }
                subst_stmts(body, subst);
            }
            Stmt::For { iterable, body, .. } => {
                match iterable {
                    ForIterable::Collection(e) => subst_sexpr(e, subst),
                    ForIterable::Range { start, end, .. } => {
                        subst_sexpr(start, subst);
                        subst_sexpr(end, subst);
                    }
                }
                subst_stmts(body, subst);
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                match cond {
                    Cond::Expr(e) | Cond::Is { expr: e, .. } | Cond::IsNone { expr: e } => {
                        subst_sexpr(e, subst);
                    }
                }
                subst_stmts(then_body, subst);
                if let Some(eb) = else_body {
                    subst_stmts(eb, subst);
                }
            }
            Stmt::Match {
                scrutinee, arms, ..
            } => {
                subst_sexpr(scrutinee, subst);
                for arm in arms {
                    if let Some(e) = &mut arm.expr {
                        subst_sexpr(e, subst);
                    }
                    if let Some(b) = &mut arm.block {
                        subst_stmts(b, subst);
                    }
                }
            }
            Stmt::Fail { fields, .. } => {
                for (_, e) in fields {
                    subst_sexpr(e, subst);
                }
            }
            Stmt::Assert { cond, .. } => subst_sexpr(cond, subst),
        }
    }
}

fn subst_sexpr(expr: &mut SExpr, subst: &HashMap<String, TypeRef>) {
    match expr {
        SExpr::Call {
            type_args, args, ..
        } => {
            for t in type_args {
                *t = subst_type_ref(t, subst);
            }
            for (_, a) in args {
                subst_sexpr(a, subst);
            }
        }
        SExpr::Struct {
            type_args, fields, ..
        } => {
            for t in type_args {
                *t = subst_type_ref(t, subst);
            }
            for (_, v) in fields {
                subst_sexpr(v, subst);
            }
        }
        SExpr::VariantUnit { type_args, .. } => {
            for t in type_args {
                *t = subst_type_ref(t, subst);
            }
        }
        SExpr::VariantTuple {
            type_args, args, ..
        } => {
            for t in type_args {
                *t = subst_type_ref(t, subst);
            }
            for a in args {
                subst_sexpr(a, subst);
            }
        }
        SExpr::Map {
            key_ty,
            val_ty,
            entries,
        } => {
            if let Some(k) = key_ty {
                *k = subst_type_ref(k, subst);
            }
            if let Some(v) = val_ty {
                *v = subst_type_ref(v, subst);
            }
            for (k, v) in entries {
                subst_sexpr(k, subst);
                subst_sexpr(v, subst);
            }
        }
        SExpr::Set { elem_ty, items } => {
            if let Some(e) = elem_ty {
                *e = subst_type_ref(e, subst);
            }
            for it in items {
                subst_sexpr(it, subst);
            }
        }
        SExpr::Field { base, .. }
        | SExpr::TupleIndex { tuple: base, .. }
        | SExpr::Question(base)
        | SExpr::Unary(_, base)
        | SExpr::Move(base)
        | SExpr::Ref(base)
        | SExpr::MutArg(base) => subst_sexpr(base, subst),
        SExpr::Cast { expr, target_ty } => {
            subst_sexpr(expr, subst);
            *target_ty = subst_type_ref(target_ty, subst);
        }
        SExpr::Binary(_, l, r) => {
            subst_sexpr(l, subst);
            subst_sexpr(r, subst);
        }
        SExpr::List(items) | SExpr::Tuple(items) => {
            for it in items {
                subst_sexpr(it, subst);
            }
        }
        SExpr::Object(fields) => {
            for (_, v) in fields {
                subst_sexpr(v, subst);
            }
        }
        SExpr::MethodCall { receiver, args, .. } => {
            subst_sexpr(receiver, subst);
            for (_, a) in args {
                subst_sexpr(a, subst);
            }
        }
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            subst_sexpr(cond, subst);
            subst_sexpr(then_expr, subst);
            subst_sexpr(else_expr, subst);
        }
        SExpr::Match { scrutinee, arms } => {
            subst_sexpr(scrutinee, subst);
            for arm in arms {
                if let Some(e) = &mut arm.expr {
                    subst_sexpr(e, subst);
                }
                if let Some(b) = &mut arm.block {
                    subst_stmts(b, subst);
                }
            }
        }
        SExpr::Pipe { left, right } => {
            subst_sexpr(left, subst);
            subst_sexpr(right, subst);
        }
        SExpr::Value(_) | SExpr::Name(_) => {}
    }
}
