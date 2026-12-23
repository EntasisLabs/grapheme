//! RFC-0011: Behavioral contracts (`contract`), contract signing (`sign ... for ...`
//! and `on T sign C1, C2`), inherent `on T` blocks, `@sign(...)` compile-time derives,
//! free receiver operations (`on ref T` / `on mut T`), and contract `proof` verification.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::ast::{
    BinaryOp, Cond, ContractDef, ContractMethodDef, ContractRef, Definition, EnumDef,
    EnumVariantKind, ExecutableSignature, MatchArm, MatchPattern, OpKind, Program, ProofClause,
    ProofDef, SExpr, ScalarKind, SignAttr, SignDef, SourcePos, Stmt, StructDef, TypeBound,
    TypeParam, TypeRef, Value,
};
use crate::error::GraphemeError;
use crate::generics::{mangle_name, subst_stmts, subst_type_ref};
use crate::hir::{HirExecutable, HirExecutableKind, HirParam, HirProgram};
use crate::pipeline::CompilationArtifact;

const CONTRACT_PROOF_PREFIX: &str = "__contract_proof::";

/// Ownership/borrowing mode of a method or receiver operation's `self` receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReceiverMode {
    /// Static / associated function (`Parser::New(...)`) with no `self` receiver.
    None,
    /// Owned COW value receiver (`on Self` / `on T`).
    Owned,
    /// Zero-copy read-only borrow receiver (`on ref Self` / `on ref T`).
    Ref,
    /// Exclusive mutable borrow receiver (`on mut Self` / `on mut T`).
    Mut,
}

impl ReceiverMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "static (no receiver)",
            Self::Owned => "on Self",
            Self::Ref => "on ref Self",
            Self::Mut => "on mut Self",
        }
    }
}

/// Normalized signature of a contract or inherent method (with `Self` substituted when concrete).
#[derive(Debug, Clone)]
pub struct MethodSig {
    pub kind: OpKind,
    pub name: String,
    pub receiver: ReceiverMode,
    pub params: Vec<HirParam>,
    pub output: Option<TypeRef>,
    pub throws: Vec<TypeRef>,
    pub return_on: Vec<String>,
}

/// Concrete lowered method target in `HirProgram::executable_defs`.
#[derive(Debug, Clone)]
pub struct LoweredMethod {
    pub callee_name: String,
    pub contract_name: Option<String>,
    pub method_name: String,
    pub receiver: ReceiverMode,
    /// Parameters INCLUDING `self` at index 0 when `receiver != ReceiverMode::None`.
    pub params: Vec<HirParam>,
    pub output: TypeRef,
}

/// A top-level receiver operation (`query Read<T: Cursor>() on ref T -> Char?`).
#[derive(Debug, Clone)]
pub struct FreeReceiverOp {
    pub name: String,
    pub type_params: Vec<TypeParam>,
    pub receiver: ReceiverMode,
    /// Receiver target type (unwrapped from `ref`, e.g. `Named("T")` or `Named("Parser")`).
    pub receiver_type: TypeRef,
    /// All params INCLUDING `self` at index 0.
    pub params: Vec<HirParam>,
    pub output: TypeRef,
}

/// Normalized single-contract sign (either concrete or generic template).
#[derive(Debug, Clone)]
pub struct NormalizedSign {
    pub type_params: Vec<TypeParam>,
    pub contract: ContractRef,
    pub target: TypeRef,
    pub methods: Vec<ContractMethodDef>,
}

/// Resolved method call target used by `generics.rs` to rewrite `recv.Method(args)` / `Type::Method(args)`.
#[derive(Debug, Clone)]
pub struct ResolvedCallTarget {
    pub callee_name: String,
    pub receiver: ReceiverMode,
    /// Parameters INCLUDING `self` at index 0 when `receiver != ReceiverMode::None`.
    pub params: Vec<HirParam>,
    pub output: TypeRef,
    /// If true, `callee_name` is a generic free receiver op that needs monomorphization.
    pub is_generic_free_op: bool,
}

/// Concrete signed contract entry `(contract_ref, lowered_methods_by_name)`.
pub type SignedContractEntry = (ContractRef, BTreeMap<String, LoweredMethod>);

/// Registry of all contracts, signs, inherent `on` blocks, free receiver ops, and synthesized proofs.
#[derive(Debug, Default)]
pub struct ContractRegistry {
    pub contracts: BTreeMap<String, ContractDef>,
    pub user_declared_contracts: HashSet<String>,

    /// `(target_type_key, method_name)` -> concrete inherent method.
    pub inherent_concrete: HashMap<(String, String), LoweredMethod>,
    /// Generic `on<T> Target<T> { ... }` blocks.
    pub inherent_generic: Vec<SignDef>,

    /// `target_type_key` -> list of signed contracts and their lowered methods.
    pub signed_concrete: HashMap<String, Vec<SignedContractEntry>>,
    /// Generic `sign<T> Contract for Target<T>` blocks.
    pub signed_generic: Vec<NormalizedSign>,

    /// Free top-level operations declared with `on ref T` / `on mut T` / `on T` (non-store).
    pub free_receiver_ops: HashMap<String, FreeReceiverOp>,

    /// Structural `@sign(Eq | Ord | Key)` derive assertions on concrete types.
    pub structural_derive_checks: Vec<(String, TypeBound)>,

    /// Names of synthesized `ProofDef`s emitted for contract `proof { ... }` blocks.
    pub contract_proof_names: HashSet<String>,
    /// Mangled keys of generic signs/inherent blocks already instantiated for a concrete target.
    instantiated_generic_targets: HashSet<String>,
    /// Counter for unique synthesized proof names.
    proof_counter: usize,
    /// True if the program contains any contracts, signs, inherent blocks, or free receiver ops.
    pub active: bool,
}

/// Entry point called right after `hir::lower_from_ast_with_catalog` in `pipeline.rs`.
pub fn lower_and_validate(
    ast: &mut Program,
    hir: &mut HirProgram,
) -> Result<ContractRegistry, GraphemeError> {
    let mut reg = ContractRegistry::default();

    // 1. Collect user-declared contracts and validate duplicates.
    for def in &ast.definitions {
        if let Definition::Contract(c) = def {
            reg.active = true;
            if reg.contracts.contains_key(&c.name) {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_contract]: contract '{}' is declared more than once",
                    c.name
                )));
            }
            reg.user_declared_contracts.insert(c.name.clone());
            reg.contracts.insert(c.name.clone(), c.clone());
        }
    }

    // 2. Register standard built-in contracts (Display, Debug, Clone) if not user-declared.
    register_builtin_contracts(&mut reg);

    // 3. Validate supercontract references, arities, cycles, and contract proof targets.
    validate_contracts(&reg)?;

    // 4. Expand `@sign(...)` attributes on structs and enums into `SignDef`s.
    let derived_signs = expand_sign_attrs(ast, &mut reg)?;
    if !derived_signs.is_empty() || !reg.structural_derive_checks.is_empty() {
        reg.active = true;
    }

    // 5. Collect explicit `Definition::Sign` + derived signs.
    let mut all_signs: Vec<SignDef> = ast
        .definitions
        .iter()
        .filter_map(|d| match d {
            Definition::Sign(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    if !all_signs.is_empty() {
        reg.active = true;
    }
    all_signs.extend(derived_signs);

    // 6. Normalize free receiver operations (`query Read<T: Cursor>() on ref T -> Char?`).
    normalize_free_receiver_ops(hir, &mut reg)?;

    // 7. Split & validate all `SignDef`s into inherent blocks and normalized single-contract signs.
    let mut concrete_inherent: Vec<SignDef> = Vec::new();
    let mut concrete_signs: Vec<NormalizedSign> = Vec::new();
    let mut seen_sign_keys: HashSet<String> = HashSet::new();

    for sign_def in all_signs {
        let is_generic = !sign_def.type_params.is_empty() || type_ref_has_generic(&sign_def.target);
        if sign_def.contracts.is_empty() {
            // Inherent `on Type { ... }` block.
            if is_generic {
                reg.inherent_generic.push(sign_def);
            } else {
                concrete_inherent.push(sign_def);
            }
            continue;
        }

        let normalized = split_and_validate_sign(&sign_def, &reg)?;
        for norm in normalized {
            let key = sign_coherence_key(&norm.contract, &norm.target, &norm.type_params);
            if !seen_sign_keys.insert(key) {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_contract_sign]: contract '{}' is already signed for '{}'",
                    format_contract_ref(&norm.contract),
                    type_key(&norm.target)
                )));
            }
            if is_generic {
                reg.signed_generic.push(norm);
            } else {
                concrete_signs.push(norm);
            }
        }
    }

    // 8. Lower concrete inherent `on Target` methods into `hir.executable_defs`.
    for inh in concrete_inherent {
        let target_key = type_key(&inh.target);
        for method in &inh.methods {
            if method.body.is_none() {
                return Err(GraphemeError::type_error(format!(
                    "error[missing_method_body]: inherent method '{}::{}' must have a body",
                    target_key, method.name
                )));
            }
            let lowered = lower_method_to_hir(
                &inh.target,
                &target_key,
                None,
                method,
                &inh.type_params,
                hir,
            )?;
            if reg
                .inherent_concrete
                .insert((target_key.clone(), method.name.clone()), lowered)
                .is_some()
            {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_method]: inherent method '{}::{}' is defined more than once",
                    target_key, method.name
                )));
            }
        }
    }

    // 9. Lower concrete `sign Contract for Target` methods into `hir.executable_defs` + emit contract proofs.
    for sign in &concrete_signs {
        let target_key = type_key(&sign.target);
        let mut method_map = BTreeMap::new();
        for method in &sign.methods {
            let lowered = lower_method_to_hir(
                &sign.target,
                &target_key,
                Some(&sign.contract),
                method,
                &[],
                hir,
            )?;
            method_map.insert(method.name.clone(), lowered);
        }
        emit_contract_proofs_for_sign(&sign.contract, &target_key, &method_map, ast, &mut reg);
        reg.signed_concrete
            .entry(target_key)
            .or_default()
            .push((sign.contract.clone(), method_map));
    }

    // 10. Validate supercontract requirements for all concrete and generic signs.
    for sign in &concrete_signs {
        verify_supercontracts_for_concrete(&sign.contract, &sign.target, &reg)?;
    }
    for sign in &reg.signed_generic {
        verify_supercontracts_for_generic(sign, &reg)?;
    }

    Ok(reg)
}

/// Compile-time enforcement of synthesized contract `proof { ... }` obligations.
/// Runs at the end of `pipeline::compile_program` after MIR lowering.
pub fn verify_contract_proofs(
    artifact: &CompilationArtifact,
    reg: &ContractRegistry,
) -> Result<(), GraphemeError> {
    if reg.contract_proof_names.is_empty() {
        return Ok(());
    }

    // Extra purity check: a method obligated to be `pure` cannot take `on mut Self` or `mut` params.
    let hir_by_name: HashMap<&str, &HirExecutable> = artifact
        .hir
        .executable_defs
        .iter()
        .map(|e| (e.name.as_str(), e))
        .collect();
    for def in &artifact.ast.definitions {
        if let Definition::Proof(p) = def
            && reg.contract_proof_names.contains(&p.name)
            && p.clauses
                .iter()
                .any(|c| matches!(c, ProofClause::Pure { .. }))
            && let Some(exec) = hir_by_name.get(p.target.as_str())
            && let Some(mut_param) = exec.params.iter().find(|param| param.is_mut)
        {
            return Err(GraphemeError::type_error(format!(
                "error[contract_proof_violation]: contract proof '{}' requires '{}' to be pure, but parameter '{}' is 'mut'",
                p.name, exec.name, mut_param.name
            )));
        }
    }

    let report = crate::proofs::verify_program(artifact, None);
    for proof_report in &report.proofs {
        if !reg.contract_proof_names.contains(&proof_report.name) {
            continue;
        }
        for clause in &proof_report.clauses {
            match &clause.status {
                crate::proofs::ClauseStatus::Proved { .. } => {}
                crate::proofs::ClauseStatus::Refuted { counterexample } => {
                    return Err(GraphemeError::type_error(format!(
                        "error[contract_proof_violation]: contract proof '{}' failed clause '{}': {}",
                        proof_report.name, clause.clause, counterexample
                    )));
                }
                crate::proofs::ClauseStatus::Error { reason }
                | crate::proofs::ClauseStatus::Unprovable { reason } => {
                    return Err(GraphemeError::type_error(format!(
                        "error[contract_proof_violation]: contract proof '{}' could not satisfy clause '{}': {}",
                        proof_report.name, clause.clause, reason
                    )));
                }
            }
        }
    }
    Ok(())
}

// ── Query / Resolution API for `generics.rs` ──────────────────

impl ContractRegistry {
    /// Returns true if a `TypeBound` is a known built-in structural bound or registered contract.
    pub fn is_known_bound(&self, bound: &TypeBound) -> bool {
        match bound {
            TypeBound::Eq | TypeBound::Ord | TypeBound::Key => true,
            TypeBound::Contract { name, args } => self
                .contracts
                .get(name)
                .is_some_and(|c| c.type_params.len() == args.len()),
        }
    }

    /// True if `declared` bounds on a type parameter imply `required` (including `Key => Ord => Eq`
    /// and transitive contract supercontracts such as `Debug => Display`).
    pub fn bounds_imply(&self, declared: &[TypeBound], required: &TypeBound) -> bool {
        match required {
            TypeBound::Eq => declared
                .iter()
                .any(|b| matches!(b, TypeBound::Eq | TypeBound::Ord | TypeBound::Key)),
            TypeBound::Ord => declared
                .iter()
                .any(|b| matches!(b, TypeBound::Ord | TypeBound::Key)),
            TypeBound::Key => declared.contains(&TypeBound::Key),
            TypeBound::Contract { name, args } => {
                for b in declared {
                    if let TypeBound::Contract {
                        name: dn,
                        args: da,
                    } = b
                        && self.contract_implies(dn, da, name, args, &mut HashSet::new())
                    {
                        return true;
                    }
                }
                false
            }
        }
    }

    fn contract_implies(
        &self,
        sub_name: &str,
        sub_args: &[TypeRef],
        target_name: &str,
        target_args: &[TypeRef],
        visited: &mut HashSet<String>,
    ) -> bool {
        if sub_name == target_name && sub_args == target_args {
            return true;
        }
        if !visited.insert(sub_name.to_string()) {
            return false;
        }
        let Some(cdef) = self.contracts.get(sub_name) else {
            return false;
        };
        let subst = build_param_subst(&cdef.type_params, sub_args);
        for sup in &cdef.super_contracts {
            let sup_args: Vec<TypeRef> = sup
                .args
                .iter()
                .map(|a| subst_type_ref(a, &subst))
                .collect();
            if self.contract_implies(&sup.name, &sup_args, target_name, target_args, visited) {
                return true;
            }
        }
        false
    }

    /// Checks whether a concrete type `ty` satisfies a contract bound `contract<args>`
    /// (checking concrete signs, built-in primitive Display/Debug/Clone, and generic signs).
    pub fn type_satisfies_contract(
        &self,
        ty: &TypeRef,
        contract_name: &str,
        contract_args: &[TypeRef],
        origin_map: &HashMap<String, (String, Vec<TypeRef>)>,
    ) -> bool {
        let base_ty = unwrap_ref(ty);
        // Built-in scalars automatically satisfy standard Display/Debug/Clone if not overridden.
        if matches!(
            base_ty,
            TypeRef::Scalar(
                ScalarKind::String
                    | ScalarKind::Int
                    | ScalarKind::Float
                    | ScalarKind::Bool
                    | ScalarKind::Char
            )
        ) && matches!(contract_name, "Display" | "Debug" | "Clone")
            && contract_args.is_empty()
        {
            return true;
        }

        let tkey = type_key(base_ty);
        if let Some(entries) = self.signed_concrete.get(&tkey) {
            for (cref, _) in entries {
                if self.contract_implies(
                    &cref.name,
                    &cref.args,
                    contract_name,
                    contract_args,
                    &mut HashSet::new(),
                ) {
                    return true;
                }
            }
        }

        // Check generic sign templates against the unmangled origin of `base_ty`.
        let unmangled = unmangle_type_ref(base_ty, origin_map);
        for gsign in &self.signed_generic {
            let mut subst = HashMap::new();
            let pnames: HashSet<&str> = gsign
                .type_params
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            if !match_type_pattern(&gsign.target, &unmangled, &pnames, &mut subst) {
                continue;
            }
            let inst_cargs: Vec<TypeRef> = gsign
                .contract
                .args
                .iter()
                .map(|a| subst_type_ref(a, &subst))
                .collect();
            if !self.contract_implies(
                &gsign.contract.name,
                &inst_cargs,
                contract_name,
                contract_args,
                &mut HashSet::new(),
            ) {
                continue;
            }
            // Verify bounds on `gsign.type_params` hold for the matched concrete args.
            let mut bounds_ok = true;
            for tp in &gsign.type_params {
                let Some(arg_ty) = subst.get(&tp.name) else {
                    bounds_ok = false;
                    break;
                };
                for b in &tp.bounds {
                    if let TypeBound::Contract { name, args } = b
                        && !self.type_satisfies_contract(arg_ty, name, args, origin_map)
                    {
                        bounds_ok = false;
                        break;
                    }
                }
            }
            if bounds_ok {
                return true;
            }
        }

        false
    }

    /// Definition-site resolution of `self.Method(...)` or `x.Method(...)` where `x` has type parameter `T`
    /// with bounds `bounds`.
    pub fn resolve_method_on_type_param(
        &self,
        param_name: &str,
        bounds: &[TypeBound],
        method: &str,
    ) -> Result<Option<MethodSig>, GraphemeError> {
        let mut matches: Vec<(String, MethodSig)> = Vec::new();
        let mut seen_contracts: HashSet<String> = HashSet::new();

        for bound in bounds {
            if let TypeBound::Contract { name, args } = bound {
                self.collect_contract_methods_for_bound(
                    name,
                    args,
                    &TypeRef::Named(param_name.to_string()),
                    method,
                    &mut seen_contracts,
                    &mut matches,
                );
            }
        }

        if matches.len() > 1 {
            let names: Vec<&str> = matches.iter().map(|(c, _)| c.as_str()).collect();
            return Err(GraphemeError::type_error(format!(
                "error[ambiguous_method_call]: method '{method}' on type parameter '{param_name}' matches multiple contracts ({}); disambiguate with Contract::{method}(...)",
                names.join(", ")
            )));
        }

        Ok(matches.into_iter().next().map(|(_, sig)| sig))
    }

    fn collect_contract_methods_for_bound(
        &self,
        contract_name: &str,
        contract_args: &[TypeRef],
        self_ty: &TypeRef,
        method: &str,
        visited: &mut HashSet<String>,
        out: &mut Vec<(String, MethodSig)>,
    ) {
        if !visited.insert(contract_name.to_string()) {
            return;
        }
        let Some(cdef) = self.contracts.get(contract_name) else {
            return;
        };
        let mut subst = build_param_subst(&cdef.type_params, contract_args);
        subst.insert("Self".to_string(), self_ty.clone());

        if let Some(m) = cdef.methods.iter().find(|m| m.name == method) {
            out.push((contract_name.to_string(), method_def_to_sig(m, &subst)));
        }

        for sup in &cdef.super_contracts {
            let sup_args: Vec<TypeRef> = sup
                .args
                .iter()
                .map(|a| subst_type_ref(a, &subst))
                .collect();
            self.collect_contract_methods_for_bound(
                &sup.name,
                &sup_args,
                self_ty,
                method,
                visited,
                out,
            );
        }
    }

    /// Lazily instantiates any generic `on<T>` / `sign<T>` templates matching `concrete_target`
    /// and returns newly created executable names so the monomorphizer queues them for body rewriting.
    pub fn ensure_generic_impls_for_target(
        &mut self,
        concrete_target: &TypeRef,
        origin_map: &HashMap<String, (String, Vec<TypeRef>)>,
        concrete_execs: &mut BTreeMap<String, HirExecutable>,
        pending_proofs: &mut Vec<Definition>,
    ) -> Result<Vec<String>, GraphemeError> {
        let base_ty = unwrap_ref(concrete_target);
        let tkey = type_key(base_ty);
        if !self.instantiated_generic_targets.insert(tkey.clone()) {
            return Ok(Vec::new());
        }

        let unmangled = unmangle_type_ref(base_ty, origin_map);
        let mut new_names = Vec::new();

        // 1. Generic inherent `on<T>` blocks.
        let generic_inhs = self.inherent_generic.clone();
        for ginh in &generic_inhs {
            let mut subst = HashMap::new();
            let pnames: HashSet<&str> = ginh.type_params.iter().map(|p| p.name.as_str()).collect();
            if !match_type_pattern(&ginh.target, &unmangled, &pnames, &mut subst) {
                continue;
            }
            if !self.check_template_contract_bounds(&ginh.type_params, &subst, origin_map) {
                continue;
            }
            subst.insert("Self".to_string(), base_ty.clone());
            for method in &ginh.methods {
                let mut spec_method = subst_contract_method(method, &subst);
                spec_method.type_params.clear();
                let (lowered, exec) =
                    build_lowered_method(base_ty, &tkey, None, &spec_method, &[])?;
                if !concrete_execs.contains_key(&exec.name) {
                    new_names.push(exec.name.clone());
                    concrete_execs.insert(exec.name.clone(), exec);
                }
                self.inherent_concrete
                    .insert((tkey.clone(), spec_method.name.clone()), lowered);
            }
        }

        // 2. Generic `sign<T> C for Target<T>` blocks.
        let generic_signs = self.signed_generic.clone();
        for gsign in &generic_signs {
            let mut subst = HashMap::new();
            let pnames: HashSet<&str> = gsign
                .type_params
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            if !match_type_pattern(&gsign.target, &unmangled, &pnames, &mut subst) {
                continue;
            }
            if !self.check_template_contract_bounds(&gsign.type_params, &subst, origin_map) {
                continue;
            }
            let inst_contract = ContractRef {
                name: gsign.contract.name.clone(),
                args: gsign
                    .contract
                    .args
                    .iter()
                    .map(|a| subst_type_ref(a, &subst))
                    .collect(),
            };
            subst.insert("Self".to_string(), base_ty.clone());
            let mut method_map = BTreeMap::new();
            for method in &gsign.methods {
                let mut spec_method = subst_contract_method(method, &subst);
                spec_method.type_params.clear();
                let (lowered, exec) =
                    build_lowered_method(base_ty, &tkey, Some(&inst_contract), &spec_method, &[])?;
                if !concrete_execs.contains_key(&exec.name) {
                    new_names.push(exec.name.clone());
                    concrete_execs.insert(exec.name.clone(), exec);
                }
                method_map.insert(spec_method.name.clone(), lowered);
            }
            emit_contract_proofs_into(&inst_contract, &tkey, &method_map, pending_proofs, self);
            self.signed_concrete
                .entry(tkey.clone())
                .or_default()
                .push((inst_contract, method_map));
        }

        Ok(new_names)
    }

    fn check_template_contract_bounds(
        &self,
        type_params: &[TypeParam],
        subst: &HashMap<String, TypeRef>,
        origin_map: &HashMap<String, (String, Vec<TypeRef>)>,
    ) -> bool {
        for tp in type_params {
            let Some(arg_ty) = subst.get(&tp.name) else {
                return false;
            };
            for b in &tp.bounds {
                if let TypeBound::Contract { name, args } = b
                    && !self.type_satisfies_contract(arg_ty, name, args, origin_map)
                {
                    return false;
                }
            }
        }
        true
    }

    /// Resolves `receiver.method(...)` on a concrete type:
    /// 1. Inherent `on Type` methods
    /// 2. Signed contract methods on `Type`
    /// 3. Free receiver operations (`query Read<T: Cursor>() on ref T -> Char?`)
    pub fn resolve_concrete_method(
        &mut self,
        receiver_ty: &TypeRef,
        method: &str,
        origin_map: &HashMap<String, (String, Vec<TypeRef>)>,
        concrete_execs: &mut BTreeMap<String, HirExecutable>,
        pending_proofs: &mut Vec<Definition>,
    ) -> Result<(Option<ResolvedCallTarget>, Vec<String>), GraphemeError> {
        let base_ty = unwrap_ref(receiver_ty);
        let new_names = self.ensure_generic_impls_for_target(
            base_ty,
            origin_map,
            concrete_execs,
            pending_proofs,
        )?;
        let tkey = type_key(base_ty);

        // 1. Inherent `on Type` method.
        if let Some(m) = self.inherent_concrete.get(&(tkey.clone(), method.to_string())) {
            return Ok((
                Some(ResolvedCallTarget {
                    callee_name: m.callee_name.clone(),
                    receiver: m.receiver,
                    params: m.params.clone(),
                    output: m.output.clone(),
                    is_generic_free_op: false,
                }),
                new_names,
            ));
        }

        // 2. Signed contract methods on `Type`.
        let mut contract_matches: Vec<&LoweredMethod> = Vec::new();
        if let Some(entries) = self.signed_concrete.get(&tkey) {
            for (_, methods) in entries {
                if let Some(m) = methods.get(method) {
                    contract_matches.push(m);
                }
            }
        }
        if contract_matches.len() > 1 {
            let cnames: Vec<String> = contract_matches
                .iter()
                .filter_map(|m| m.contract_name.clone())
                .collect();
            return Err(GraphemeError::type_error(format!(
                "error[ambiguous_method_call]: method '{method}' on '{tkey}' is provided by multiple contracts ({}); disambiguate with Contract::{method}(...)",
                cnames.join(", ")
            )));
        }
        if let Some(m) = contract_matches.into_iter().next() {
            return Ok((
                Some(ResolvedCallTarget {
                    callee_name: m.callee_name.clone(),
                    receiver: m.receiver,
                    params: m.params.clone(),
                    output: m.output.clone(),
                    is_generic_free_op: false,
                }),
                new_names,
            ));
        }

        // 3. Free receiver operations (`query Read<T: Cursor>() on ref T -> Char?` or `query IsEof() on ref Parser -> Bool`).
        if let Some(fop) = self.free_receiver_ops.get(method) {
            if fop.type_params.is_empty() {
                if type_key(&fop.receiver_type) == tkey {
                    return Ok((
                        Some(ResolvedCallTarget {
                            callee_name: fop.name.clone(),
                            receiver: fop.receiver,
                            params: fop.params.clone(),
                            output: fop.output.clone(),
                            is_generic_free_op: false,
                        }),
                        new_names,
                    ));
                }
            } else {
                let mut subst = HashMap::new();
                let pnames: HashSet<&str> =
                    fop.type_params.iter().map(|p| p.name.as_str()).collect();
                let unmangled = unmangle_type_ref(base_ty, origin_map);
                if match_type_pattern(&fop.receiver_type, &unmangled, &pnames, &mut subst)
                    || match_type_pattern(&fop.receiver_type, base_ty, &pnames, &mut subst)
                {
                    return Ok((
                        Some(ResolvedCallTarget {
                            callee_name: fop.name.clone(),
                            receiver: fop.receiver,
                            params: fop.params.clone(),
                            output: fop.output.clone(),
                            is_generic_free_op: true,
                        }),
                        new_names,
                    ));
                }
            }
        }

        Ok((None, new_names))
    }

    /// Resolves `Type::Method(...)`, `Type<Args>::Method(...)`, or `Contract::Method(recv, ...)` associated calls.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_associated_call(
        &mut self,
        lhs: &str,
        lhs_type_args: &[TypeRef],
        method: &str,
        first_arg_ty: Option<&TypeRef>,
        origin_map: &HashMap<String, (String, Vec<TypeRef>)>,
        concrete_execs: &mut BTreeMap<String, HirExecutable>,
        pending_proofs: &mut Vec<Definition>,
    ) -> Result<(Option<ResolvedCallTarget>, Vec<String>), GraphemeError> {
        // Case A: Disambiguated contract call `Display::Format(ref p)` / `Cursor::Peek(ref p)`.
        if self.contracts.contains_key(lhs) {
            if let Some(recv_ty) = first_arg_ty {
                let base_ty = unwrap_ref(recv_ty);
                let new_names = self.ensure_generic_impls_for_target(
                    base_ty,
                    origin_map,
                    concrete_execs,
                    pending_proofs,
                )?;
                let tkey = type_key(base_ty);
                if let Some(entries) = self.signed_concrete.get(&tkey) {
                    for (cref, methods) in entries {
                        if cref.name == lhs
                            && (lhs_type_args.is_empty() || cref.args == lhs_type_args)
                            && let Some(m) = methods.get(method)
                        {
                            return Ok((
                                Some(ResolvedCallTarget {
                                    callee_name: m.callee_name.clone(),
                                    receiver: m.receiver,
                                    params: m.params.clone(),
                                    output: m.output.clone(),
                                    is_generic_free_op: false,
                                }),
                                new_names,
                            ));
                        }
                    }
                }
                return Err(GraphemeError::type_error(format!(
                    "error[unsatisfied_type_bound]: type '{tkey}' has not signed contract '{lhs}' with method '{method}'"
                )));
            }
            return Ok((None, Vec::new()));
        }

        // Case B: Type-associated function `Parser::New(...)` or `Stack<Int>::New()`.
        let target_ty = if lhs_type_args.is_empty() {
            TypeRef::Named(lhs.to_string())
        } else {
            TypeRef::Named(mangle_name(lhs, lhs_type_args))
        };
        let new_names = self.ensure_generic_impls_for_target(
            &target_ty,
            origin_map,
            concrete_execs,
            pending_proofs,
        )?;
        let tkey = type_key(&target_ty);

        if let Some(m) = self.inherent_concrete.get(&(tkey.clone(), method.to_string())) {
            return Ok((
                Some(ResolvedCallTarget {
                    callee_name: m.callee_name.clone(),
                    receiver: m.receiver,
                    params: m.params.clone(),
                    output: m.output.clone(),
                    is_generic_free_op: false,
                }),
                new_names,
            ));
        }

        if let Some(entries) = self.signed_concrete.get(&tkey) {
            let mut found: Vec<&LoweredMethod> = Vec::new();
            for (_, methods) in entries {
                if let Some(m) = methods.get(method) {
                    found.push(m);
                }
            }
            if found.len() > 1 {
                return Err(GraphemeError::type_error(format!(
                    "error[ambiguous_method_call]: associated call '{tkey}::{method}' matches multiple signed contracts"
                )));
            }
            if let Some(m) = found.into_iter().next() {
                return Ok((
                    Some(ResolvedCallTarget {
                        callee_name: m.callee_name.clone(),
                        receiver: m.receiver,
                        params: m.params.clone(),
                        output: m.output.clone(),
                        is_generic_free_op: false,
                    }),
                    new_names,
                ));
            }
        }

        Ok((None, new_names))
    }
}

// ── Built-in Standard Contracts & `@sign(...)` Derives ────────

fn register_builtin_contracts(reg: &mut ContractRegistry) {
    if !reg.contracts.contains_key("Display") {
        reg.contracts.insert(
            "Display".to_string(),
            ContractDef {
                name: "Display".to_string(),
                type_params: Vec::new(),
                super_contracts: Vec::new(),
                methods: vec![ContractMethodDef {
                    kind: OpKind::Query,
                    name: "Format".to_string(),
                    type_params: Vec::new(),
                    variables: Vec::new(),
                    signature: Some(ExecutableSignature {
                        input: TypeRef::Ref(Box::new(TypeRef::Named("Self".to_string()))),
                        input_mut: false,
                        output: Some(TypeRef::Scalar(ScalarKind::String)),
                        return_on: Vec::new(),
                    }),
                    throws: Vec::new(),
                    directives: Vec::new(),
                    body: None,
                }],
                proof_clauses: Vec::new(),
            },
        );
    }

    if !reg.contracts.contains_key("Debug") {
        reg.contracts.insert(
            "Debug".to_string(),
            ContractDef {
                name: "Debug".to_string(),
                type_params: Vec::new(),
                super_contracts: Vec::new(),
                methods: vec![ContractMethodDef {
                    kind: OpKind::Query,
                    name: "Inspect".to_string(),
                    type_params: Vec::new(),
                    variables: Vec::new(),
                    signature: Some(ExecutableSignature {
                        input: TypeRef::Ref(Box::new(TypeRef::Named("Self".to_string()))),
                        input_mut: false,
                        output: Some(TypeRef::Scalar(ScalarKind::String)),
                        return_on: Vec::new(),
                    }),
                    throws: Vec::new(),
                    directives: Vec::new(),
                    body: None,
                }],
                proof_clauses: Vec::new(),
            },
        );
    }

    if !reg.contracts.contains_key("Clone") {
        reg.contracts.insert(
            "Clone".to_string(),
            ContractDef {
                name: "Clone".to_string(),
                type_params: Vec::new(),
                super_contracts: Vec::new(),
                methods: vec![ContractMethodDef {
                    kind: OpKind::Query,
                    name: "Clone".to_string(),
                    type_params: Vec::new(),
                    variables: Vec::new(),
                    signature: Some(ExecutableSignature {
                        input: TypeRef::Ref(Box::new(TypeRef::Named("Self".to_string()))),
                        input_mut: false,
                        output: Some(TypeRef::Named("Self".to_string())),
                        return_on: Vec::new(),
                    }),
                    throws: Vec::new(),
                    directives: Vec::new(),
                    body: None,
                }],
                proof_clauses: Vec::new(),
            },
        );
    }
}

fn expand_sign_attrs(
    ast: &Program,
    reg: &mut ContractRegistry,
) -> Result<Vec<SignDef>, GraphemeError> {
    let mut generated = Vec::new();
    for def in &ast.definitions {
        match def {
            Definition::Struct(s) if !s.sign_attrs.is_empty() => {
                for attr in &s.sign_attrs {
                    if let Some(sign) = expand_struct_sign_attr(s, attr, reg)? {
                        generated.push(sign);
                    }
                }
            }
            Definition::Enum(e) if !e.sign_attrs.is_empty() => {
                for attr in &e.sign_attrs {
                    if let Some(sign) = expand_enum_sign_attr(e, attr, reg)? {
                        generated.push(sign);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(generated)
}

fn expand_struct_sign_attr(
    s: &StructDef,
    attr: &SignAttr,
    reg: &mut ContractRegistry,
) -> Result<Option<SignDef>, GraphemeError> {
    let target = if s.type_params.is_empty() {
        TypeRef::Named(s.name.clone())
    } else {
        TypeRef::Generic {
            name: s.name.clone(),
            args: s
                .type_params
                .iter()
                .map(|p| TypeRef::Named(p.name.clone()))
                .collect(),
        }
    };

    match attr.contract.as_str() {
        "Eq" | "Ord" | "Key" => {
            if s.type_params.is_empty() {
                let bound = TypeBound::from_name(&attr.contract).unwrap();
                reg.structural_derive_checks.push((s.name.clone(), bound));
            }
            Ok(None)
        }
        "Display" => {
            let body_expr = build_struct_format_expr(s, &attr.config, "Format")?;
            let method_name = contract_single_method_name(reg, "Display", "Format");
            let type_params = derive_type_params_with_bound(&s.type_params, "Display");
            Ok(Some(SignDef {
                type_params,
                contracts: vec![ContractRef {
                    name: "Display".to_string(),
                    args: Vec::new(),
                }],
                target,
                methods: vec![make_ref_self_method(
                    &method_name,
                    TypeRef::Scalar(ScalarKind::String),
                    vec![Stmt::Return {
                        expr: Some(body_expr),
                        span: unknown_pos(),
                    }],
                )],
            }))
        }
        "Debug" => {
            let force_structural = attr
                .config
                .iter()
                .any(|(k, v)| k == "structural" && matches!(v, Value::Bool(true)));
            let user_has_default = reg.user_declared_contracts.contains("Debug")
                && reg
                    .contracts
                    .get("Debug")
                    .is_some_and(|c| c.methods.iter().all(|m| m.body.is_some()));
            let type_params = derive_type_params_with_bound(&s.type_params, "Debug");
            if user_has_default && !force_structural {
                return Ok(Some(SignDef {
                    type_params,
                    contracts: vec![ContractRef {
                        name: "Debug".to_string(),
                        args: Vec::new(),
                    }],
                    target,
                    methods: Vec::new(),
                }));
            }
            let body_expr = build_struct_format_expr(s, &attr.config, "Inspect")?;
            let method_name = contract_single_method_name(reg, "Debug", "Inspect");
            Ok(Some(SignDef {
                type_params,
                contracts: vec![ContractRef {
                    name: "Debug".to_string(),
                    args: Vec::new(),
                }],
                target,
                methods: vec![make_ref_self_method(
                    &method_name,
                    TypeRef::Scalar(ScalarKind::String),
                    vec![Stmt::Return {
                        expr: Some(body_expr),
                        span: unknown_pos(),
                    }],
                )],
            }))
        }
        "Clone" => {
            let fields: Vec<(String, SExpr)> = s
                .fields
                .iter()
                .map(|f| {
                    (
                        f.name.clone(),
                        SExpr::Field {
                            base: Box::new(SExpr::Name("self".to_string())),
                            field: f.name.clone(),
                        },
                    )
                })
                .collect();
            let method_name = contract_single_method_name(reg, "Clone", "Clone");
            let type_params = derive_type_params_with_bound(&s.type_params, "Clone");
            Ok(Some(SignDef {
                type_params,
                contracts: vec![ContractRef {
                    name: "Clone".to_string(),
                    args: Vec::new(),
                }],
                target,
                methods: vec![make_ref_self_method(
                    &method_name,
                    TypeRef::Named("Self".to_string()),
                    vec![Stmt::Return {
                        expr: Some(SExpr::Struct {
                            name: s.name.clone(),
                            type_args: s
                                .type_params
                                .iter()
                                .map(|p| TypeRef::Named(p.name.clone()))
                                .collect(),
                            fields,
                        }),
                        span: unknown_pos(),
                    }],
                )],
            }))
        }
        other => {
            if let Some(cdef) = reg.contracts.get(other)
                && cdef.type_params.is_empty()
                && cdef.methods.iter().all(|m| m.body.is_some())
            {
                return Ok(Some(SignDef {
                    type_params: s.type_params.clone(),
                    contracts: vec![ContractRef {
                        name: other.to_string(),
                        args: Vec::new(),
                    }],
                    target,
                    methods: Vec::new(),
                }));
            }
            Err(GraphemeError::type_error(format!(
                "error[cannot_derive_contract]: cannot auto-derive '@sign({other})' on struct '{}'; supported derives are Display, Debug, Clone, Eq, Ord, Key, or contracts with default method bodies",
                s.name
            )))
        }
    }
}

fn expand_enum_sign_attr(
    e: &EnumDef,
    attr: &SignAttr,
    reg: &mut ContractRegistry,
) -> Result<Option<SignDef>, GraphemeError> {
    let target = if e.type_params.is_empty() {
        TypeRef::Named(e.name.clone())
    } else {
        TypeRef::Generic {
            name: e.name.clone(),
            args: e
                .type_params
                .iter()
                .map(|p| TypeRef::Named(p.name.clone()))
                .collect(),
        }
    };

    match attr.contract.as_str() {
        "Eq" | "Ord" | "Key" => {
            if e.type_params.is_empty() {
                let bound = TypeBound::from_name(&attr.contract).unwrap();
                reg.structural_derive_checks.push((e.name.clone(), bound));
            }
            Ok(None)
        }
        "Display" | "Debug" => {
            let is_debug = attr.contract == "Debug";
            let user_has_default = is_debug
                && reg.user_declared_contracts.contains("Debug")
                && reg
                    .contracts
                    .get("Debug")
                    .is_some_and(|c| c.methods.iter().all(|m| m.body.is_some()));
            let type_params = derive_type_params_with_bound(&e.type_params, &attr.contract);
            if user_has_default {
                return Ok(Some(SignDef {
                    type_params,
                    contracts: vec![ContractRef {
                        name: attr.contract.clone(),
                        args: Vec::new(),
                    }],
                    target,
                    methods: Vec::new(),
                }));
            }
            let fallback = if is_debug { "Inspect" } else { "Format" };
            let method_name = contract_single_method_name(reg, &attr.contract, fallback);
            let arms = build_enum_format_arms(e, fallback);
            Ok(Some(SignDef {
                type_params,
                contracts: vec![ContractRef {
                    name: attr.contract.clone(),
                    args: Vec::new(),
                }],
                target,
                methods: vec![make_ref_self_method(
                    &method_name,
                    TypeRef::Scalar(ScalarKind::String),
                    vec![Stmt::Return {
                        expr: Some(SExpr::Match {
                            scrutinee: Box::new(SExpr::Name("self".to_string())),
                            arms,
                        }),
                        span: unknown_pos(),
                    }],
                )],
            }))
        }
        "Clone" => {
            let method_name = contract_single_method_name(reg, "Clone", "Clone");
            let type_params = derive_type_params_with_bound(&e.type_params, "Clone");
            let arms = build_enum_clone_arms(e);
            Ok(Some(SignDef {
                type_params,
                contracts: vec![ContractRef {
                    name: "Clone".to_string(),
                    args: Vec::new(),
                }],
                target,
                methods: vec![make_ref_self_method(
                    &method_name,
                    TypeRef::Named("Self".to_string()),
                    vec![Stmt::Return {
                        expr: Some(SExpr::Match {
                            scrutinee: Box::new(SExpr::Name("self".to_string())),
                            arms,
                        }),
                        span: unknown_pos(),
                    }],
                )],
            }))
        }
        other => {
            if let Some(cdef) = reg.contracts.get(other)
                && cdef.type_params.is_empty()
                && cdef.methods.iter().all(|m| m.body.is_some())
            {
                return Ok(Some(SignDef {
                    type_params: e.type_params.clone(),
                    contracts: vec![ContractRef {
                        name: other.to_string(),
                        args: Vec::new(),
                    }],
                    target,
                    methods: Vec::new(),
                }));
            }
            Err(GraphemeError::type_error(format!(
                "error[cannot_derive_contract]: cannot auto-derive '@sign({other})' on enum '{}'",
                e.name
            )))
        }
    }
}

fn contract_single_method_name(reg: &ContractRegistry, contract: &str, fallback: &str) -> String {
    reg.contracts
        .get(contract)
        .and_then(|c| c.methods.first())
        .map(|m| m.name.clone())
        .unwrap_or_else(|| fallback.to_string())
}

fn derive_type_params_with_bound(params: &[TypeParam], contract: &str) -> Vec<TypeParam> {
    params
        .iter()
        .map(|p| {
            let mut bounds = p.bounds.clone();
            let b = TypeBound::Contract {
                name: contract.to_string(),
                args: Vec::new(),
            };
            if !bounds.contains(&b) {
                bounds.push(b);
            }
            TypeParam {
                name: p.name.clone(),
                bounds,
            }
        })
        .collect()
}

fn make_ref_self_method(name: &str, output: TypeRef, body: Vec<Stmt>) -> ContractMethodDef {
    ContractMethodDef {
        kind: OpKind::Query,
        name: name.to_string(),
        type_params: Vec::new(),
        variables: Vec::new(),
        signature: Some(ExecutableSignature {
            input: TypeRef::Ref(Box::new(TypeRef::Named("Self".to_string()))),
            input_mut: false,
            output: Some(output),
            return_on: Vec::new(),
        }),
        throws: Vec::new(),
        directives: Vec::new(),
        body: Some(body),
    }
}

fn build_struct_format_expr(
    s: &StructDef,
    config: &[(String, Value)],
    contract_method: &str,
) -> Result<SExpr, GraphemeError> {
    let type_param_names: HashSet<&str> = s.type_params.iter().map(|p| p.name.as_str()).collect();
    let mut selected_single: Option<String> = None;
    let mut selected_list: Option<Vec<String>> = None;

    for (k, v) in config {
        match k.as_str() {
            "field" => match v {
                Value::String(fname) => selected_single = Some(fname.clone()),
                _ => {
                    return Err(GraphemeError::type_error(format!(
                        "error[invalid_sign_config]: @sign config 'field' on '{}' must be a string",
                        s.name
                    )));
                }
            },
            "fields" => match v {
                Value::List(items) => {
                    let mut names = Vec::new();
                    for item in items {
                        if let Value::String(fname) = item {
                            names.push(fname.clone());
                        } else {
                            return Err(GraphemeError::type_error(format!(
                                "error[invalid_sign_config]: @sign config 'fields' on '{}' must contain strings",
                                s.name
                            )));
                        }
                    }
                    selected_list = Some(names);
                }
                _ => {
                    return Err(GraphemeError::type_error(format!(
                        "error[invalid_sign_config]: @sign config 'fields' on '{}' must be a list of field names",
                        s.name
                    )));
                }
            },
            "structural" => {}
            other => {
                return Err(GraphemeError::type_error(format!(
                    "error[invalid_sign_config]: unknown @sign config key '{other}' on '{}'",
                    s.name
                )));
            }
        }
    }

    if let Some(fname) = selected_single {
        let Some(field) = s.fields.iter().find(|f| f.name == fname) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_field]: @sign config references unknown field '{fname}' on struct '{}'",
                s.name
            )));
        };
        let access = SExpr::Field {
            base: Box::new(SExpr::Name("self".to_string())),
            field: fname,
        };
        return Ok(format_value_expr(
            access,
            &field.type_ref,
            &type_param_names,
            contract_method,
        ));
    }

    let field_names: Vec<String> = if let Some(list) = selected_list {
        for fname in &list {
            if !s.fields.iter().any(|f| f.name == *fname) {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_field]: @sign config references unknown field '{fname}' on struct '{}'",
                    s.name
                )));
            }
        }
        list
    } else {
        s.fields.iter().map(|f| f.name.clone()).collect()
    };

    if field_names.is_empty() {
        return Ok(SExpr::Value(Value::String(format!("{} {{}}", s.name))));
    }

    let mut acc = SExpr::Value(Value::String(format!("{} {{ ", s.name)));
    for (idx, fname) in field_names.iter().enumerate() {
        let field = s.fields.iter().find(|f| f.name == *fname).unwrap();
        let prefix = if idx == 0 {
            format!("{fname}: ")
        } else {
            format!(", {fname}: ")
        };
        acc = concat_str(acc, SExpr::Value(Value::String(prefix)));
        let access = SExpr::Field {
            base: Box::new(SExpr::Name("self".to_string())),
            field: fname.clone(),
        };
        let formatted = format_value_expr(
            access,
            &field.type_ref,
            &type_param_names,
            contract_method,
        );
        acc = concat_str(acc, formatted);
    }
    Ok(concat_str(acc, SExpr::Value(Value::String(" }".to_string()))))
}

fn format_value_expr(
    expr: SExpr,
    ty: &TypeRef,
    type_params: &HashSet<&str>,
    contract_method: &str,
) -> SExpr {
    match unwrap_ref(ty) {
        TypeRef::Scalar(ScalarKind::String) => expr,
        TypeRef::Scalar(
            ScalarKind::Int | ScalarKind::Float | ScalarKind::Bool | ScalarKind::Char,
        ) => SExpr::MethodCall {
            receiver: Box::new(expr),
            method: "to_string".to_string(),
            args: Vec::new(),
        },
        TypeRef::Named(n) if type_params.contains(n.as_str()) => SExpr::MethodCall {
            receiver: Box::new(expr),
            method: contract_method.to_string(),
            args: Vec::new(),
        },
        TypeRef::Named(_) | TypeRef::Generic { .. } => SExpr::MethodCall {
            receiver: Box::new(expr),
            method: contract_method.to_string(),
            args: Vec::new(),
        },
        _ => SExpr::MethodCall {
            receiver: Box::new(expr),
            method: "to_string".to_string(),
            args: Vec::new(),
        },
    }
}

fn build_enum_format_arms(e: &EnumDef, contract_method: &str) -> Vec<MatchArm> {
    let type_param_names: HashSet<&str> = e.type_params.iter().map(|p| p.name.as_str()).collect();
    let mut arms = Vec::new();
    for v in &e.variants {
        match &v.kind {
            EnumVariantKind::Unit => {
                arms.push(MatchArm {
                    pattern: MatchPattern::VariantUnit {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                    },
                    expr: Some(SExpr::Value(Value::String(format!("{}::{}", e.name, v.name)))),
                    block: None,
                });
            }
            EnumVariantKind::Tuple(tys) => {
                let bindings: Vec<String> = (0..tys.len()).map(|i| format!("__v{i}")).collect();
                let mut acc = SExpr::Value(Value::String(format!("{}::{}(", e.name, v.name)));
                for (i, (b, ty)) in bindings.iter().zip(tys.iter()).enumerate() {
                    if i > 0 {
                        acc = concat_str(acc, SExpr::Value(Value::String(", ".to_string())));
                    }
                    acc = concat_str(
                        acc,
                        format_value_expr(
                            SExpr::Name(b.clone()),
                            ty,
                            &type_param_names,
                            contract_method,
                        ),
                    );
                }
                acc = concat_str(acc, SExpr::Value(Value::String(")".to_string())));
                arms.push(MatchArm {
                    pattern: MatchPattern::VariantTuple {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                        bindings,
                    },
                    expr: Some(acc),
                    block: None,
                });
            }
            EnumVariantKind::Record(fields) => {
                let pat_fields: Vec<(String, String)> = fields
                    .iter()
                    .map(|f| (f.name.clone(), format!("__f_{}", f.name)))
                    .collect();
                let mut acc = SExpr::Value(Value::String(format!("{}::{} {{ ", e.name, v.name)));
                for (i, (f, (_, bind))) in fields.iter().zip(pat_fields.iter()).enumerate() {
                    let prefix = if i == 0 {
                        format!("{}: ", f.name)
                    } else {
                        format!(", {}: ", f.name)
                    };
                    acc = concat_str(acc, SExpr::Value(Value::String(prefix)));
                    acc = concat_str(
                        acc,
                        format_value_expr(
                            SExpr::Name(bind.clone()),
                            &f.type_ref,
                            &type_param_names,
                            contract_method,
                        ),
                    );
                }
                acc = concat_str(acc, SExpr::Value(Value::String(" }".to_string())));
                arms.push(MatchArm {
                    pattern: MatchPattern::VariantRecord {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                        fields: pat_fields,
                    },
                    expr: Some(acc),
                    block: None,
                });
            }
        }
    }
    arms
}

fn build_enum_clone_arms(e: &EnumDef) -> Vec<MatchArm> {
    let type_args: Vec<TypeRef> = e
        .type_params
        .iter()
        .map(|p| TypeRef::Named(p.name.clone()))
        .collect();
    let mut arms = Vec::new();
    for v in &e.variants {
        match &v.kind {
            EnumVariantKind::Unit => {
                arms.push(MatchArm {
                    pattern: MatchPattern::VariantUnit {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                    },
                    expr: Some(SExpr::VariantUnit {
                        enum_name: e.name.clone(),
                        type_args: type_args.clone(),
                        variant: v.name.clone(),
                    }),
                    block: None,
                });
            }
            EnumVariantKind::Tuple(tys) => {
                let bindings: Vec<String> = (0..tys.len()).map(|i| format!("__v{i}")).collect();
                let args: Vec<SExpr> = bindings.iter().map(|b| SExpr::Name(b.clone())).collect();
                arms.push(MatchArm {
                    pattern: MatchPattern::VariantTuple {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                        bindings,
                    },
                    expr: Some(SExpr::VariantTuple {
                        enum_name: e.name.clone(),
                        type_args: type_args.clone(),
                        variant: v.name.clone(),
                        args,
                    }),
                    block: None,
                });
            }
            EnumVariantKind::Record(fields) => {
                let pat_fields: Vec<(String, String)> = fields
                    .iter()
                    .map(|f| (f.name.clone(), format!("__f_{}", f.name)))
                    .collect();
                let out_fields: Vec<(String, SExpr)> = pat_fields
                    .iter()
                    .map(|(fname, bind)| (fname.clone(), SExpr::Name(bind.clone())))
                    .collect();
                arms.push(MatchArm {
                    pattern: MatchPattern::VariantRecord {
                        enum_name: e.name.clone(),
                        variant: v.name.clone(),
                        fields: pat_fields,
                    },
                    expr: Some(SExpr::Struct {
                        name: format!("{}::{}", e.name, v.name),
                        type_args: type_args.clone(),
                        fields: out_fields,
                    }),
                    block: None,
                });
            }
        }
    }
    arms
}

fn concat_str(a: SExpr, b: SExpr) -> SExpr {
    SExpr::Binary(BinaryOp::Add, Box::new(a), Box::new(b))
}

// ── Contract Validation & Sign Normalization ──────────────────

fn validate_contracts(reg: &ContractRegistry) -> Result<(), GraphemeError> {
    for (name, cdef) in &reg.contracts {
        let mut method_names = HashSet::new();
        for m in &cdef.methods {
            if !method_names.insert(m.name.clone()) {
                return Err(GraphemeError::type_error(format!(
                    "error[duplicate_method]: contract '{name}' declares method '{}' more than once",
                    m.name
                )));
            }
        }
        for sup in &cdef.super_contracts {
            let Some(sdef) = reg.contracts.get(&sup.name) else {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_contract]: supercontract '{}' on contract '{name}' is not declared",
                    sup.name
                )));
            };
            if sdef.type_params.len() != sup.args.len() {
                return Err(GraphemeError::type_error(format!(
                    "error[wrong_type_arity]: supercontract '{}' expects {} type argument(s), found {}",
                    sup.name,
                    sdef.type_params.len(),
                    sup.args.len()
                )));
            }
        }
        for pc in &cdef.proof_clauses {
            if let Some(target_m) = &pc.target_method
                && !method_names.contains(target_m)
            {
                return Err(GraphemeError::type_error(format!(
                    "error[unknown_contract_method]: contract '{name}' proof targets unknown method '{target_m}'"
                )));
            }
        }
    }

    // Cycle check across supercontracts.
    let mut state: HashMap<&str, u8> = HashMap::new(); // 0=unvisited, 1=visiting, 2=done
    for name in reg.contracts.keys() {
        check_contract_cycle(name, reg, &mut state)?;
    }
    Ok(())
}

fn check_contract_cycle<'a>(
    name: &'a str,
    reg: &'a ContractRegistry,
    state: &mut HashMap<&'a str, u8>,
) -> Result<(), GraphemeError> {
    match state.get(name).copied() {
        Some(2) => return Ok(()),
        Some(1) => {
            return Err(GraphemeError::type_error(format!(
                "error[contract_cycle]: supercontract cycle detected involving '{name}'"
            )));
        }
        _ => {}
    }
    state.insert(name, 1);
    if let Some(cdef) = reg.contracts.get(name) {
        for sup in &cdef.super_contracts {
            check_contract_cycle(&sup.name, reg, state)?;
        }
    }
    state.insert(name, 2);
    Ok(())
}

fn split_and_validate_sign(
    sign_def: &SignDef,
    reg: &ContractRegistry,
) -> Result<Vec<NormalizedSign>, GraphemeError> {
    // 1. Verify all referenced contracts exist and have matching type-arg arity.
    for cref in &sign_def.contracts {
        let Some(cdef) = reg.contracts.get(&cref.name) else {
            return Err(GraphemeError::type_error(format!(
                "error[unknown_contract]: contract '{}' is not declared",
                cref.name
            )));
        };
        if cdef.type_params.len() != cref.args.len() {
            return Err(GraphemeError::type_error(format!(
                "error[wrong_type_arity]: contract '{}' expects {} type argument(s), found {}",
                cref.name,
                cdef.type_params.len(),
                cref.args.len()
            )));
        }
    }

    // 2. For multi-sign `on T sign C1, C2 { ... }`, route each method unambiguously to its contract.
    let mut method_owner: HashMap<String, usize> = HashMap::new();
    for (idx, cref) in sign_def.contracts.iter().enumerate() {
        let cdef = &reg.contracts[&cref.name];
        for m in &cdef.methods {
            if let Some(&prev_idx) = method_owner.get(&m.name) {
                let prev_name = &sign_def.contracts[prev_idx].name;
                return Err(GraphemeError::type_error(format!(
                    "error[ambiguous_multi_sign_method]: contracts '{prev_name}' and '{}' both declare method '{}'; split them into separate 'sign' blocks",
                    cref.name, m.name
                )));
            }
            method_owner.insert(m.name.clone(), idx);
        }
    }

    let mut per_contract_methods: Vec<HashMap<String, ContractMethodDef>> =
        vec![HashMap::new(); sign_def.contracts.len()];
    for m in &sign_def.methods {
        if m.body.is_none() {
            return Err(GraphemeError::type_error(format!(
                "error[missing_method_body]: signed method '{}' must have a body",
                m.name
            )));
        }
        let Some(&owner_idx) = method_owner.get(&m.name) else {
            let clist: Vec<&str> = sign_def.contracts.iter().map(|c| c.name.as_str()).collect();
            return Err(GraphemeError::type_error(format!(
                "error[unknown_contract_method]: method '{}' is not declared by contract(s) {}; place inherent methods in an 'on {} {{ ... }}' block",
                m.name,
                clist.join(", "),
                type_key(&sign_def.target)
            )));
        };
        if per_contract_methods[owner_idx]
            .insert(m.name.clone(), m.clone())
            .is_some()
        {
            return Err(GraphemeError::type_error(format!(
                "error[duplicate_method]: method '{}' is implemented more than once in sign block",
                m.name
            )));
        }
    }

    // 3. Validate signatures and inherit default bodies for each contract in the block.
    let mut out = Vec::with_capacity(sign_def.contracts.len());
    for (idx, cref) in sign_def.contracts.iter().enumerate() {
        let cdef = &reg.contracts[&cref.name];
        let mut subst = build_param_subst(&cdef.type_params, &cref.args);
        subst.insert("Self".to_string(), sign_def.target.clone());

        let provided = &per_contract_methods[idx];
        let mut final_methods = Vec::with_capacity(cdef.methods.len());

        for req in &cdef.methods {
            let expected_sig = method_def_to_sig(req, &subst);
            if let Some(imp) = provided.get(&req.name) {
                let mut self_subst = HashMap::new();
                self_subst.insert("Self".to_string(), sign_def.target.clone());
                let actual_sig = method_def_to_sig(imp, &self_subst);
                check_method_sig_compat(&cref.name, &sign_def.target, &expected_sig, &actual_sig)?;
                final_methods.push(imp.clone());
            } else if req.body.is_some() {
                // Inherit default body with `Self` and contract type args substituted.
                final_methods.push(subst_contract_method(req, &subst));
            } else {
                return Err(GraphemeError::type_error(format!(
                    "error[missing_contract_method]: '{}' signing '{}' is missing required method '{}'",
                    type_key(&sign_def.target),
                    cref.name,
                    req.name
                )));
            }
        }

        out.push(NormalizedSign {
            type_params: sign_def.type_params.clone(),
            contract: cref.clone(),
            target: sign_def.target.clone(),
            methods: final_methods,
        });
    }

    Ok(out)
}

fn check_method_sig_compat(
    contract_name: &str,
    target: &TypeRef,
    expected: &MethodSig,
    actual: &MethodSig,
) -> Result<(), GraphemeError> {
    let tname = type_key(target);
    if expected.receiver != actual.receiver {
        return Err(GraphemeError::type_error(format!(
            "error[contract_signature_mismatch]: method '{}::{}' on '{tname}' has receiver '{}', but contract '{contract_name}' requires '{}'",
            contract_name,
            expected.name,
            actual.receiver.label(),
            expected.receiver.label()
        )));
    }
    if expected.params.len() != actual.params.len() {
        return Err(GraphemeError::type_error(format!(
            "error[contract_signature_mismatch]: method '{}::{}' on '{tname}' has {} parameter(s), but contract '{contract_name}' expects {}",
            contract_name,
            expected.name,
            actual.params.len(),
            expected.params.len()
        )));
    }
    for (ep, ap) in expected.params.iter().zip(actual.params.iter()) {
        if ep.is_mut != ap.is_mut || ep.type_ref != ap.type_ref {
            return Err(GraphemeError::type_error(format!(
                "error[contract_signature_mismatch]: parameter '{}' of '{}::{}' on '{tname}' does not match contract signature",
                ap.name, contract_name, expected.name
            )));
        }
    }
    if expected.output != actual.output {
        return Err(GraphemeError::type_error(format!(
            "error[contract_signature_mismatch]: return type of '{}::{}' on '{tname}' does not match contract '{contract_name}'",
            contract_name, expected.name
        )));
    }
    for t in &actual.throws {
        if !expected.throws.contains(t) {
            return Err(GraphemeError::type_error(format!(
                "error[contract_signature_mismatch]: method '{}::{}' on '{tname}' throws undeclared error not permitted by contract '{contract_name}'",
                contract_name, expected.name
            )));
        }
    }
    if expected.return_on != actual.return_on {
        return Err(GraphemeError::type_error(format!(
            "error[contract_signature_mismatch]: return provenance 'on' of '{}::{}' on '{tname}' does not match contract '{contract_name}'",
            contract_name, expected.name
        )));
    }
    Ok(())
}

fn verify_supercontracts_for_concrete(
    contract: &ContractRef,
    target: &TypeRef,
    reg: &ContractRegistry,
) -> Result<(), GraphemeError> {
    let Some(cdef) = reg.contracts.get(&contract.name) else {
        return Ok(());
    };
    let subst = build_param_subst(&cdef.type_params, &contract.args);
    let tkey = type_key(target);
    for sup in &cdef.super_contracts {
        let sup_args: Vec<TypeRef> = sup
            .args
            .iter()
            .map(|a| subst_type_ref(a, &subst))
            .collect();
        let satisfied_by_other = reg
            .signed_concrete
            .get(&tkey)
            .is_some_and(|entries| {
                entries.iter().any(|(cref, _)| {
                    !(cref.name == contract.name && cref.args == contract.args)
                        && reg.contract_implies(
                            &cref.name,
                            &cref.args,
                            &sup.name,
                            &sup_args,
                            &mut HashSet::new(),
                        )
                })
            });
        if !satisfied_by_other {
            return Err(GraphemeError::type_error(format!(
                "error[missing_supercontract]: '{}' signs '{}' which requires supercontract '{}', but '{}' has not signed '{}'",
                tkey,
                contract.name,
                sup.name,
                tkey,
                sup.name
            )));
        }
    }
    Ok(())
}

fn verify_supercontracts_for_generic(
    sign: &NormalizedSign,
    reg: &ContractRegistry,
) -> Result<(), GraphemeError> {
    let Some(cdef) = reg.contracts.get(&sign.contract.name) else {
        return Ok(());
    };
    let subst = build_param_subst(&cdef.type_params, &sign.contract.args);
    for sup in &cdef.super_contracts {
        let sup_args: Vec<TypeRef> = sup
            .args
            .iter()
            .map(|a| subst_type_ref(a, &subst))
            .collect();
        let has_matching = reg.signed_generic.iter().any(|gs| {
            gs.target == sign.target && gs.contract.name == sup.name && gs.contract.args == sup_args
        });
        if !has_matching {
            return Err(GraphemeError::type_error(format!(
                "error[missing_supercontract]: generic sign of '{}' for '{}' requires supercontract '{}'",
                sign.contract.name,
                type_key(&sign.target),
                sup.name
            )));
        }
    }
    Ok(())
}

// ── Free Receiver Ops & HIR Method Lowering ───────────────────

fn normalize_free_receiver_ops(
    hir: &mut HirProgram,
    reg: &mut ContractRegistry,
) -> Result<(), GraphemeError> {
    let store_names: HashSet<String> = hir.stores.iter().map(|s| s.name.clone()).collect();
    for exec in &mut hir.executable_defs {
        if exec.store.is_some() || !exec.pipelines.is_empty() || exec.statements.is_empty() {
            continue;
        }
        let Some(input_ty) = exec.input_type.clone() else {
            continue;
        };
        if matches!(input_ty, TypeRef::Scalar(ScalarKind::Any)) {
            continue;
        }
        if let TypeRef::Named(ref n) = input_ty
            && store_names.contains(n)
        {
            continue;
        }
        // Treat `on ref T`, `on mut T`, or `on T` (when body references `self`) as a receiver op.
        let is_ref = matches!(input_ty, TypeRef::Ref(_));
        let is_mut = exec.input_mut;
        let uses_self = stmts_reference_ident(&exec.statements, "self");
        if !is_ref && !is_mut && !uses_self {
            continue;
        }

        reg.active = true;
        let receiver = if is_mut {
            ReceiverMode::Mut
        } else if is_ref {
            ReceiverMode::Ref
        } else {
            ReceiverMode::Owned
        };
        let receiver_type = unwrap_ref(&input_ty).clone();

        // Prepend `self` as param 0 if not already present.
        if !exec.params.iter().any(|p| p.name == "self") {
            exec.params.insert(
                0,
                HirParam {
                    name: "self".to_string(),
                    type_ref: input_ty,
                    default: None,
                    required: true,
                    bare: true,
                    is_mut,
                },
            );
        }
        exec.input_type = None;
        exec.input_mut = false;

        reg.free_receiver_ops.insert(
            exec.name.clone(),
            FreeReceiverOp {
                name: exec.name.clone(),
                type_params: exec.type_params.clone(),
                receiver,
                receiver_type,
                params: exec.params.clone(),
                output: exec
                    .output_type
                    .clone()
                    .unwrap_or(TypeRef::Scalar(ScalarKind::Any)),
            },
        );
    }
    Ok(())
}

fn build_lowered_method(
    target: &TypeRef,
    target_key: &str,
    contract: Option<&ContractRef>,
    method: &ContractMethodDef,
    block_type_params: &[TypeParam],
) -> Result<(LoweredMethod, HirExecutable), GraphemeError> {
    let mut self_subst = HashMap::new();
    self_subst.insert("Self".to_string(), target.clone());

    let callee_name = match contract {
        Some(c) if c.args.is_empty() => format!("{target_key}__{}__{}", c.name, method.name),
        Some(c) => format!(
            "{target_key}__{}__{}",
            mangle_name(&c.name, &c.args),
            method.name
        ),
        None => format!("{target_key}__{}", method.name),
    };

    let receiver = method_receiver_mode(method);
    let mut params = Vec::new();
    if receiver != ReceiverMode::None {
        let self_ty = match receiver {
            ReceiverMode::Ref => TypeRef::Ref(Box::new(target.clone())),
            ReceiverMode::Mut | ReceiverMode::Owned => target.clone(),
            ReceiverMode::None => unreachable!(),
        };
        params.push(HirParam {
            name: "self".to_string(),
            type_ref: self_ty,
            default: None,
            required: true,
            bare: true,
            is_mut: receiver == ReceiverMode::Mut,
        });
    }

    for v in &method.variables {
        params.push(HirParam {
            name: v.name.clone(),
            type_ref: subst_type_ref(&v.type_ref, &self_subst),
            default: None,
            required: v.default.is_none(),
            bare: true,
            is_mut: v.is_mut,
        });
    }

    let output_type = method
        .signature
        .as_ref()
        .and_then(|s| s.output.as_ref())
        .map(|t| subst_type_ref(t, &self_subst));
    let return_on = method
        .signature
        .as_ref()
        .map(|s| s.return_on.clone())
        .unwrap_or_default();
    let throws: Vec<TypeRef> = method
        .throws
        .iter()
        .map(|t| subst_type_ref(t, &self_subst))
        .collect();

    let mut statements = method.body.clone().unwrap_or_default();
    subst_stmts(&mut statements, &self_subst);

    let mut all_type_params = block_type_params.to_vec();
    all_type_params.extend(method.type_params.iter().cloned());

    let lowered = LoweredMethod {
        callee_name: callee_name.clone(),
        contract_name: contract.map(|c| c.name.clone()),
        method_name: method.name.clone(),
        receiver,
        params: params.clone(),
        output: output_type
            .clone()
            .unwrap_or(TypeRef::Scalar(ScalarKind::Any)),
    };

    let exec = HirExecutable {
        kind: match method.kind {
            OpKind::Query => HirExecutableKind::Query,
            OpKind::Mutation => HirExecutableKind::Mutation,
        },
        name: callee_name,
        type_params: all_type_params,
        params,
        input_type: None,
        input_mut: false,
        output_type,
        return_on,
        loop_directive_count: 0,
        loop_args: None,
        recursive_directive_count: 0,
        recursive_args: None,
        recursive_max_depth: None,
        retry_directive_count: 0,
        retry_args: None,
        timeout_directive_count: 0,
        timeout_args: None,
        intent_args: None,
        store: None,
        span: None,
        throws,
        statements,
        pipelines: Vec::new(),
    };

    Ok((lowered, exec))
}

fn lower_method_to_hir(
    target: &TypeRef,
    target_key: &str,
    contract: Option<&ContractRef>,
    method: &ContractMethodDef,
    block_type_params: &[TypeParam],
    hir: &mut HirProgram,
) -> Result<LoweredMethod, GraphemeError> {
    let (lowered, exec) =
        build_lowered_method(target, target_key, contract, method, block_type_params)?;
    if !hir.executable_defs.iter().any(|e| e.name == exec.name) {
        hir.executable_defs.push(exec);
    }
    Ok(lowered)
}

fn emit_contract_proofs_for_sign(
    contract: &ContractRef,
    target_key: &str,
    methods: &BTreeMap<String, LoweredMethod>,
    ast: &mut Program,
    reg: &mut ContractRegistry,
) {
    emit_contract_proofs_into(contract, target_key, methods, &mut ast.definitions, reg);
}

fn emit_contract_proofs_into(
    contract: &ContractRef,
    target_key: &str,
    methods: &BTreeMap<String, LoweredMethod>,
    defs: &mut Vec<Definition>,
    reg: &mut ContractRegistry,
) {
    let Some(cdef) = reg.contracts.get(&contract.name).cloned() else {
        return;
    };
    if cdef.proof_clauses.is_empty() {
        return;
    }

    // Group clauses per target lowered executable so each executable gets one clean ProofDef.
    let mut clauses_by_callee: BTreeMap<(String, String), Vec<ProofClause>> = BTreeMap::new();
    for cpc in &cdef.proof_clauses {
        if let Some(mname) = &cpc.target_method {
            if let Some(lm) = methods.get(mname) {
                clauses_by_callee
                    .entry((mname.clone(), lm.callee_name.clone()))
                    .or_default()
                    .push(cpc.clause.clone());
            }
        } else {
            for (mname, lm) in methods {
                clauses_by_callee
                    .entry((mname.clone(), lm.callee_name.clone()))
                    .or_default()
                    .push(cpc.clause.clone());
            }
        }
    }

    for ((mname, callee_name), clauses) in clauses_by_callee {
        reg.proof_counter += 1;
        let proof_name = format!(
            "{CONTRACT_PROOF_PREFIX}{}::{target_key}::{mname}#{}",
            contract.name, reg.proof_counter
        );
        reg.contract_proof_names.insert(proof_name.clone());
        defs.push(Definition::Proof(ProofDef {
            name: proof_name,
            target: callee_name,
            clauses,
            span: None,
        }));
    }
}

// ── Small Type / AST Helpers ──────────────────────────────────

pub fn method_receiver_mode(m: &ContractMethodDef) -> ReceiverMode {
    let Some(sig) = &m.signature else {
        return ReceiverMode::None;
    };
    if sig.input_mut {
        return ReceiverMode::Mut;
    }
    match &sig.input {
        TypeRef::Scalar(ScalarKind::Any) => ReceiverMode::None,
        TypeRef::Ref(_) => ReceiverMode::Ref,
        _ => ReceiverMode::Owned,
    }
}

fn method_def_to_sig(m: &ContractMethodDef, subst: &HashMap<String, TypeRef>) -> MethodSig {
    let params: Vec<HirParam> = m
        .variables
        .iter()
        .map(|v| HirParam {
            name: v.name.clone(),
            type_ref: subst_type_ref(&v.type_ref, subst),
            default: None,
            required: v.default.is_none(),
            bare: true,
            is_mut: v.is_mut,
        })
        .collect();
    let output = m
        .signature
        .as_ref()
        .and_then(|s| s.output.as_ref())
        .map(|t| subst_type_ref(t, subst));
    let return_on = m
        .signature
        .as_ref()
        .map(|s| s.return_on.clone())
        .unwrap_or_default();
    let throws = m
        .throws
        .iter()
        .map(|t| subst_type_ref(t, subst))
        .collect();
    MethodSig {
        kind: m.kind.clone(),
        name: m.name.clone(),
        receiver: method_receiver_mode(m),
        params,
        output,
        throws,
        return_on,
    }
}

fn subst_contract_method(
    m: &ContractMethodDef,
    subst: &HashMap<String, TypeRef>,
) -> ContractMethodDef {
    let mut out = m.clone();
    for v in &mut out.variables {
        v.type_ref = subst_type_ref(&v.type_ref, subst);
    }
    if let Some(sig) = &mut out.signature {
        sig.input = subst_type_ref(&sig.input, subst);
        if let Some(o) = &mut sig.output {
            *o = subst_type_ref(o, subst);
        }
    }
    for t in &mut out.throws {
        *t = subst_type_ref(t, subst);
    }
    if let Some(body) = &mut out.body {
        subst_stmts(body, subst);
    }
    out
}

fn build_param_subst(params: &[TypeParam], args: &[TypeRef]) -> HashMap<String, TypeRef> {
    params
        .iter()
        .zip(args.iter())
        .map(|(p, a)| (p.name.clone(), a.clone()))
        .collect()
}

pub fn unwrap_ref(ty: &TypeRef) -> &TypeRef {
    match ty {
        TypeRef::Ref(inner) => inner.as_ref(),
        other => other,
    }
}

pub fn type_key(ty: &TypeRef) -> String {
    match unwrap_ref(ty) {
        TypeRef::Named(n) => n.clone(),
        TypeRef::Generic { name, args } => mangle_name(name, args),
        TypeRef::Scalar(s) => format!("{s:?}"),
        TypeRef::List(inner) => format!("List__{}", type_key(inner)),
        TypeRef::Set(inner) => format!("Set__{}", type_key(inner)),
        TypeRef::Map(k, v) => format!("Map__{}__{}", type_key(k), type_key(v)),
        TypeRef::Optional(inner) => format!("Opt__{}", type_key(inner)),
        TypeRef::Tuple(es) => format!(
            "Tuple__{}",
            es.iter().map(type_key).collect::<Vec<_>>().join("__")
        ),
        TypeRef::Ref(inner) => type_key(inner),
    }
}

fn type_ref_has_generic(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Generic { .. } => true,
        TypeRef::List(i) | TypeRef::Set(i) | TypeRef::Optional(i) | TypeRef::Ref(i) => {
            type_ref_has_generic(i)
        }
        TypeRef::Map(k, v) => type_ref_has_generic(k) || type_ref_has_generic(v),
        TypeRef::Tuple(es) => es.iter().any(type_ref_has_generic),
        TypeRef::Named(_) | TypeRef::Scalar(_) => false,
    }
}

fn sign_coherence_key(
    contract: &ContractRef,
    target: &TypeRef,
    type_params: &[TypeParam],
) -> String {
    let pnames: HashSet<&str> = type_params.iter().map(|p| p.name.as_str()).collect();
    let canon = |t: &TypeRef| canonical_pattern_key(t, &pnames);
    let cargs = contract
        .args
        .iter()
        .map(canon)
        .collect::<Vec<_>>()
        .join(",");
    format!("{}<{cargs}>::{}", contract.name, canon(target))
}

fn canonical_pattern_key(ty: &TypeRef, pnames: &HashSet<&str>) -> String {
    match ty {
        TypeRef::Named(n) if pnames.contains(n.as_str()) => "_".to_string(),
        TypeRef::Named(n) => n.clone(),
        TypeRef::Generic { name, args } => format!(
            "{name}<{}>",
            args.iter()
                .map(|a| canonical_pattern_key(a, pnames))
                .collect::<Vec<_>>()
                .join(",")
        ),
        TypeRef::List(i) => format!("[{}]", canonical_pattern_key(i, pnames)),
        TypeRef::Set(i) => format!("Set<{}>", canonical_pattern_key(i, pnames)),
        TypeRef::Map(k, v) => format!(
            "Map<{},{}>",
            canonical_pattern_key(k, pnames),
            canonical_pattern_key(v, pnames)
        ),
        TypeRef::Optional(i) => format!("{}?", canonical_pattern_key(i, pnames)),
        TypeRef::Ref(i) => format!("ref {}", canonical_pattern_key(i, pnames)),
        TypeRef::Tuple(es) => format!(
            "({})",
            es.iter()
                .map(|e| canonical_pattern_key(e, pnames))
                .collect::<Vec<_>>()
                .join(",")
        ),
        TypeRef::Scalar(s) => format!("{s:?}"),
    }
}

fn format_contract_ref(c: &ContractRef) -> String {
    if c.args.is_empty() {
        c.name.clone()
    } else {
        format!(
            "{}<{}>",
            c.name,
            c.args.iter().map(type_key).collect::<Vec<_>>().join(", ")
        )
    }
}

fn unmangle_type_ref(
    ty: &TypeRef,
    origin_map: &HashMap<String, (String, Vec<TypeRef>)>,
) -> TypeRef {
    match ty {
        TypeRef::Named(n) => {
            if let Some((base, args)) = origin_map.get(n) {
                TypeRef::Generic {
                    name: base.clone(),
                    args: args
                        .iter()
                        .map(|a| unmangle_type_ref(a, origin_map))
                        .collect(),
                }
            } else {
                ty.clone()
            }
        }
        TypeRef::Generic { name, args } => TypeRef::Generic {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| unmangle_type_ref(a, origin_map))
                .collect(),
        },
        TypeRef::List(i) => TypeRef::List(Box::new(unmangle_type_ref(i, origin_map))),
        TypeRef::Set(i) => TypeRef::Set(Box::new(unmangle_type_ref(i, origin_map))),
        TypeRef::Map(k, v) => TypeRef::Map(
            Box::new(unmangle_type_ref(k, origin_map)),
            Box::new(unmangle_type_ref(v, origin_map)),
        ),
        TypeRef::Optional(i) => TypeRef::Optional(Box::new(unmangle_type_ref(i, origin_map))),
        TypeRef::Ref(i) => TypeRef::Ref(Box::new(unmangle_type_ref(i, origin_map))),
        TypeRef::Tuple(es) => TypeRef::Tuple(
            es.iter()
                .map(|e| unmangle_type_ref(e, origin_map))
                .collect(),
        ),
        TypeRef::Scalar(_) => ty.clone(),
    }
}

fn match_type_pattern(
    pattern: &TypeRef,
    concrete: &TypeRef,
    pnames: &HashSet<&str>,
    subst: &mut HashMap<String, TypeRef>,
) -> bool {
    match (pattern, concrete) {
        (TypeRef::Named(p), c) if pnames.contains(p.as_str()) => {
            if let Some(existing) = subst.get(p) {
                existing == c
            } else {
                subst.insert(p.clone(), c.clone());
                true
            }
        }
        (TypeRef::Named(a), TypeRef::Named(b)) => a == b,
        (
            TypeRef::Generic {
                name: na,
                args: aa,
            },
            TypeRef::Generic {
                name: nb,
                args: ab,
            },
        ) if na == nb && aa.len() == ab.len() => aa
            .iter()
            .zip(ab.iter())
            .all(|(x, y)| match_type_pattern(x, y, pnames, subst)),
        (TypeRef::List(a), TypeRef::List(b))
        | (TypeRef::Set(a), TypeRef::Set(b))
        | (TypeRef::Optional(a), TypeRef::Optional(b))
        | (TypeRef::Ref(a), TypeRef::Ref(b)) => match_type_pattern(a, b, pnames, subst),
        (TypeRef::Map(ka, va), TypeRef::Map(kb, vb)) => {
            match_type_pattern(ka, kb, pnames, subst) && match_type_pattern(va, vb, pnames, subst)
        }
        (TypeRef::Tuple(ea), TypeRef::Tuple(eb)) if ea.len() == eb.len() => ea
            .iter()
            .zip(eb.iter())
            .all(|(x, y)| match_type_pattern(x, y, pnames, subst)),
        (TypeRef::Scalar(a), TypeRef::Scalar(b)) => a == b,
        _ => false,
    }
}

fn stmts_reference_ident(stmts: &[Stmt], ident: &str) -> bool {
    stmts.iter().any(|s| stmt_references_ident(s, ident))
}

fn stmt_references_ident(stmt: &Stmt, ident: &str) -> bool {
    match stmt {
        Stmt::Let { expr, .. } | Stmt::LetTuple { expr, .. } | Stmt::Expr { expr, .. } => {
            sexpr_references_ident(expr, ident)
        }
        Stmt::Assign { target, expr, .. } => {
            target == ident || sexpr_references_ident(expr, ident)
        }
        Stmt::Return { expr, .. } => expr
            .as_ref()
            .is_some_and(|e| sexpr_references_ident(e, ident)),
        Stmt::Assert { cond, .. } => sexpr_references_ident(cond, ident),
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => {
            let cond_expr = match cond {
                Cond::Expr(e) | Cond::Is { expr: e, .. } | Cond::IsNone { expr: e } => e,
            };
            sexpr_references_ident(cond_expr, ident)
                || stmts_reference_ident(then_body, ident)
                || else_body
                    .as_ref()
                    .is_some_and(|b| stmts_reference_ident(b, ident))
        }
        Stmt::While {
            cond, max, body, ..
        } => {
            max.as_ref()
                .is_some_and(|m| sexpr_references_ident(m, ident))
                || sexpr_references_ident(cond, ident)
                || stmts_reference_ident(body, ident)
        }
        Stmt::Loop { max, body, .. } => {
            max.as_ref()
                .is_some_and(|m| sexpr_references_ident(m, ident))
                || stmts_reference_ident(body, ident)
        }
        Stmt::For { iterable, body, .. } => {
            let iter_refs = match iterable {
                crate::ast::ForIterable::Collection(e) => sexpr_references_ident(e, ident),
                crate::ast::ForIterable::Range { start, end, .. } => {
                    sexpr_references_ident(start, ident) || sexpr_references_ident(end, ident)
                }
            };
            iter_refs || stmts_reference_ident(body, ident)
        }
        Stmt::Break { .. } | Stmt::Continue { .. } => false,
        Stmt::Match {
            scrutinee, arms, ..
        } => {
            sexpr_references_ident(scrutinee, ident)
                || arms.iter().any(|a| {
                    a.expr
                        .as_ref()
                        .is_some_and(|e| sexpr_references_ident(e, ident))
                        || a.block
                            .as_ref()
                            .is_some_and(|b| stmts_reference_ident(b, ident))
                })
        }
        Stmt::Fail { fields, .. } => fields
            .iter()
            .any(|(_, e)| sexpr_references_ident(e, ident)),
    }
}

fn sexpr_references_ident(expr: &SExpr, ident: &str) -> bool {
    match expr {
        SExpr::Name(n) => n == ident,
        SExpr::Field { base, .. }
        | SExpr::TupleIndex { tuple: base, .. }
        | SExpr::Question(base)
        | SExpr::Unary(_, base)
        | SExpr::Move(base)
        | SExpr::Ref(base)
        | SExpr::MutArg(base) => sexpr_references_ident(base, ident),
        SExpr::Binary(_, l, r) => {
            sexpr_references_ident(l, ident) || sexpr_references_ident(r, ident)
        }
        SExpr::MethodCall { receiver, args, .. } => {
            sexpr_references_ident(receiver, ident)
                || args.iter().any(|(_, a)| sexpr_references_ident(a, ident))
        }
        SExpr::Call { args, .. } | SExpr::Struct { fields: args, .. } | SExpr::Object(args) => {
            args.iter().any(|(_, a)| sexpr_references_ident(a, ident))
        }
        SExpr::VariantTuple { args, .. }
        | SExpr::Tuple(args)
        | SExpr::List(args)
        | SExpr::Set { items: args, .. } => args.iter().any(|a| sexpr_references_ident(a, ident)),
        SExpr::Map { entries, .. } => entries
            .iter()
            .any(|(k, v)| sexpr_references_ident(k, ident) || sexpr_references_ident(v, ident)),
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            sexpr_references_ident(cond, ident)
                || sexpr_references_ident(then_expr, ident)
                || sexpr_references_ident(else_expr, ident)
        }
        SExpr::Match { scrutinee, arms } => {
            sexpr_references_ident(scrutinee, ident)
                || arms.iter().any(|a| {
                    a.expr
                        .as_ref()
                        .is_some_and(|e| sexpr_references_ident(e, ident))
                        || a.block
                            .as_ref()
                            .is_some_and(|b| stmts_reference_ident(b, ident))
                })
        }
        SExpr::Value(_) | SExpr::VariantUnit { .. } => false,
    }
}

fn unknown_pos() -> SourcePos {
    SourcePos { line: 0, column: 0 }
}
