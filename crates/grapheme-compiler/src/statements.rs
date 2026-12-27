//! `let`, `throws`, `fail`, `?`, `is`, and `match` for statement bodies.
//!
//! 0.11 pipeline ops are unchanged: parameters stay `$name`, and a pipeline
//! step is not a `T | E` value. Statement bodies use bare names. `$` there is
//! only a program-level tag binding.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::ast::{
    BinaryOp, Cond, EnumVariantDef, EnumVariantKind, ForBinding, ForIterable, MatchArm,
    MatchPattern, SExpr, ScalarKind, Stmt, TypeRef, UnaryOp, Value,
};
use crate::error::{GraphemeError, SpanGuard};
use crate::hir::{HirExecutable, HirParam, HirProgram, HirStructField};
use crate::types::{Type, coalesce_type, is_assignable, merge_branch_types, type_ref_label};

pub(crate) fn builtin_type_names() -> impl Iterator<Item = &'static str> {
    ["CapabilityError", "Timeout", "CapabilityStatus"].into_iter()
}

pub(crate) fn check(hir: &HirProgram) -> Result<(), GraphemeError> {
    let cx = Check::new(hir)?;
    cx.check_error_defs()?;
    cx.check_ref_quarantine()?;
    for def in &hir.executable_defs {
        cx.check_executable(def)?;
    }
    crate::ownership::check(hir)?;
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
    enum_variants: HashMap<String, Vec<EnumVariantDef>>,
    unit_enums: HashSet<String>,
    structs: HashMap<String, Vec<Field>>,
    ref_structs: HashSet<String>,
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

        let mut enum_variants: HashMap<String, Vec<EnumVariantDef>> = hir
            .enum_defs
            .iter()
            .map(|item| {
                let variants = if !item.variants.is_empty() {
                    item.variants.clone()
                } else {
                    item.members
                        .iter()
                        .map(|m| EnumVariantDef {
                            name: m.clone(),
                            kind: EnumVariantKind::Unit,
                        })
                        .collect()
                };
                (item.name.clone(), variants)
            })
            .collect();
        enum_variants.insert(
            "CapabilityStatus".to_string(),
            vec![
                EnumVariantDef {
                    name: "failed".to_string(),
                    kind: EnumVariantKind::Unit,
                },
                EnumVariantDef {
                    name: "indeterminate".to_string(),
                    kind: EnumVariantKind::Unit,
                },
            ],
        );

        let mut unit_enums: HashSet<String> = hir
            .enum_defs
            .iter()
            .filter(|item| item.is_unit_only())
            .map(|item| item.name.clone())
            .collect();
        unit_enums.insert("CapabilityStatus".to_string());

        let structs = hir
            .struct_defs
            .iter()
            .map(|item| (item.name.clone(), fields_of(&item.fields, true)))
            .collect();

        let ref_structs: HashSet<String> = hir
            .struct_defs
            .iter()
            .filter(|item| item.is_ref)
            .map(|item| item.name.clone())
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
            enum_variants,
            unit_enums,
            structs,
            ref_structs,
            ops,
        })
    }

    fn contains_ref_type(&self, ty: &Type) -> bool {
        ty.contains_ref(&|name| self.ref_structs.contains(name))
    }

    fn check_ref_quarantine(&self) -> Result<(), GraphemeError> {
        for s in &self.hir.struct_defs {
            if !s.is_ref {
                for f in &s.fields {
                    let fty = Type::from_type_ref(&f.type_ref);
                    if self.contains_ref_type(&fty) {
                        return Err(GraphemeError::type_error(format!(
                            "error[ref_escape]: regular struct '{}' cannot store borrowed field '{}: {}'; declare it as 'ref struct {}' or materialize with '.to_owned()'",
                            s.name, f.name, fty, s.name
                        )));
                    }
                }
            }
        }
        for e in &self.hir.enum_defs {
            for v in &e.variants {
                match &v.kind {
                    EnumVariantKind::Unit => {}
                    EnumVariantKind::Tuple(elems) => {
                        for elem in elems {
                            let ety = Type::from_type_ref(elem);
                            if self.contains_ref_type(&ety) {
                                return Err(GraphemeError::type_error(format!(
                                    "error[ref_escape]: enum variant '{}::{}' cannot store borrowed payload type '{}'",
                                    e.name, v.name, ety
                                )));
                            }
                        }
                    }
                    EnumVariantKind::Record(fields) => {
                        for f in fields {
                            let fty = Type::from_type_ref(&f.type_ref);
                            if self.contains_ref_type(&fty) {
                                return Err(GraphemeError::type_error(format!(
                                    "error[ref_escape]: enum variant '{}::{}' cannot store borrowed field '{}: {}'",
                                    e.name, v.name, f.name, fty
                                )));
                            }
                        }
                    }
                }
            }
        }
        for err in &self.hir.error_defs {
            for f in &err.fields {
                let fty = Type::from_type_ref(&f.type_ref);
                if self.contains_ref_type(&fty) {
                    return Err(GraphemeError::type_error(format!(
                        "error[ref_escape]: error '{}' cannot store borrowed field '{}: {}'",
                        err.name, f.name, fty
                    )));
                }
            }
        }
        for store in &self.hir.stores {
            for f in &store.fields {
                let fty = Type::from_type_ref(&f.type_ref);
                if self.contains_ref_type(&fty) {
                    return Err(GraphemeError::type_error(format!(
                        "error[ref_escape]: state store '{}' cannot store borrowed field '{}: {}'",
                        store.name, f.name, fty
                    )));
                }
            }
        }
        Ok(())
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
            TypeRef::Scalar(_) => Ok(()),
            TypeRef::Generic { args, .. } => {
                for arg in args {
                    self.known_type(arg)?;
                }
                Ok(())
            }
            TypeRef::Ref(inner) => self.known_type(inner),
            TypeRef::Id(entity) => self.known_type(entity),
            TypeRef::Optional(inner) => self.known_type(inner),
            TypeRef::List(inner) => {
                self.known_type(inner)?;
                let inner_ty = Type::from_type_ref(inner);
                if self.contains_ref_type(&inner_ty) {
                    return Err(GraphemeError::type_error(format!(
                        "error[ref_escape]: list type '[{inner_ty}]' cannot store borrowed values"
                    )));
                }
                Ok(())
            }
            TypeRef::Tuple(elems) => {
                for elem in elems {
                    self.known_type(elem)?;
                }
                Ok(())
            }
            TypeRef::Map(k, v) => {
                self.known_type(k)?;
                self.known_type(v)?;
                let kt = Type::from_type_ref(k);
                let vt = Type::from_type_ref(v);
                if self.contains_ref_type(&kt) || self.contains_ref_type(&vt) {
                    return Err(GraphemeError::type_error(format!(
                        "error[ref_escape]: Map<{kt}, {vt}> cannot store borrowed values"
                    )));
                }
                crate::types::validate_type_ref_keyability(type_ref, &|name| {
                    self.unit_enums.contains(name)
                })
                .map_err(GraphemeError::type_error)
            }
            TypeRef::Set(elem) => {
                self.known_type(elem)?;
                let et = Type::from_type_ref(elem);
                if self.contains_ref_type(&et) {
                    return Err(GraphemeError::type_error(format!(
                        "error[ref_escape]: Set<{et}> cannot store borrowed values"
                    )));
                }
                crate::types::validate_type_ref_keyability(type_ref, &|name| {
                    self.unit_enums.contains(name)
                })
                .map_err(GraphemeError::type_error)
            }
            TypeRef::Named(name) => {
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
        for anchor in &def.return_on {
            if !def.params.iter().any(|p| &p.name == anchor) {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_anchor]: return lifetime anchor 'on {anchor}' on '{}' does not match any parameter",
                    def.name
                )));
            }
        }
        if let Some(output_ref) = &def.output_type {
            let output_ty = Type::from_type_ref(output_ref);
            if self.contains_ref_type(&output_ty) && def.return_on.is_empty() {
                return Err(GraphemeError::type_error(format!(
                    "error[missing_on_contract]: '{}' returns borrowed type '{}' without an 'on <param>' lifetime contract",
                    def.name, output_ty
                )));
            }
        }
        let statement_body = !def.statements.is_empty();
        if statement_body {
            if let Some(output_ref) = &def.output_type {
                self.known_type(output_ref)?;
            }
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
                loop_depth: 0,
            };
            fun.check_params()?;
            fun.check_stmts(&def.statements)?;
        } else if def.data_query.is_some() || def.data_mutation.is_some() {
            // Relational data queries/mutations are type-checked in `databases.rs`
            // and declare bare parameters in their signature (referenced as `$param` in body).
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
            let TypeRef::Named(name) = type_ref else {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_type]: throws expects an error type, found {}",
                    type_ref_label(type_ref)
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
        let Some(TypeRef::Named(name)) = &def.input_type else {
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
                    success = self.result_success(callee),
                )));
            }
        }
        Ok(())
    }

    fn result_success(&self, def: &HirExecutable) -> Type {
        if let Some(output) = &def.output_type {
            Type::from_type_ref(output)
        } else if let Some(input) = &def.input_type {
            Type::from_type_ref(input)
        } else {
            Type::Any
        }
    }

    fn error_list(&self, def: &HirExecutable) -> String {
        def.throws
            .iter()
            .map(type_ref_label)
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

#[derive(Default)]
struct MatchCheckState {
    seen: BTreeSet<String>,
    seen_variants: BTreeSet<String>,
    seen_literals: BTreeSet<String>,
    seen_bool_true: bool,
    seen_bool_false: bool,
    seen_none: bool,
    wildcard: bool,
}

fn pattern_has_bindings(pattern: &MatchPattern) -> bool {
    match pattern {
        MatchPattern::Wildcard
        | MatchPattern::None
        | MatchPattern::Literal(_)
        | MatchPattern::VariantUnit { .. } => false,
        MatchPattern::Type { binding, .. } => binding != "_",
        MatchPattern::VariantTuple { bindings, .. } => bindings.iter().any(|b| b != "_"),
        MatchPattern::VariantRecord { fields, .. } => fields.iter().any(|(_, b)| b != "_"),
        MatchPattern::Or(alts) => alts.iter().any(pattern_has_bindings),
    }
}

struct Local {
    name: String,
    ty: Ty,
    mutable: bool,
    depth: usize,
}

struct FnCheck<'a> {
    cx: &'a Check<'a>,
    def: &'a HirExecutable,
    throws: BTreeSet<String>,
    fields: Vec<(String, TypeRef)>,
    locals: Vec<Local>,
    depth: usize,
    loop_depth: usize,
}

impl FnCheck<'_> {
    fn is_binding_mutable(&self, name: &str) -> bool {
        if let Some(local) = self.locals.iter().rev().find(|l| l.name == name) {
            return local.mutable;
        }
        if let Some(param) = self.def.params.iter().find(|p| p.name == name) {
            return param.is_mut;
        }
        false
    }

    fn check_params(&self) -> Result<(), GraphemeError> {
        for param in &self.def.params {
            self.cx.known_type(&param.type_ref)?;
            if let Some(default) = &param.default {
                let got = Type::from_json(default);
                let expected = Type::from_type_ref(&param.type_ref);
                if !is_assignable(&got, &expected) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: parameter '{name}' is {expected}, but its default is {got}",
                        name = param.name,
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
                mutable,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                self.shadow(name)?;
                let expected = if let Some(annotation) = ty {
                    self.cx.known_type(annotation)?;
                    Some(Type::from_type_ref(annotation))
                } else {
                    None
                };
                let mut got = self.eval_expected(expr, Use::Bind, expected.as_ref())?;
                if let Some(annotation) = ty {
                    got.success = narrow(&got.success, annotation)?;
                }
                self.locals.push(Local {
                    name: name.clone(),
                    ty: got,
                    mutable: *mutable,
                    depth: self.depth,
                });
            }
            Stmt::LetTuple {
                names,
                ty,
                expr,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let mut seen_names = HashSet::new();
                for name in names {
                    if name != "_" {
                        self.shadow(name)?;
                        if !seen_names.insert(name.as_str()) {
                            return Err(GraphemeError::type_error(format!(
                                "error[shadow]: '{name}' is bound more than once in tuple destructuring"
                            )));
                        }
                    }
                }
                let expected = if let Some(annotation) = ty {
                    self.cx.known_type(annotation)?;
                    Some(Type::from_type_ref(annotation))
                } else {
                    None
                };
                let mut got = self.eval_expected(expr, Use::Value, expected.as_ref())?;
                if let Some(annotation) = ty {
                    got.success = narrow(&got.success, annotation)?;
                }
                match &got.success {
                    Type::Tuple(elems) => {
                        if elems.len() != names.len() {
                            return Err(GraphemeError::type_error(format!(
                                "error[wrong_arity]: tuple destructuring expects {} binding(s) for {}, found {}",
                                elems.len(),
                                got.success,
                                names.len()
                            )));
                        }
                        for (name, elem_ty) in names.iter().zip(elems.iter()) {
                            if name != "_" {
                                self.locals.push(Local {
                                    name: name.clone(),
                                    ty: Ty::plain(elem_ty.clone()),
                                    mutable: false,
                                    depth: self.depth,
                                });
                            }
                        }
                    }
                    Type::Any | Type::Json => {
                        for name in names {
                            if name != "_" {
                                self.locals.push(Local {
                                    name: name.clone(),
                                    ty: Ty::any(),
                                    mutable: false,
                                    depth: self.depth,
                                });
                            }
                        }
                    }
                    other => {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: cannot destructure non-tuple type {other} into a tuple"
                        )));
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
                let mut place_ty = self.lookup(target, None)?;
                if !self.is_binding_mutable(target) {
                    return Err(GraphemeError::type_error(format!(
                        "error[immutable_assign]: cannot assign to immutable binding '{target}'; declare it with 'let mut' or a 'mut' parameter"
                    )));
                }
                if !fields.is_empty() && matches!(place_ty.success, Type::Ref(_)) {
                    return Err(GraphemeError::type_error(format!(
                        "error[immutable_assign]: cannot mutate field through read-only borrow '{target}'"
                    )));
                }
                for field in fields {
                    place_ty = self.field_type(&place_ty, field)?;
                }
                let val_ty = self.eval_expected(expr, Use::Value, Some(&place_ty.success))?;
                if !is_assignable(&val_ty.success, &place_ty.success) {
                    let place_label = if fields.is_empty() {
                        target.clone()
                    } else {
                        format!("{target}.{}", fields.join("."))
                    };
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: cannot assign {} to '{place_label}' of type {}",
                        val_ty.render(),
                        place_ty.render()
                    )));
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
                    let max_ty = self.eval(max_expr, Use::Value)?;
                    if !is_assignable(&max_ty.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: @max(...) bound must be Int, found {}",
                            max_ty.render()
                        )));
                    }
                }
                let cond_ty = self.eval(cond, Use::Value)?;
                if !matches!(cond_ty.success, Type::Bool | Type::Any | Type::Json) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: while condition must be Bool, found {}",
                        cond_ty.render()
                    )));
                }
                self.in_loop_block(body, Vec::new())?;
            }
            Stmt::Loop { max, body, span } => {
                let _guard = SpanGuard::for_pos(*span);
                if let Some(max_expr) = max {
                    let max_ty = self.eval(max_expr, Use::Value)?;
                    if !is_assignable(&max_ty.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: @max(...) bound must be Int, found {}",
                            max_ty.render()
                        )));
                    }
                }
                self.in_loop_block(body, Vec::new())?;
            }
            Stmt::For {
                binding,
                iterable,
                body,
                span,
            } => {
                let _guard = SpanGuard::for_pos(*span);
                let (elem_ty, is_range) = match iterable {
                    ForIterable::Range { start, end, .. } => {
                        let start_ty = self.eval(start, Use::Value)?;
                        if !is_assignable(&start_ty.success, &Type::Int) {
                            return Err(GraphemeError::type_error(format!(
                                "error[type_mismatch]: range start must be Int, found {}",
                                start_ty.render()
                            )));
                        }
                        let end_ty = self.eval(end, Use::Value)?;
                        if !is_assignable(&end_ty.success, &Type::Int) {
                            return Err(GraphemeError::type_error(format!(
                                "error[type_mismatch]: range end must be Int, found {}",
                                end_ty.render()
                            )));
                        }
                        (Type::Int, true)
                    }
                    ForIterable::Collection(expr) => {
                        let iter_ty = self.eval(expr, Use::Value)?;
                        let base = match &iter_ty.success {
                            Type::Ref(inner) => inner.as_ref(),
                            other => other,
                        };
                        let elem = match base {
                            Type::List(inner) | Type::Set(inner) => (**inner).clone(),
                            Type::Map(k, v) => Type::Tuple(vec![(**k).clone(), (**v).clone()]),
                            Type::String => Type::Char,
                            Type::Bytes => Type::Int,
                            Type::Any | Type::Json => Type::Any,
                            _ => {
                                return Err(GraphemeError::type_error(format!(
                                    "error[not_iterable]: cannot iterate over value of type {}",
                                    iter_ty.render()
                                )));
                            }
                        };
                        (elem, false)
                    }
                };
                let mut extras = Vec::new();
                match binding {
                    ForBinding::Single(name) => {
                        if name != "_" {
                            self.shadow(name)?;
                            extras.push((name.clone(), Ty::plain(elem_ty)));
                        }
                    }
                    ForBinding::Ref(name) => {
                        if is_range {
                            return Err(GraphemeError::type_error(
                                "error[borrow_of_temporary]: cannot bind 'ref' element when iterating over an integer range"
                                    .to_string(),
                            ));
                        }
                        if name != "_" {
                            self.shadow(name)?;
                            extras.push((name.clone(), Ty::plain(Type::Ref(Box::new(elem_ty)))));
                        }
                    }
                    ForBinding::Indexed { item, index } => {
                        if item != "_" {
                            self.shadow(item)?;
                            extras.push((item.clone(), Ty::plain(elem_ty)));
                        }
                        if index != "_" {
                            self.shadow(index)?;
                            if item == index {
                                return Err(GraphemeError::type_error(format!(
                                    "error[shadow]: '{index}' is bound more than once in for loop"
                                )));
                            }
                            extras.push((index.clone(), Ty::plain(Type::Int)));
                        }
                    }
                    ForBinding::Tuple(names) => {
                        let elem_types = match &elem_ty {
                            Type::Tuple(ts) => {
                                if names.len() != ts.len() {
                                    return Err(GraphemeError::type_error(format!(
                                        "error[wrong_arity]: for tuple binding has {} name(s), but element type {} has {} field(s)",
                                        names.len(),
                                        elem_ty,
                                        ts.len()
                                    )));
                                }
                                ts.clone()
                            }
                            Type::Any | Type::Json => vec![Type::Any; names.len()],
                            _ => {
                                return Err(GraphemeError::type_error(format!(
                                    "error[type_mismatch]: cannot destructure tuple binding from element of type {elem_ty}"
                                )));
                            }
                        };
                        let mut seen_names = HashSet::new();
                        for (name, ty) in names.iter().zip(elem_types) {
                            if name != "_" {
                                self.shadow(name)?;
                                if !seen_names.insert(name.as_str()) {
                                    return Err(GraphemeError::type_error(format!(
                                        "error[shadow]: '{name}' is bound more than once in for tuple binding"
                                    )));
                                }
                                extras.push((name.clone(), Ty::plain(ty)));
                            }
                        }
                    }
                }
                self.in_loop_block(body, extras)?;
            }
            Stmt::Break { span } => {
                let _guard = SpanGuard::for_pos(*span);
                if self.loop_depth == 0 {
                    return Err(GraphemeError::type_error(
                        "error[invalid_loop_control]: 'break' is only valid inside a loop"
                            .to_string(),
                    ));
                }
            }
            Stmt::Continue { span } => {
                let _guard = SpanGuard::for_pos(*span);
                if self.loop_depth == 0 {
                    return Err(GraphemeError::type_error(
                        "error[invalid_loop_control]: 'continue' is only valid inside a loop"
                            .to_string(),
                    ));
                }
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
                    let expected = self.def.output_type.as_ref().map(Type::from_type_ref);
                    let ty = self.eval_expected(expr, Use::Value, expected.as_ref())?;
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
                if !matches!(ty.success, Type::Bool | Type::Any | Type::Json) {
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
                if !matches!(ty.success, Type::Bool | Type::Any | Type::Json) {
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
                } else if stmts_diverge(then_body)
                    && let Some((name, narrowed_ty)) = self.narrowed_else(expr, &ty, ty_name)
                {
                    let mutable = self.is_binding_mutable(&name);
                    self.locals.push(Local {
                        name,
                        ty: narrowed_ty,
                        mutable,
                        depth: self.depth,
                    });
                }
            }
            Cond::IsNone { expr } => {
                let ty = self.eval(expr, Use::Scrutinee)?;
                self.ensure_none_test(&ty, expr)?;
                let then_narrowed = match expr {
                    SExpr::Name(name) => Some((name.clone(), Ty::plain(Type::None))),
                    _ => None,
                };
                self.in_block(then_body, then_narrowed)?;
                if let Some(else_body) = else_body {
                    let narrowed = self.narrowed_without_none(expr, &ty);
                    self.in_block(else_body, narrowed)?;
                } else if stmts_diverge(then_body)
                    && let Some((name, narrowed_ty)) = self.narrowed_without_none(expr, &ty)
                {
                    let mutable = self.is_binding_mutable(&name);
                    self.locals.push(Local {
                        name,
                        ty: narrowed_ty,
                        mutable,
                        depth: self.depth,
                    });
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
        if matches!(&next.success, Type::Named(success) if success == removed) {
            next.success = Type::Never;
        }
        Some((name.clone(), next))
    }

    fn narrowed_without_none(&self, expr: &SExpr, ty: &Ty) -> Option<(String, Ty)> {
        let SExpr::Name(name) = expr else {
            return None;
        };
        let mut next = ty.clone();
        next.success = next.success.without_none();
        Some((name.clone(), next))
    }

    fn in_block(
        &mut self,
        stmts: &[Stmt],
        extra: Option<(String, Ty)>,
    ) -> Result<(), GraphemeError> {
        self.depth += 1;
        if let Some((name, ty)) = extra {
            let mutable = self.is_binding_mutable(&name);
            self.locals.push(Local {
                name,
                ty,
                mutable,
                depth: self.depth,
            });
        }
        let result = self.check_stmts(stmts);
        self.locals.retain(|local| local.depth < self.depth);
        self.depth -= 1;
        result
    }

    fn in_loop_block(
        &mut self,
        stmts: &[Stmt],
        extras: Vec<(String, Ty)>,
    ) -> Result<(), GraphemeError> {
        self.depth += 1;
        self.loop_depth += 1;
        for (name, ty) in extras {
            let mutable = self.is_binding_mutable(&name);
            self.locals.push(Local {
                name,
                ty,
                mutable,
                depth: self.depth,
            });
        }
        let result = self.check_stmts(stmts);
        self.locals.retain(|local| local.depth < self.depth);
        self.loop_depth -= 1;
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
        let mut state = MatchCheckState::default();
        let scrutinee_base = match &ty.success {
            Type::Ref(inner) => inner.as_ref(),
            other => other,
        };
        let scrutinee_inner = match scrutinee_base {
            Type::Optional(inner) => match inner.as_ref() {
                Type::Ref(r) => r.as_ref(),
                other => other,
            },
            other => other,
        };
        let scrutinee_enum: Option<&str> = match scrutinee_inner {
            Type::Named(name) if self.cx.enum_variants.contains_key(name) => Some(name.as_str()),
            _ => None,
        };
        let scrutinee_is_bool = matches!(scrutinee_inner, Type::Bool);
        for arm in arms {
            if state.wildcard && !matches!(arm.pattern, MatchPattern::Wildcard) {
                return Err(GraphemeError::type_error(
                    "error[unreachable_arm]: match arm after '_' wildcard is unreachable"
                        .to_string(),
                ));
            }
            self.check_match_pattern(
                scrutinee,
                ty,
                scrutinee_inner,
                scrutinee_enum,
                &arm.pattern,
                &mut state,
                false,
            )?;
        }
        if !state.wildcard {
            let rest = self.wildcard_type(ty, &state.seen, state.seen_none);
            if let Some(en) = scrutinee_enum {
                let variants = &self.cx.enum_variants[en];
                let missing: Vec<&str> = variants
                    .iter()
                    .filter(|v| !state.seen_variants.contains(&v.name))
                    .map(|v| v.name.as_str())
                    .collect();
                if !missing.is_empty() {
                    return Err(GraphemeError::type_error(format!(
                        "error[non_exhaustive]: match on enum '{en}' does not cover variant(s): {}",
                        missing.join(", ")
                    )));
                }
                if matches!(scrutinee_base, Type::Optional(_)) && !state.seen_none {
                    return Err(GraphemeError::type_error(
                        "error[non_exhaustive]: match does not cover None".to_string(),
                    ));
                }
                if !rest.errors.is_empty() {
                    return Err(GraphemeError::type_error(format!(
                        "error[non_exhaustive]: match does not cover {}",
                        rest.errors.iter().cloned().collect::<Vec<_>>().join(" | ")
                    )));
                }
            } else if scrutinee_is_bool && state.seen_bool_true && state.seen_bool_false {
                if matches!(scrutinee_base, Type::Optional(_)) && !state.seen_none {
                    return Err(GraphemeError::type_error(
                        "error[non_exhaustive]: match does not cover None".to_string(),
                    ));
                }
                if !rest.errors.is_empty() {
                    return Err(GraphemeError::type_error(format!(
                        "error[non_exhaustive]: match does not cover {}",
                        rest.errors.iter().cloned().collect::<Vec<_>>().join(" | ")
                    )));
                }
            } else if rest.success != Type::Never || !rest.errors.is_empty() {
                return Err(GraphemeError::type_error(format!(
                    "error[non_exhaustive]: match does not cover {}",
                    rest.render()
                )));
            }
        }
        let mut arm_types = Vec::new();
        for arm in arms {
            arm_types.push(self.eval_arm(
                scrutinee,
                ty,
                &state.seen,
                state.seen_none,
                arm,
                expression,
            )?);
        }
        Ok(self.merge_types(&arm_types))
    }

    #[allow(clippy::too_many_arguments)]
    fn check_match_pattern(
        &self,
        scrutinee: &SExpr,
        ty: &Ty,
        scrutinee_inner: &Type,
        scrutinee_enum: Option<&str>,
        pattern: &MatchPattern,
        state: &mut MatchCheckState,
        in_or: bool,
    ) -> Result<(), GraphemeError> {
        match pattern {
            MatchPattern::Wildcard => {
                if state.wildcard {
                    return Err(GraphemeError::type_error(
                        "error[duplicate_type]: match has more than one '_' arm".to_string(),
                    ));
                }
                state.wildcard = true;
            }
            MatchPattern::None => {
                if state.seen_none {
                    return Err(GraphemeError::type_error(
                        "error[duplicate_type]: match tests 'None' more than once".to_string(),
                    ));
                }
                self.ensure_none_test(ty, scrutinee)?;
                state.seen_none = true;
            }
            MatchPattern::Literal(val) => {
                let (lit_ty, key) = match val {
                    Value::Char(c) => (Type::Char, format!("char:{c:?}")),
                    Value::String(s) => (Type::String, format!("str:{s:?}")),
                    Value::Int(n) => {
                        if let Some(sk) = scrutinee_inner.scalar_kind()
                            && sk.is_integer()
                        {
                            let Some((lo, hi)) = sk.int_bounds() else {
                                unreachable!()
                            };
                            let v = *n as i128;
                            if v < lo || v > hi {
                                return Err(GraphemeError::type_error(format!(
                                    "error[int_literal_out_of_range]: integer literal '{n}' is out of range for {} ({lo}..={hi})",
                                    sk.as_str()
                                )));
                            }
                            (scrutinee_inner.clone(), format!("int:{v}"))
                        } else {
                            (Type::Int, format!("int:{n}"))
                        }
                    }
                    Value::UInt(u) => {
                        if let Some(sk) = scrutinee_inner.scalar_kind()
                            && sk.is_integer()
                        {
                            let Some((lo, hi)) = sk.int_bounds() else {
                                unreachable!()
                            };
                            let v = *u as i128;
                            if v < lo || v > hi {
                                return Err(GraphemeError::type_error(format!(
                                    "error[int_literal_out_of_range]: integer literal '{u}' is out of range for {} ({lo}..={hi})",
                                    sk.as_str()
                                )));
                            }
                            (scrutinee_inner.clone(), format!("int:{v}"))
                        } else {
                            (Type::Sized(ScalarKind::U64), format!("int:{u}"))
                        }
                    }
                    Value::SizedInt { bits, kind } => (
                        Type::Sized(*kind),
                        format!("int:{}", kind.bits_to_i128(*bits)),
                    ),
                    Value::Bool(b) => {
                        if *b {
                            state.seen_bool_true = true;
                        } else {
                            state.seen_bool_false = true;
                        }
                        (Type::Bool, format!("bool:{b}"))
                    }
                    other => {
                        return Err(GraphemeError::type_error(format!(
                            "error[invalid_pattern]: unsupported match literal '{other:?}'"
                        )));
                    }
                };
                if !matches!(scrutinee_inner, Type::Any | Type::Json)
                    && !is_assignable(&lit_ty, scrutinee_inner)
                {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: cannot match {lit_ty} literal against value of type {}",
                        ty.render()
                    )));
                }
                if !state.seen_literals.insert(key) {
                    return Err(GraphemeError::type_error(format!(
                        "error[duplicate_arm]: literal pattern '{val:?}' is already matched in an earlier arm"
                    )));
                }
            }
            MatchPattern::Or(alts) => {
                for alt in alts {
                    if pattern_has_bindings(alt) {
                        return Err(GraphemeError::type_error(
                            "error[or_pattern_binding]: OR-patterns cannot introduce variable bindings"
                                .to_string(),
                        ));
                    }
                    self.check_match_pattern(
                        scrutinee,
                        ty,
                        scrutinee_inner,
                        scrutinee_enum,
                        alt,
                        state,
                        true,
                    )?;
                }
            }
            MatchPattern::Type { name, binding } => {
                if in_or && binding != "_" {
                    return Err(GraphemeError::type_error(
                        "error[or_pattern_binding]: OR-patterns cannot introduce variable bindings"
                            .to_string(),
                    ));
                }
                if !self.cx.errors.contains_key(name) {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_type]: '{name}' is not an error type"
                    )));
                }
                if !state.seen.insert(name.clone()) {
                    return Err(GraphemeError::type_error(format!(
                        "error[duplicate_type]: match tests '{name}' more than once"
                    )));
                }
                self.ensure_test(ty, scrutinee, name)?;
                if binding != "_" {
                    self.shadow(binding)?;
                }
            }
            MatchPattern::VariantUnit { enum_name, variant } => {
                let variant_def = self.validate_enum_match_arm(
                    ty,
                    scrutinee_enum,
                    enum_name,
                    variant,
                    &mut state.seen_variants,
                )?;
                if !matches!(variant_def.kind, EnumVariantKind::Unit) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: variant '{enum_name}::{variant}' carries a payload and cannot be matched as a unit variant"
                    )));
                }
            }
            MatchPattern::VariantTuple {
                enum_name,
                variant,
                bindings,
            } => {
                if bindings.len() == 1 && !self.cx.enum_variants.contains_key(enum_name) {
                    let full = format!("{enum_name}::{variant}");
                    if !self.cx.errors.contains_key(&full) {
                        return Err(GraphemeError::type_error(format!(
                            "error[unknown_type]: '{enum_name}' is not an enum and '{full}' is not an error type"
                        )));
                    }
                    if !state.seen.insert(full.clone()) {
                        return Err(GraphemeError::type_error(format!(
                            "error[duplicate_type]: match tests '{full}' more than once"
                        )));
                    }
                    self.ensure_test(ty, scrutinee, &full)?;
                    if bindings[0] != "_" {
                        self.shadow(&bindings[0])?;
                    }
                    return Ok(());
                }
                let variant_def = self.validate_enum_match_arm(
                    ty,
                    scrutinee_enum,
                    enum_name,
                    variant,
                    &mut state.seen_variants,
                )?;
                let EnumVariantKind::Tuple(elem_types) = &variant_def.kind else {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: variant '{enum_name}::{variant}' is not a tuple variant"
                    )));
                };
                if bindings.len() != elem_types.len() {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_arity]: pattern '{enum_name}::{variant}' expects {} binding(s), found {}",
                        elem_types.len(),
                        bindings.len()
                    )));
                }
                let mut arm_bindings = HashSet::new();
                for b in bindings {
                    if b != "_" {
                        self.shadow(b)?;
                        if !arm_bindings.insert(b.as_str()) {
                            return Err(GraphemeError::type_error(format!(
                                "error[shadow]: '{b}' is bound more than once in pattern '{enum_name}::{variant}'"
                            )));
                        }
                    }
                }
            }
            MatchPattern::VariantRecord {
                enum_name,
                variant,
                fields,
            } => {
                let variant_def = self.validate_enum_match_arm(
                    ty,
                    scrutinee_enum,
                    enum_name,
                    variant,
                    &mut state.seen_variants,
                )?;
                let EnumVariantKind::Record(def_fields) = &variant_def.kind else {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: variant '{enum_name}::{variant}' is not a record variant"
                    )));
                };
                let mut seen_fields = HashSet::new();
                let mut arm_bindings = HashSet::new();
                for (field_name, binding) in fields {
                    if !seen_fields.insert(field_name.as_str()) {
                        return Err(GraphemeError::type_error(format!(
                            "error[duplicate_arm]: field '{field_name}' appears more than once in pattern '{enum_name}::{variant}'"
                        )));
                    }
                    if !def_fields.iter().any(|f| &f.name == field_name) {
                        return Err(GraphemeError::type_error(format!(
                            "error[unknown_field]: variant '{enum_name}::{variant}' has no field '{field_name}'"
                        )));
                    }
                    if binding != "_" {
                        self.shadow(binding)?;
                        if !arm_bindings.insert(binding.as_str()) {
                            return Err(GraphemeError::type_error(format!(
                                "error[shadow]: '{binding}' is bound more than once in pattern '{enum_name}::{variant}'"
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_enum_match_arm<'b>(
        &'b self,
        ty: &Ty,
        scrutinee_enum: Option<&str>,
        enum_name: &str,
        variant: &str,
        seen_variants: &mut BTreeSet<String>,
    ) -> Result<&'b EnumVariantDef, GraphemeError> {
        let Some(variants) = self.cx.enum_variants.get(enum_name) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_type]: '{enum_name}' is not an enum"
            )));
        };
        if !matches!(ty.success, Type::Any | Type::Json) && scrutinee_enum != Some(enum_name) {
            return Err(GraphemeError::type_error(format!(
                "error[type_mismatch]: cannot match variant '{enum_name}::{variant}' against value of type {}",
                ty.render()
            )));
        }
        let Some(variant_def) = variants.iter().find(|v| v.name == variant) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_variant]: enum '{enum_name}' has no variant '{variant}'"
            )));
        };
        if !seen_variants.insert(variant.to_string()) {
            return Err(GraphemeError::type_error(format!(
                "error[duplicate_arm]: variant '{enum_name}::{variant}' is already matched in an earlier arm"
            )));
        }
        Ok(variant_def)
    }

    fn wildcard_type(&self, ty: &Ty, matched: &BTreeSet<String>, matched_none: bool) -> Ty {
        let mut rest = ty.clone();
        rest.errors.retain(|name| !matched.contains(name));
        if let Type::Named(name) = &rest.success
            && matched.contains(name)
            && self.cx.errors.contains_key(name)
        {
            rest.success = Type::Never;
        }
        if matched_none {
            rest.success = rest.success.without_none();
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
        matched_none: bool,
        arm: &MatchArm,
        expression: bool,
    ) -> Result<Ty, GraphemeError> {
        if expression && arm.expr.is_none() {
            return Err(GraphemeError::type_error(
                "error[match_arm]: a match expression needs an expression after '=>'".to_string(),
            ));
        }
        let mut extras: Vec<(String, Ty)> = Vec::new();
        match &arm.pattern {
            MatchPattern::Wildcard => {
                if let SExpr::Name(name) = scrutinee {
                    extras.push((name.clone(), self.wildcard_type(ty, matched, matched_none)));
                }
            }
            MatchPattern::None => {
                if let SExpr::Name(name) = scrutinee {
                    extras.push((name.clone(), Ty::plain(Type::None)));
                }
            }
            MatchPattern::Literal(_) | MatchPattern::Or(_) => {}
            MatchPattern::Type { name, binding } => {
                if binding != "_" {
                    extras.push((binding.clone(), Ty::error_value(name)));
                }
            }
            MatchPattern::VariantUnit { .. } => {}
            MatchPattern::VariantTuple {
                enum_name,
                variant,
                bindings,
            } => {
                if bindings.len() == 1 && !self.cx.enum_variants.contains_key(enum_name) {
                    if bindings[0] != "_" {
                        let full = format!("{enum_name}::{variant}");
                        extras.push((bindings[0].clone(), Ty::error_value(&full)));
                    }
                } else if let Some(variants) = self.cx.enum_variants.get(enum_name)
                    && let Some(variant_def) = variants.iter().find(|v| &v.name == variant)
                    && let EnumVariantKind::Tuple(elem_types) = &variant_def.kind
                {
                    for (binding, elem_ref) in bindings.iter().zip(elem_types.iter()) {
                        if binding != "_" {
                            extras
                                .push((binding.clone(), Ty::plain(Type::from_type_ref(elem_ref))));
                        }
                    }
                }
            }
            MatchPattern::VariantRecord {
                enum_name,
                variant,
                fields,
            } => {
                if let Some(variants) = self.cx.enum_variants.get(enum_name)
                    && let Some(variant_def) = variants.iter().find(|v| &v.name == variant)
                    && let EnumVariantKind::Record(def_fields) = &variant_def.kind
                {
                    for (field_name, binding) in fields {
                        if binding != "_"
                            && let Some(def_field) =
                                def_fields.iter().find(|f| &f.name == field_name)
                        {
                            let mut field_ty = Type::from_type_ref(&def_field.type_ref);
                            if def_field.optional {
                                field_ty = Type::optional(field_ty);
                            }
                            extras.push((binding.clone(), Ty::plain(field_ty)));
                        }
                    }
                }
            }
        }
        self.depth += 1;
        for (name, extra_ty) in extras {
            let mutable = self.is_binding_mutable(&name);
            self.locals.push(Local {
                name,
                ty: extra_ty,
                mutable,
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
            || matches!(&ty.success, Type::Named(name) if name == error_name && self.cx.errors.contains_key(name));
        if included {
            return Ok(());
        }
        Err(GraphemeError::type_error(format!(
            "error[not_in_type]: {subject} has type {} and does not include {error_name}",
            ty.render(),
            subject = subject(expr),
        )))
    }

    fn ensure_none_test(&self, ty: &Ty, expr: &SExpr) -> Result<(), GraphemeError> {
        if ty.success.accepts_none() {
            return Ok(());
        }
        Err(GraphemeError::type_error(format!(
            "error[not_in_type]: {subject} has type {} and does not include None",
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
        if !is_assignable(&ty.success, &expected) {
            return Err(GraphemeError::type_error(format!(
                "error[type_mismatch]: expected {}, found {}",
                expected,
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
                success = ty.success,
            ))),
            Use::Value if ty.success == Type::Never => Err(GraphemeError::type_error(
                "error[unreachable_value]: this value cannot occur".to_string(),
            )),
            _ => Ok(ty),
        }
    }

    fn eval_ty(&mut self, expr: &SExpr) -> Result<Ty, GraphemeError> {
        match expr {
            SExpr::Value(value) => self.eval_value(value),
            SExpr::Name(name) => {
                if let Some((enum_name, variant)) = name.split_once("::")
                    && let Some(variants) = self.cx.enum_variants.get(enum_name)
                {
                    let Some(vdef) = variants.iter().find(|v| v.name == variant) else {
                        return Err(GraphemeError::type_error(format!(
                            "error[unknown_variant]: enum '{enum_name}' has no variant '{variant}'"
                        )));
                    };
                    return match &vdef.kind {
                        EnumVariantKind::Unit => Ok(Ty::named(enum_name)),
                        EnumVariantKind::Tuple(elems) => Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: variant '{enum_name}::{variant}' requires {} positional argument(s)",
                            elems.len()
                        ))),
                        EnumVariantKind::Record(_) => Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: variant '{enum_name}::{variant}' requires record fields '{{ ... }}'"
                        ))),
                    };
                }
                self.lookup(name, None)
            }
            SExpr::Field { base, field } => {
                if let SExpr::Name(enum_name) = base.as_ref()
                    && self.lookup_raw(enum_name).is_none()
                    && let Some(variants) = self.cx.enum_variants.get(enum_name)
                {
                    let Some(vdef) = variants.iter().find(|v| v.name == *field) else {
                        return Err(GraphemeError::type_error(format!(
                            "error[unknown_variant]: enum '{enum_name}' has no variant '{field}'"
                        )));
                    };
                    if !matches!(vdef.kind, EnumVariantKind::Unit) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: variant '{enum_name}::{field}' carries a payload and cannot be used as a unit variant"
                        )));
                    }
                    return Ok(Ty::named(enum_name));
                }
                let ty = self.eval(base, Use::Value)?;
                self.field_type(&ty, field)
            }
            SExpr::Call {
                module, name, args, ..
            } => self.eval_call(module.as_deref(), name, args),
            SExpr::Struct { name, fields, .. } => {
                if let Some((enum_name, variant)) = name.split_once("::")
                    && let Some(variants) = self.cx.enum_variants.get(enum_name)
                {
                    let Some(vdef) = variants.iter().find(|v| v.name == variant) else {
                        return Err(GraphemeError::type_error(format!(
                            "error[unknown_variant]: enum '{enum_name}' has no variant '{variant}'"
                        )));
                    };
                    let EnumVariantKind::Record(def_fields) = &vdef.kind else {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: variant '{enum_name}::{variant}' is not a record variant"
                        )));
                    };
                    let record_fields: Vec<Field> = def_fields
                        .iter()
                        .map(|f| Field {
                            name: f.name.clone(),
                            type_ref: if f.optional {
                                match &f.type_ref {
                                    TypeRef::Optional(_) | TypeRef::Scalar(ScalarKind::None) => {
                                        f.type_ref.clone()
                                    }
                                    other => TypeRef::Optional(Box::new(other.clone())),
                                }
                            } else {
                                f.type_ref.clone()
                            },
                            optional: f.optional,
                        })
                        .collect();
                    self.check_fields_against(name, &record_fields, fields)?;
                    return Ok(Ty::named(enum_name));
                }
                self.check_record(name, fields, false)?;
                Ok(Ty::named(name))
            }
            SExpr::VariantUnit {
                enum_name, variant, ..
            } => {
                let Some(variants) = self.cx.enum_variants.get(enum_name) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_type]: '{enum_name}' is not an enum"
                    )));
                };
                let Some(vdef) = variants.iter().find(|v| v.name == *variant) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_variant]: enum '{enum_name}' has no variant '{variant}'"
                    )));
                };
                if !matches!(vdef.kind, EnumVariantKind::Unit) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: variant '{enum_name}::{variant}' requires payload arguments"
                    )));
                }
                Ok(Ty::named(enum_name))
            }
            SExpr::VariantTuple {
                enum_name,
                variant,
                args,
                ..
            } => {
                let Some(variants) = self.cx.enum_variants.get(enum_name) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_type]: '{enum_name}' is not an enum"
                    )));
                };
                let Some(vdef) = variants.iter().find(|v| v.name == *variant) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_variant]: enum '{enum_name}' has no variant '{variant}'"
                    )));
                };
                let EnumVariantKind::Tuple(elem_types) = &vdef.kind else {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: variant '{enum_name}::{variant}' is not a tuple variant"
                    )));
                };
                if args.len() != elem_types.len() {
                    return Err(GraphemeError::type_error(format!(
                        "error[wrong_arity]: variant '{enum_name}::{variant}' expects {} argument(s), found {}",
                        elem_types.len(),
                        args.len()
                    )));
                }
                for (idx, (arg, expected_ref)) in args.iter().zip(elem_types.iter()).enumerate() {
                    let expected = Type::from_type_ref(expected_ref);
                    let got = self.eval_expected(arg, Use::Value, Some(&expected))?;
                    if !is_assignable(&got.success, &expected) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: '{enum_name}::{variant}' argument {idx} expects {expected}, found {}",
                            got.render()
                        )));
                    }
                }
                Ok(Ty::named(enum_name))
            }
            SExpr::Tuple(elems) => self.eval_tuple(elems, None),
            SExpr::TupleIndex { tuple, index } => {
                let ty = self.eval(tuple, Use::Value)?;
                match &ty.success {
                    Type::Optional(_) => Err(GraphemeError::type_error(format!(
                        "error[optional_access]: cannot index optional type {}; narrow with 'is None' or coalesce with '??' first",
                        ty.render()
                    ))),
                    Type::Tuple(elems) => {
                        if let Some(elem_ty) = elems.get(*index) {
                            Ok(Ty::plain(elem_ty.clone()))
                        } else {
                            Err(GraphemeError::type_error(format!(
                                "error[tuple_index_out_of_bounds]: tuple index '.{index}' out of bounds for {} (length {})",
                                ty.success,
                                elems.len()
                            )))
                        }
                    }
                    Type::Any | Type::Json => Ok(Ty::any()),
                    other => Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: tuple index '.{index}' requires a tuple, found {other}"
                    ))),
                }
            }
            SExpr::Question(inner) => self.eval_question(inner),
            SExpr::Unary(op, inner) => {
                let ty = self.eval(inner, Use::Value)?;
                unary(*op, &ty)
            }
            SExpr::Cast { expr, target_ty } => {
                self.cx.known_type(target_ty)?;
                let target = Type::from_type_ref(target_ty);
                let src = self.eval(expr, Use::Value)?;
                let valid = matches!(src.success, Type::Any | Type::Json | Type::Never)
                    || matches!(target, Type::Any | Type::Json)
                    || match (src.success.scalar_kind(), target.scalar_kind()) {
                        (Some(sk), Some(tk)) => sk.can_cast_to(tk),
                        _ => false,
                    };
                if !valid {
                    return Err(GraphemeError::type_error(format!(
                        "error[invalid_cast]: cannot cast {} to {target}",
                        src.render()
                    )));
                }
                Ok(Ty::plain(target))
            }
            SExpr::Binary(op, left, right) => {
                let is_untyped_num = |e: &SExpr| {
                    matches!(
                        e,
                        SExpr::Value(Value::Int(_) | Value::UInt(_) | Value::Float(_))
                    )
                };
                let (l_ty, r_ty) = if matches!(op, BinaryOp::Shl | BinaryOp::Shr) {
                    let l = self.eval(left, Use::Value)?;
                    let r = self.eval(right, Use::Value)?;
                    (l, r)
                } else if is_untyped_num(left) && !is_untyped_num(right) {
                    let r = self.eval(right, Use::Value)?;
                    let l = if r.success.is_numeric() {
                        self.eval_expected(left, Use::Value, Some(&r.success))?
                    } else {
                        self.eval(left, Use::Value)?
                    };
                    (l, r)
                } else {
                    let l = self.eval(left, Use::Value)?;
                    let expected_rhs = if matches!(op, BinaryOp::Coalesce) {
                        l.success.unwrap_optional()
                    } else if l.success.is_numeric() {
                        Some(&l.success)
                    } else {
                        None
                    };
                    let r = if is_untyped_num(right)
                        && let Some(exp) = expected_rhs
                        && exp.is_numeric()
                    {
                        self.eval_expected(right, Use::Value, Some(exp))?
                    } else {
                        self.eval(right, Use::Value)?
                    };
                    (l, r)
                };
                binary(*op, &l_ty, &r_ty)
            }
            SExpr::List(items) => {
                let mut element: Option<Type> = None;
                for item in items {
                    let ty = self.eval(item, Use::Value)?;
                    if self.cx.contains_ref_type(&ty.success) {
                        return Err(GraphemeError::type_error(format!(
                            "error[ref_escape]: list literal cannot store borrowed value of type {}",
                            ty.render()
                        )));
                    }
                    element = Some(match element {
                        None => ty.success,
                        Some(current) => merge_branch_types(&current, &ty.success),
                    });
                }
                Ok(Ty::plain(Type::List(Box::new(
                    element.unwrap_or(Type::Any),
                ))))
            }
            SExpr::Map {
                key_ty,
                val_ty,
                entries,
            } => self.eval_map(key_ty.as_ref(), val_ty.as_ref(), entries, None),
            SExpr::Set { elem_ty, items } => self.eval_set(elem_ty.as_ref(), items, None),
            SExpr::MethodCall {
                receiver,
                method,
                args,
            } => self.eval_method_call(receiver, method, args),
            SExpr::Object(fields) => {
                for (_, value) in fields {
                    self.eval(value, Use::Value)?;
                }
                Ok(Ty::any())
            }
            SExpr::Move(inner) => self.eval(inner, Use::Value),
            SExpr::Ref(inner) => {
                let ty = self.eval(inner, Use::Value)?;
                let ref_ty = match ty.success {
                    Type::Ref(_) => ty.success,
                    other => Type::Ref(Box::new(other)),
                };
                Ok(Ty::plain(ref_ty))
            }
            SExpr::MutArg(_) => Err(GraphemeError::type_error(
                "error[invalid_mut_arg]: 'mut' argument can only be passed to a parameter declared 'mut'"
                    .to_string(),
            )),
            SExpr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                let cond = self.eval(cond, Use::Value)?;
                if !matches!(cond.success, Type::Bool | Type::Any | Type::Json) {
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
            SExpr::Pipe { left, right } => {
                self.eval(left, Use::Value)?;
                self.eval(right, Use::Value)
            }
        }
    }

    fn eval_tuple(
        &mut self,
        elems: &[SExpr],
        expected: Option<&[Type]>,
    ) -> Result<Ty, GraphemeError> {
        let mut elem_tys = Vec::with_capacity(elems.len());
        for (idx, elem) in elems.iter().enumerate() {
            let exp = expected.and_then(|e| e.get(idx));
            let ty = self.eval_expected(elem, Use::Value, exp)?;
            elem_tys.push(ty.success);
        }
        Ok(Ty::plain(Type::Tuple(elem_tys)))
    }

    fn eval_question(&mut self, inner: &SExpr) -> Result<Ty, GraphemeError> {
        let ty = self.eval(inner, Use::Scrutinee)?;
        if ty.errors.is_empty()
            && (ty.success.unwrap_optional().is_some() || ty.success == Type::None)
        {
            return Err(GraphemeError::type_error(format!(
                "error[question_mark]: '?' propagates throws errors, not optional 'None'; use '??' or 'if ... is None' to handle {}",
                ty.render()
            )));
        }
        if self.throws.is_empty() {
            return Err(GraphemeError::type_error(
                "error[question_mark]: '?' is only legal inside an op that declares throws"
                    .to_string(),
            ));
        }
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
            Some(ns @ ("char" | "bytes" | "str")) => {
                let wrapped: Vec<(Option<String>, SExpr)> = args
                    .iter()
                    .map(|(k, v)| (Some(k.clone()), v.clone()))
                    .collect();
                self.eval_builtin_namespace(ns, name, &wrapped)
            }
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
                    if let TypeRef::Named(error_name) = thrown {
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
            let expected = Type::from_type_ref(&param.type_ref);
            if param.is_mut {
                let SExpr::MutArg(place) = expr else {
                    return Err(GraphemeError::type_error(format!(
                        "error[missing_mut_arg]: '{name}' parameter '{arg_name}' is 'mut'; pass 'mut <place>' explicitly at the call site"
                    )));
                };
                let Some(root_name) = place_root_name(place) else {
                    return Err(GraphemeError::type_error(format!(
                        "error[immutable_assign]: 'mut' argument for '{name}' parameter '{arg_name}' must be a mutable binding or field path"
                    )));
                };
                if !self.is_binding_mutable(root_name) {
                    return Err(GraphemeError::type_error(format!(
                        "error[immutable_assign]: cannot pass immutable binding '{root_name}' as 'mut' argument to '{name}.{arg_name}'"
                    )));
                }
                let ty = self.eval_expected(place, Use::Value, Some(&expected))?;
                if !is_assignable(&ty.success, &expected) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: '{name}' parameter '{arg_name}' is {}, found {}",
                        type_ref_label(&param.type_ref),
                        ty.render()
                    )));
                }
                continue;
            }
            if matches!(expr, SExpr::MutArg(_)) {
                return Err(GraphemeError::type_error(format!(
                    "error[invalid_mut_arg]: '{name}' parameter '{arg_name}' is not declared 'mut'"
                )));
            }
            let ty = self.eval_expected(expr, Use::Value, Some(&expected))?;
            let ok = if let Type::Ref(inner_expected) = &expected {
                is_assignable(&ty.success, &expected) || is_assignable(&ty.success, inner_expected)
            } else {
                is_assignable(&ty.success, &expected)
            };
            if !ok {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '{name}' parameter '{arg_name}' is {}, found {}",
                    type_ref_label(&param.type_ref),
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
        self.check_fields_against(name, record, fields)
    }

    fn check_fields_against(
        &mut self,
        name: &str,
        record: &[Field],
        fields: &[(String, SExpr)],
    ) -> Result<(), GraphemeError> {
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
            let expected = Type::from_type_ref(&field.type_ref);
            let ty = self.eval_expected(expr, Use::Value, Some(&expected))?;
            if !is_assignable(&ty.success, &expected) {
                return Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '{name}.{field_name}' is {}, found {}",
                    type_ref_label(&field.type_ref),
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
        expected: Option<&Type>,
    ) -> Result<Ty, GraphemeError> {
        let unwrapped_expected = expected.map(|ty| match ty {
            Type::Optional(inner) => inner.as_ref(),
            other => other,
        });
        match (expr, unwrapped_expected) {
            (SExpr::Value(Value::Int(n)), Some(target_ty))
                if target_ty.scalar_kind().is_some_and(ScalarKind::is_integer) =>
            {
                let sk = target_ty.scalar_kind().unwrap();
                let (lo, hi) = sk.int_bounds().unwrap();
                let v = *n as i128;
                if v < lo || v > hi {
                    return Err(GraphemeError::type_error(format!(
                        "error[int_literal_out_of_range]: integer literal '{n}' is out of range for {} ({lo}..={hi})",
                        sk.as_str()
                    )));
                }
                return Ok(Ty::plain(target_ty.clone()));
            }
            (SExpr::Value(Value::UInt(u)), Some(target_ty))
                if target_ty.scalar_kind().is_some_and(ScalarKind::is_integer) =>
            {
                let sk = target_ty.scalar_kind().unwrap();
                let (lo, hi) = sk.int_bounds().unwrap();
                let v = *u as i128;
                if v < lo || v > hi {
                    return Err(GraphemeError::type_error(format!(
                        "error[int_literal_out_of_range]: integer literal '{u}' is out of range for {} ({lo}..={hi})",
                        sk.as_str()
                    )));
                }
                return Ok(Ty::plain(target_ty.clone()));
            }
            (SExpr::Value(Value::Float(_)), Some(target_ty))
                if target_ty.scalar_kind().is_some_and(ScalarKind::is_float) =>
            {
                return Ok(Ty::plain(target_ty.clone()));
            }
            (SExpr::List(items), Some(Type::List(elem_expected))) => {
                let mut element: Option<Type> = None;
                for item in items {
                    let ty = self.eval_expected(item, Use::Value, Some(elem_expected.as_ref()))?;
                    if self.cx.contains_ref_type(&ty.success) {
                        return Err(GraphemeError::type_error(format!(
                            "error[ref_escape]: list literal cannot store borrowed value of type {}",
                            ty.render()
                        )));
                    }
                    element = Some(match element {
                        None => ty.success,
                        Some(current) => merge_branch_types(&current, &ty.success),
                    });
                }
                return Ok(Ty::plain(Type::List(Box::new(
                    element.unwrap_or_else(|| (**elem_expected).clone()),
                ))));
            }
            (
                SExpr::If {
                    cond,
                    then_expr,
                    else_expr,
                },
                Some(_),
            ) => {
                let cond_ty = self.eval(cond, Use::Value)?;
                if !matches!(cond_ty.success, Type::Bool | Type::Any | Type::Json) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: if condition expects Bool, found {}",
                        cond_ty.render()
                    )));
                }
                let then_ty = self.eval_expected(then_expr, use_, expected)?;
                let else_ty = self.eval_expected(else_expr, use_, expected)?;
                let mut errors = then_ty.errors;
                errors.extend(else_ty.errors);
                return Ok(Ty {
                    success: merge_branch_types(&then_ty.success, &else_ty.success),
                    errors,
                });
            }
            (
                SExpr::Map {
                    key_ty,
                    val_ty,
                    entries,
                },
                Some(Type::Map(ek, ev)),
            ) => {
                return self.eval_map(
                    key_ty.as_ref(),
                    val_ty.as_ref(),
                    entries,
                    Some((ek.as_ref(), ev.as_ref())),
                );
            }
            (SExpr::Set { elem_ty, items }, Some(Type::Set(ee))) => {
                return self.eval_set(elem_ty.as_ref(), items, Some(ee.as_ref()));
            }
            (SExpr::Tuple(elems), Some(Type::Tuple(expected_elems))) => {
                return self.eval_tuple(elems, Some(expected_elems));
            }
            _ => {}
        }
        let enum_target = unwrapped_expected.and_then(|ty| match ty {
            Type::Named(name) => Some(name),
            _ => None,
        });
        if let (SExpr::Name(name), Some(enum_name)) = (expr, enum_target)
            && self.lookup_raw(name).is_none()
            && self
                .cx
                .enums
                .get(enum_name)
                .is_some_and(|members| members.contains(name))
        {
            return Ok(Ty::plain(Type::Named(enum_name.clone())));
        }
        self.eval(expr, use_)
    }

    fn eval_map(
        &mut self,
        key_ty_ref: Option<&TypeRef>,
        val_ty_ref: Option<&TypeRef>,
        entries: &[(SExpr, SExpr)],
        expected: Option<(&Type, &Type)>,
    ) -> Result<Ty, GraphemeError> {
        let declared_k = if let Some(kr) = key_ty_ref {
            self.cx.known_type(kr)?;
            Some(Type::from_type_ref(kr))
        } else {
            expected.map(|(k, _)| k.clone())
        };
        let declared_v = if let Some(vr) = val_ty_ref {
            self.cx.known_type(vr)?;
            Some(Type::from_type_ref(vr))
        } else {
            expected.map(|(_, v)| v.clone())
        };

        let mut inferred_k = declared_k.clone();
        let mut inferred_v = declared_v.clone();

        for (k_expr, v_expr) in entries {
            let kt = self.eval_expected(k_expr, Use::Value, declared_k.as_ref())?;
            let vt = self.eval_expected(v_expr, Use::Value, declared_v.as_ref())?;
            if let Some(ref dk) = declared_k {
                if !is_assignable(&kt.success, dk) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: Map key expects {dk}, found {}",
                        kt.render()
                    )));
                }
            } else {
                inferred_k = Some(match inferred_k {
                    None => kt.success,
                    Some(current) => unify_collection_elem(&current, &kt.success, "Map key")?,
                });
            }
            if let Some(ref dv) = declared_v {
                if !is_assignable(&vt.success, dv) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: Map value expects {dv}, found {}",
                        vt.render()
                    )));
                }
            } else {
                inferred_v = Some(match inferred_v {
                    None => vt.success,
                    Some(current) => unify_collection_elem(&current, &vt.success, "Map value")?,
                });
            }
        }

        let (Some(k_ty), Some(v_ty)) = (inferred_k, inferred_v) else {
            return Err(GraphemeError::type_error(
                "error[type_annotation_required]: empty Map literal requires type parameters (e.g. Map<String, Int> {}) or a type annotation"
                    .to_string(),
            ));
        };

        if self.cx.contains_ref_type(&k_ty) || self.cx.contains_ref_type(&v_ty) {
            return Err(GraphemeError::type_error(format!(
                "error[ref_escape]: Map<{k_ty}, {v_ty}> cannot store borrowed values"
            )));
        }
        let map_ty = Type::Map(Box::new(k_ty), Box::new(v_ty));
        crate::types::validate_keyability(&map_ty, &|name| self.cx.unit_enums.contains(name))
            .map_err(GraphemeError::type_error)?;
        Ok(Ty::plain(map_ty))
    }

    fn eval_set(
        &mut self,
        elem_ty_ref: Option<&TypeRef>,
        items: &[SExpr],
        expected: Option<&Type>,
    ) -> Result<Ty, GraphemeError> {
        let declared_e = if let Some(er) = elem_ty_ref {
            self.cx.known_type(er)?;
            Some(Type::from_type_ref(er))
        } else {
            expected.cloned()
        };

        let mut inferred_e = declared_e.clone();
        for item in items {
            let it = self.eval_expected(item, Use::Value, declared_e.as_ref())?;
            if let Some(ref de) = declared_e {
                if !is_assignable(&it.success, de) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: Set element expects {de}, found {}",
                        it.render()
                    )));
                }
            } else {
                inferred_e = Some(match inferred_e {
                    None => it.success,
                    Some(current) => unify_collection_elem(&current, &it.success, "Set element")?,
                });
            }
        }

        let Some(elem_ty) = inferred_e else {
            return Err(GraphemeError::type_error(
                "error[type_annotation_required]: empty Set literal requires a type parameter (e.g. Set<String> []) or a type annotation"
                    .to_string(),
            ));
        };

        if self.cx.contains_ref_type(&elem_ty) {
            return Err(GraphemeError::type_error(format!(
                "error[ref_escape]: Set<{elem_ty}> cannot store borrowed values"
            )));
        }
        let set_ty = Type::Set(Box::new(elem_ty));
        crate::types::validate_keyability(&set_ty, &|name| self.cx.unit_enums.contains(name))
            .map_err(GraphemeError::type_error)?;
        Ok(Ty::plain(set_ty))
    }

    fn eval_method_call(
        &mut self,
        receiver: &SExpr,
        method: &str,
        args: &[(Option<String>, SExpr)],
    ) -> Result<Ty, GraphemeError> {
        // Pure builtin namespaces (`char.*`, `bytes.*`, `str.*`) when not shadowed by a local/param/field.
        if let SExpr::Name(mod_name) = receiver
            && self.lookup_raw(mod_name).is_none()
            && matches!(mod_name.as_str(), "char" | "bytes" | "str")
        {
            return self.eval_builtin_namespace(mod_name, method, args);
        }

        // Backward compatibility: `module.op(arg: val)` when `module` is not a local/param/field.
        if let SExpr::Name(mod_name) = receiver
            && self.lookup_raw(mod_name).is_none()
        {
            let mut named_args = Vec::with_capacity(args.len());
            for (name, expr) in args {
                let Some(name) = name else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unresolved_name]: '{mod_name}' is not in scope (module calls require named arguments)"
                    )));
                };
                named_args.push((name.clone(), expr.clone()));
            }
            return self.eval_call(Some(mod_name), method, &named_args);
        }

        let recv = self.eval(receiver, Use::Value)?;
        if let Type::Optional(_) = &recv.success {
            return Err(GraphemeError::type_error(format!(
                "error[optional_access]: cannot call '.{method}(...)' on optional type {}; narrow with 'is None' or coalesce with '??' first",
                recv.render()
            )));
        }

        let arg_exprs: Vec<&SExpr> = args.iter().map(|(_, e)| e).collect();
        let check_arity = |expected: usize| -> Result<(), GraphemeError> {
            if arg_exprs.len() != expected {
                return Err(GraphemeError::type_error(format!(
                    "error[wrong_arity]: method '{method}' expects {expected} argument(s), found {}",
                    arg_exprs.len()
                )));
            }
            Ok(())
        };

        if let Type::Ref(inner) = &recv.success
            && method == "to_owned"
        {
            check_arity(0)?;
            return Ok(Ty::plain((**inner).clone()));
        }

        let target_ty = match &recv.success {
            Type::Ref(inner) => inner.as_ref(),
            other => other,
        };

        match target_ty {
            Type::Map(k, v) => match method {
                "get" => {
                    check_arity(1)?;
                    let kt = self.eval_expected(arg_exprs[0], Use::Value, Some(k))?;
                    if !is_assignable(&kt.success, k) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Map.get expects key of type {k}, found {}",
                            kt.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional((**v).clone())))
                }
                "has" => {
                    check_arity(1)?;
                    let kt = self.eval_expected(arg_exprs[0], Use::Value, Some(k))?;
                    if !is_assignable(&kt.success, k) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Map.has expects key of type {k}, found {}",
                            kt.render()
                        )));
                    }
                    Ok(Ty::plain(Type::Bool))
                }
                "set" => {
                    check_arity(2)?;
                    let kt = self.eval_expected(arg_exprs[0], Use::Value, Some(k))?;
                    if !is_assignable(&kt.success, k) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Map.set expects key of type {k}, found {}",
                            kt.render()
                        )));
                    }
                    let vt = self.eval_expected(arg_exprs[1], Use::Value, Some(v))?;
                    if !is_assignable(&vt.success, v) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Map.set expects value of type {v}, found {}",
                            vt.render()
                        )));
                    }
                    Ok(Ty::plain(Type::Map(k.clone(), v.clone())))
                }
                "remove" => {
                    check_arity(1)?;
                    let kt = self.eval_expected(arg_exprs[0], Use::Value, Some(k))?;
                    if !is_assignable(&kt.success, k) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Map.remove expects key of type {k}, found {}",
                            kt.render()
                        )));
                    }
                    Ok(Ty::plain(Type::Map(k.clone(), v.clone())))
                }
                "keys" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::List(k.clone())))
                }
                "values" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::List(v.clone())))
                }
                "len" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Int))
                }
                "is_empty" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Bool))
                }
                _ => Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: type '{}' has no method '{method}'",
                    recv.render()
                ))),
            },
            Type::Set(elem) => match method {
                "has" => {
                    check_arity(1)?;
                    let et = self.eval_expected(arg_exprs[0], Use::Value, Some(elem))?;
                    if !is_assignable(&et.success, elem) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Set.has expects element of type {elem}, found {}",
                            et.render()
                        )));
                    }
                    Ok(Ty::plain(Type::Bool))
                }
                "insert" | "remove" => {
                    check_arity(1)?;
                    let et = self.eval_expected(arg_exprs[0], Use::Value, Some(elem))?;
                    if !is_assignable(&et.success, elem) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Set.{method} expects element of type {elem}, found {}",
                            et.render()
                        )));
                    }
                    Ok(Ty::plain(Type::Set(elem.clone())))
                }
                "union" | "intersect" | "diff" => {
                    check_arity(1)?;
                    let expected_other = Type::Set(elem.clone());
                    let ot = self.eval_expected(arg_exprs[0], Use::Value, Some(&expected_other))?;
                    if !is_assignable(&ot.success, &expected_other) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Set.{method} expects {expected_other}, found {}",
                            ot.render()
                        )));
                    }
                    Ok(Ty::plain(expected_other))
                }
                "len" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Int))
                }
                "is_empty" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Bool))
                }
                "to_list" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::List(elem.clone())))
                }
                _ => Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: type '{}' has no method '{method}'",
                    recv.render()
                ))),
            },
            Type::List(elem) => match method {
                "get" => {
                    check_arity(1)?;
                    let it = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&it.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: List.get expects Int index, found {}",
                            it.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional((**elem).clone())))
                }
                "first" | "last" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::optional((**elem).clone())))
                }
                "push" => {
                    check_arity(1)?;
                    let et = self.eval_expected(arg_exprs[0], Use::Value, Some(elem))?;
                    if !is_assignable(&et.success, elem) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: List.push expects element of type {elem}, found {}",
                            et.render()
                        )));
                    }
                    Ok(Ty::plain(Type::List(elem.clone())))
                }
                "set" => {
                    check_arity(2)?;
                    let it = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&it.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: List.set expects Int index, found {}",
                            it.render()
                        )));
                    }
                    let et = self.eval_expected(arg_exprs[1], Use::Value, Some(elem))?;
                    if !is_assignable(&et.success, elem) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: List.set expects element of type {elem}, found {}",
                            et.render()
                        )));
                    }
                    Ok(Ty::plain(Type::List(elem.clone())))
                }
                "len" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Int))
                }
                "is_empty" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Bool))
                }
                _ => Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: type '{}' has no method '{method}'",
                    recv.render()
                ))),
            },
            Type::Char => match method {
                "to_int" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Int))
                }
                "is_ascii_digit" | "is_ascii_alpha" | "is_ascii_alnum" | "is_whitespace" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Bool))
                }
                "to_string" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::String))
                }
                _ => Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: type '{}' has no method '{method}'",
                    recv.render()
                ))),
            },
            Type::Bytes => match method {
                "len" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Int))
                }
                "is_empty" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Bool))
                }
                "to_utf8" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::optional(Type::String)))
                }
                "get" => {
                    check_arity(1)?;
                    let it = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&it.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Bytes.get expects Int index, found {}",
                            it.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional(Type::Int)))
                }
                "slice" => {
                    check_arity(2)?;
                    let st = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&st.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Bytes.slice expects Int start, found {}",
                            st.render()
                        )));
                    }
                    let et = self.eval(arg_exprs[1], Use::Value)?;
                    if !is_assignable(&et.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Bytes.slice expects Int end, found {}",
                            et.render()
                        )));
                    }
                    Ok(Ty::plain(Type::Bytes))
                }
                "concat" => {
                    check_arity(1)?;
                    let ot = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&ot.success, &Type::Bytes) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: Bytes.concat expects Bytes, found {}",
                            ot.render()
                        )));
                    }
                    Ok(Ty::plain(Type::Bytes))
                }
                _ => Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: type '{}' has no method '{method}'",
                    recv.render()
                ))),
            },
            Type::String => match method {
                "len_bytes" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Int))
                }
                "byte_at" => {
                    check_arity(1)?;
                    let ot = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&ot.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.byte_at expects Int offset, found {}",
                            ot.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional(Type::Int)))
                }
                "char_at" => {
                    check_arity(1)?;
                    let ot = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&ot.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.char_at expects Int index, found {}",
                            ot.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional(Type::Char)))
                }
                "len" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Int))
                }
                "is_empty" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::Bool))
                }
                "to_string" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::String))
                }
                "char_at_byte" => {
                    check_arity(1)?;
                    let ot = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&ot.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.char_at_byte expects Int offset, found {}",
                            ot.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional(Type::Char)))
                }
                "next_char_offset" => {
                    check_arity(1)?;
                    let ot = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&ot.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.next_char_offset expects Int offset, found {}",
                            ot.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional(Type::Int)))
                }
                "slice_bytes" => {
                    check_arity(2)?;
                    let st = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&st.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.slice_bytes expects Int start, found {}",
                            st.render()
                        )));
                    }
                    let et = self.eval(arg_exprs[1], Use::Value)?;
                    if !is_assignable(&et.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.slice_bytes expects Int end, found {}",
                            et.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional(Type::String)))
                }
                "slice_chars" => {
                    check_arity(2)?;
                    let st = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&st.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.slice_chars expects Int start, found {}",
                            st.render()
                        )));
                    }
                    let et = self.eval(arg_exprs[1], Use::Value)?;
                    if !is_assignable(&et.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.slice_chars expects Int end, found {}",
                            et.render()
                        )));
                    }
                    Ok(Ty::plain(Type::String))
                }
                "slice_ref" => {
                    check_arity(2)?;
                    let st = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&st.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.slice_ref expects Int start, found {}",
                            st.render()
                        )));
                    }
                    let et = self.eval(arg_exprs[1], Use::Value)?;
                    if !is_assignable(&et.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.slice_ref expects Int end, found {}",
                            et.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional(Type::Ref(Box::new(Type::String)))))
                }
                "starts_with_at" => {
                    check_arity(2)?;
                    let ot = self.eval(arg_exprs[0], Use::Value)?;
                    if !is_assignable(&ot.success, &Type::Int) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.starts_with_at expects Int offset, found {}",
                            ot.render()
                        )));
                    }
                    let pt = self.eval(arg_exprs[1], Use::Value)?;
                    if !is_assignable(&pt.success, &Type::String) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: String.starts_with_at expects String prefix, found {}",
                            pt.render()
                        )));
                    }
                    Ok(Ty::plain(Type::Bool))
                }
                _ => Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: type '{}' has no method '{method}'",
                    recv.render()
                ))),
            },
            ty if ty.is_integer() => match method {
                "to_string" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::String))
                }
                "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "saturating_add"
                | "saturating_sub" | "saturating_mul" => {
                    check_arity(1)?;
                    let rhs = self.eval_expected(arg_exprs[0], Use::Value, Some(ty))?;
                    if !is_assignable(&rhs.success, ty) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: '{method}' expects {ty}, found {}",
                            rhs.render()
                        )));
                    }
                    Ok(Ty::plain(ty.clone()))
                }
                "checked_add" | "checked_sub" | "checked_mul" => {
                    check_arity(1)?;
                    let rhs = self.eval_expected(arg_exprs[0], Use::Value, Some(ty))?;
                    if !is_assignable(&rhs.success, ty) {
                        return Err(GraphemeError::type_error(format!(
                            "error[type_mismatch]: '{method}' expects {ty}, found {}",
                            rhs.render()
                        )));
                    }
                    Ok(Ty::plain(Type::optional(ty.clone())))
                }
                _ => Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: type '{}' has no method '{method}'",
                    recv.render()
                ))),
            },
            ty if ty.is_float() || matches!(ty, Type::Bool) => match method {
                "to_string" => {
                    check_arity(0)?;
                    Ok(Ty::plain(Type::String))
                }
                _ => Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: type '{}' has no method '{method}'",
                    recv.render()
                ))),
            },
            Type::Any | Type::Json => {
                for expr in arg_exprs {
                    self.eval(expr, Use::Value)?;
                }
                Ok(Ty::any())
            }
            _ => Err(GraphemeError::type_error(format!(
                "error[unknown_method]: type '{}' has no method '{method}'",
                recv.render()
            ))),
        }
    }

    fn eval_builtin_namespace(
        &mut self,
        ns: &str,
        method: &str,
        args: &[(Option<String>, SExpr)],
    ) -> Result<Ty, GraphemeError> {
        let param_spec: (&[(&str, Type)], Type) = match (ns, method) {
            ("char", "to_int") => (&[("c", Type::Char)], Type::Int),
            ("char", "from_int") => (&[("n", Type::Int)], Type::optional(Type::Char)),
            ("char", "is_ascii_digit" | "is_ascii_alpha" | "is_ascii_alnum" | "is_whitespace") => {
                (&[("c", Type::Char)], Type::Bool)
            }
            ("char", "to_string") => (&[("c", Type::Char)], Type::String),
            ("bytes", "empty") => (&[], Type::Bytes),
            ("bytes", "from_utf8") => (&[("s", Type::String)], Type::Bytes),
            ("bytes", "to_utf8") => (&[("b", Type::Bytes)], Type::optional(Type::String)),
            ("bytes", "from_list") => (
                &[("xs", Type::List(Box::new(Type::Int)))],
                Type::optional(Type::Bytes),
            ),
            ("bytes", "len") => (&[("b", Type::Bytes)], Type::Int),
            ("bytes", "is_empty") => (&[("b", Type::Bytes)], Type::Bool),
            ("bytes", "get") => (
                &[("b", Type::Bytes), ("index", Type::Int)],
                Type::optional(Type::Int),
            ),
            ("bytes", "slice") => (
                &[("b", Type::Bytes), ("start", Type::Int), ("end", Type::Int)],
                Type::Bytes,
            ),
            ("bytes", "concat") => (&[("a", Type::Bytes), ("b", Type::Bytes)], Type::Bytes),
            ("str", "len_bytes") => (&[("s", Type::String)], Type::Int),
            ("str", "byte_at") => (
                &[("s", Type::String), ("offset", Type::Int)],
                Type::optional(Type::Int),
            ),
            ("str", "char_at_byte") => (
                &[("s", Type::String), ("offset", Type::Int)],
                Type::optional(Type::Char),
            ),
            ("str", "next_char_offset") => (
                &[("s", Type::String), ("offset", Type::Int)],
                Type::optional(Type::Int),
            ),
            ("str", "slice_bytes") => (
                &[
                    ("s", Type::String),
                    ("start", Type::Int),
                    ("end", Type::Int),
                ],
                Type::optional(Type::String),
            ),
            ("str", "starts_with_at") => (
                &[
                    ("s", Type::String),
                    ("offset", Type::Int),
                    ("prefix", Type::String),
                ],
                Type::Bool,
            ),
            _ => {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_method]: '{ns}' has no operation '{method}'"
                )));
            }
        };

        let (expected_params, ret_ty) = param_spec;
        if args.len() != expected_params.len() {
            return Err(GraphemeError::type_error(format!(
                "error[wrong_arity]: '{ns}.{method}' expects {} argument(s), found {}",
                expected_params.len(),
                args.len()
            )));
        }

        let all_named = !args.is_empty() && args.iter().all(|(name, _)| name.is_some());
        if all_named {
            let mut seen = HashSet::new();
            for (name_opt, expr) in args {
                let arg_name = name_opt.as_deref().unwrap();
                if !seen.insert(arg_name.to_string()) {
                    return Err(GraphemeError::type_error(format!(
                        "error[duplicate_arg]: '{ns}.{method}' parameter '{arg_name}' passed more than once"
                    )));
                }
                let Some((_, expected_ty)) = expected_params.iter().find(|(p, _)| *p == arg_name)
                else {
                    return Err(GraphemeError::type_error(format!(
                        "error[unknown_arg]: '{ns}.{method}' has no parameter '{arg_name}'"
                    )));
                };
                let got = self.eval_expected(expr, Use::Value, Some(expected_ty))?;
                if !is_assignable(&got.success, expected_ty) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: '{ns}.{method}' parameter '{arg_name}' expects {expected_ty}, found {}",
                        got.render()
                    )));
                }
            }
        } else {
            for ((param_name, expected_ty), (_, expr)) in expected_params.iter().zip(args.iter()) {
                let got = self.eval_expected(expr, Use::Value, Some(expected_ty))?;
                if !is_assignable(&got.success, expected_ty) {
                    return Err(GraphemeError::type_error(format!(
                        "error[type_mismatch]: '{ns}.{method}' parameter '{param_name}' expects {expected_ty}, found {}",
                        got.render()
                    )));
                }
            }
        }

        Ok(Ty::plain(ret_ty))
    }

    fn field_type(&self, ty: &Ty, field: &str) -> Result<Ty, GraphemeError> {
        if let Type::Optional(_) = &ty.success {
            return Err(GraphemeError::type_error(format!(
                "error[optional_access]: cannot access field '{field}' on optional type {}; narrow with 'is None' or coalesce with '??' first",
                ty.render()
            )));
        }
        let target = match &ty.success {
            Type::Ref(inner) => inner.as_ref(),
            other => other,
        };
        let Type::Named(name) = target else {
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
        Ok(Ty::plain(Type::from_type_ref(&found.type_ref)))
    }

    fn lookup(&self, name: &str, _expected: Option<&Type>) -> Result<Ty, GraphemeError> {
        self.lookup_raw(name).ok_or_else(|| {
            GraphemeError::type_error(format!("error[unresolved_name]: '{name}' is not in scope"))
        })
    }

    fn lookup_raw(&self, name: &str) -> Option<Ty> {
        if let Some(local) = self.locals.iter().rev().find(|local| local.name == name) {
            return Some(local.ty.clone());
        }
        if let Some(param) = self.def.params.iter().find(|param| param.name == name) {
            return Some(Ty::plain(Type::from_type_ref(&param.type_ref)));
        }
        self.fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, type_ref)| Ty::plain(Type::from_type_ref(type_ref)))
    }

    fn eval_value(&self, value: &Value) -> Result<Ty, GraphemeError> {
        match value {
            Value::Int(_) => Ok(Ty::plain(Type::Int)),
            Value::UInt(_) => Ok(Ty::plain(Type::Sized(ScalarKind::U64))),
            Value::SizedInt { kind, .. } => Ok(Ty::plain(Type::Sized(*kind))),
            Value::Float(_) => Ok(Ty::plain(Type::Float)),
            Value::SizedFloat { kind, .. } => Ok(Ty::plain(Type::Sized(*kind))),
            Value::Bool(_) => Ok(Ty::plain(Type::Bool)),
            Value::String(_) => Ok(Ty::plain(Type::String)),
            Value::Char(_) => Ok(Ty::plain(Type::Char)),
            Value::None => Ok(Ty::plain(Type::None)),
            Value::Variable(path) => self.tag(path),
            Value::Symbol(name) => self.lookup(name, None),
            Value::List(_)
            | Value::Tuple(_)
            | Value::Variant { .. }
            | Value::Map { .. }
            | Value::Set { .. }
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
                .map(|item| Ty::plain(Type::from_type_ref(&item.type_ref)))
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
                found.push(Type::from_type_ref(&field.type_ref));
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

#[derive(Clone, Copy)]
enum Use {
    Value,
    Bind,
    Scrutinee,
}

#[derive(Clone, Debug)]
struct Ty {
    success: Type,
    errors: BTreeSet<String>,
}

impl Ty {
    fn plain(success: Type) -> Self {
        Self {
            success,
            errors: BTreeSet::new(),
        }
    }

    fn any() -> Self {
        Self::plain(Type::Any)
    }

    fn never() -> Self {
        Self::plain(Type::Never)
    }

    fn named(name: &str) -> Self {
        Self::plain(Type::Named(name.to_string()))
    }

    fn error_value(name: &str) -> Self {
        Self::named(name)
    }

    fn render(&self) -> String {
        let success = self.success.to_string();
        if self.errors.is_empty() {
            success
        } else if self.success == Type::Never {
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
        let mut success: Option<Type> = None;
        for ty in types {
            errors.extend(ty.errors.iter().cloned());
            if let Type::Named(name) = &ty.success
                && self.cx.errors.contains_key(name)
                && types.iter().any(|other| other.success != ty.success)
            {
                errors.insert(name.clone());
                continue;
            }
            if ty.success == Type::Never {
                continue;
            }
            success = Some(match success {
                None => ty.success.clone(),
                Some(current) => merge_branch_types(&current, &ty.success),
            });
        }
        Ty {
            success: success.unwrap_or(Type::Never),
            errors,
        }
    }
}

fn narrow(got: &Type, annotation: &TypeRef) -> Result<Type, GraphemeError> {
    let expected = Type::from_type_ref(annotation);
    match got {
        Type::Any | Type::Json => Ok(expected),
        Type::List(inner)
            if matches!(inner.as_ref(), Type::Any | Type::Json)
                && matches!(expected, Type::List(_)) =>
        {
            Ok(expected)
        }
        got if is_assignable(got, &expected) => Ok(expected),
        got => Err(GraphemeError::type_error(format!(
            "error[type_mismatch]: expected {expected}, found {got}",
        ))),
    }
}

fn unary(op: UnaryOp, ty: &Ty) -> Result<Ty, GraphemeError> {
    match op {
        UnaryOp::Not => {
            if matches!(ty.success, Type::Bool | Type::Any | Type::Json) {
                Ok(Ty::plain(Type::Bool))
            } else {
                Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '!' expects Bool, found {}",
                    ty.render()
                )))
            }
        }
        UnaryOp::Neg => {
            if matches!(ty.success, Type::Int | Type::Float | Type::Any | Type::Json)
                || ty
                    .success
                    .scalar_kind()
                    .is_some_and(|k| k.is_signed_int() || k.is_float())
            {
                Ok(Ty::plain(ty.success.clone()))
            } else if ty
                .success
                .scalar_kind()
                .is_some_and(ScalarKind::is_unsigned_int)
            {
                Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: cannot apply unary '-' to unsigned type {}",
                    ty.render()
                )))
            } else {
                Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '-' expects a signed number, found {}",
                    ty.render()
                )))
            }
        }
        UnaryOp::BitNot => {
            if matches!(ty.success, Type::Any | Type::Json) || ty.success.is_integer() {
                Ok(Ty::plain(ty.success.clone()))
            } else {
                Err(GraphemeError::type_error(format!(
                    "error[type_mismatch]: '~' expects an integer type, found {}",
                    ty.render()
                )))
            }
        }
    }
}

fn binary(op: BinaryOp, left: &Ty, right: &Ty) -> Result<Ty, GraphemeError> {
    let flexible = matches!(left.success, Type::Any | Type::Json | Type::Never)
        || matches!(right.success, Type::Any | Type::Json | Type::Never);
    let result = match op {
        BinaryOp::Coalesce => {
            coalesce_type(&left.success, &right.success).map_err(GraphemeError::type_error)?
        }
        BinaryOp::And | BinaryOp::Or => {
            if flexible
                || (matches!(left.success, Type::Bool) && matches!(right.success, Type::Bool))
            {
                Type::Bool
            } else {
                return Err(op_error(op, left, right));
            }
        }
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            if !flexible
                && let (Some(lk), Some(rk)) =
                    (left.success.scalar_kind(), right.success.scalar_kind())
                && lk.is_numeric()
                && rk.is_numeric()
            {
                let numeric_compat = lk.equivalent_to(rk)
                    || matches!(
                        (&left.success, &right.success),
                        (Type::Int, Type::Float) | (Type::Float, Type::Int)
                    );
                if !numeric_compat {
                    return Err(op_error(op, left, right));
                }
            }
            Type::Bool
        }
        BinaryOp::Add
            if matches!(left.success, Type::String | Type::Any | Type::Json)
                && matches!(right.success, Type::String | Type::Any | Type::Json) =>
        {
            Type::String
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            match (&left.success, &right.success) {
                (Type::Int, Type::Int) => Type::Int,
                (Type::Int, Type::Sized(ScalarKind::I64))
                | (Type::Sized(ScalarKind::I64), Type::Int) => Type::Int,
                (Type::Float, Type::Sized(ScalarKind::F64))
                | (Type::Sized(ScalarKind::F64), Type::Float) => Type::Float,
                (Type::Int | Type::Float, Type::Int | Type::Float) => Type::Float,
                (Type::Sized(a), Type::Sized(b)) if a.equivalent_to(*b) && a.is_numeric() => {
                    Type::Sized(*a)
                }
                (Type::Any | Type::Json, _) | (_, Type::Any | Type::Json) => Type::Any,
                _ => return Err(op_error(op, left, right)),
            }
        }
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => {
            match (&left.success, &right.success) {
                (Type::Int, Type::Int) => Type::Int,
                (Type::Int, Type::Sized(ScalarKind::I64))
                | (Type::Sized(ScalarKind::I64), Type::Int) => Type::Int,
                (Type::Sized(a), Type::Sized(b)) if a.equivalent_to(*b) && a.is_integer() => {
                    Type::Sized(*a)
                }
                (Type::Any | Type::Json, t) | (t, Type::Any | Type::Json) if t.is_integer() => {
                    t.clone()
                }
                (Type::Any | Type::Json, Type::Any | Type::Json) => Type::Any,
                _ => return Err(op_error(op, left, right)),
            }
        }
        BinaryOp::Shl | BinaryOp::Shr => {
            let lhs_ok =
                matches!(left.success, Type::Any | Type::Json) || left.success.is_integer();
            let rhs_ok =
                matches!(right.success, Type::Any | Type::Json) || right.success.is_integer();
            if lhs_ok && rhs_ok {
                left.success.clone()
            } else {
                return Err(op_error(op, left, right));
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
        .map(|field| {
            let is_optional = keep_optional && field.optional;
            let type_ref = if is_optional {
                match &field.type_ref {
                    TypeRef::Optional(_) | TypeRef::Scalar(ScalarKind::None) => {
                        field.type_ref.clone()
                    }
                    other => TypeRef::Optional(Box::new(other.clone())),
                }
            } else {
                field.type_ref.clone()
            };
            Field {
                name: field.name.clone(),
                type_ref,
                optional: is_optional,
            }
        })
        .collect()
}

fn builtins() -> HashMap<String, Vec<Field>> {
    let string = TypeRef::Scalar(ScalarKind::String);
    let status = TypeRef::Named("CapabilityStatus".to_string());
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

fn unify_collection_elem(current: &Type, next: &Type, label: &str) -> Result<Type, GraphemeError> {
    if current == next {
        return Ok(current.clone());
    }
    match (current, next) {
        (Type::None, other) | (other, Type::None) => Ok(Type::optional(other.clone())),
        _ if is_assignable(next, current) => Ok(current.clone()),
        _ if is_assignable(current, next) => Ok(next.clone()),
        _ => Err(GraphemeError::type_error(format!(
            "error[type_mismatch]: {label} expects {current}, found {next}"
        ))),
    }
}

fn place_root_name(expr: &SExpr) -> Option<&str> {
    match expr {
        SExpr::Name(name) => Some(name.as_str()),
        SExpr::Field { base, .. } => place_root_name(base),
        _ => None,
    }
}
