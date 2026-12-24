//! Canonical static type representation for Grapheme (RFC-0008).
//!
//! Single source of truth for type normalization (`(T?)? -> T?`, `None? -> None`),
//! assignability (non-optional by default; `T` auto-lifts to `T?`; `None` only
//! inhabits `None`, `T?`, `Any`, or `Json`), coalesce (`??`) typing, and display
//! formatting across compiler passes.

use std::fmt;

use serde_json::Value as JsonValue;

use crate::ast::{ScalarKind, TypeRef};

/// Canonical resolved type shared across compiler passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    Int,
    Float,
    Bool,
    String,
    Char,
    Bytes,
    /// Fixed-width numeric primitive (`u8`..`u64`, `usize`, `i8`..`i64`, `isize`, `f32`, `f64`) (RFC-0014).
    Sized(ScalarKind),
    /// Unit/singleton absence type (`None`).
    None,
    /// Diverging / uninhabited type (e.g., `return` / `fail` branch).
    Never,
    Any,
    Json,
    /// Optional type `T?` (`T | None`), always normalized (never nested `Optional(Optional(_))`).
    Optional(Box<Type>),
    /// Homogeneous list `[T]`.
    List(Box<Type>),
    /// Deterministic ordered map `Map<K, V>`.
    Map(Box<Type>, Box<Type>),
    /// Deterministic ordered set `Set<T>`.
    Set(Box<Type>),
    /// Nominal phantom-typed entity identifier `Id<T>` (RFC-0018).
    Id(Box<Type>),
    /// Fixed-length heterogeneous tuple `(A, B, ...)`.
    Tuple(Vec<Type>),
    /// Scoped zero-copy read borrow `ref T` (RFC-0009).
    Ref(Box<Type>),
    /// Named user or built-in type (struct, enum, error, store).
    Named(String),
    /// Parameterized user generic type application: `Spanned<Expr>`, `Result<Int, String>` (RFC-0010).
    Generic {
        name: String,
        args: Vec<Type>,
    },
}

impl Type {
    /// Construct a normalized optional type:
    /// - `(T?)?` -> `T?`
    /// - `None?` -> `None`
    /// - `Never?` -> `None`
    /// - `Any?` -> `Any`
    /// - `Json?` -> `Json`
    pub fn optional(inner: Type) -> Type {
        match inner {
            Type::Optional(_) | Type::None | Type::Any | Type::Json => inner,
            Type::Never => Type::None,
            other => Type::Optional(Box::new(other)),
        }
    }

    /// Lower an AST [`TypeRef`] into a normalized [`Type`].
    pub fn from_type_ref(type_ref: &TypeRef) -> Type {
        match type_ref {
            TypeRef::Scalar(kind) => match kind {
                ScalarKind::String => Type::String,
                ScalarKind::Int => Type::Int,
                ScalarKind::Float => Type::Float,
                ScalarKind::Bool => Type::Bool,
                ScalarKind::Char => Type::Char,
                ScalarKind::Bytes => Type::Bytes,
                ScalarKind::None => Type::None,
                ScalarKind::Any => Type::Any,
                ScalarKind::Json => Type::Json,
                sized => Type::Sized(*sized),
            },
            TypeRef::Named(name) => Type::Named(name.clone()),
            TypeRef::Generic { name, args } => Type::Generic {
                name: name.clone(),
                args: args.iter().map(Type::from_type_ref).collect(),
            },
            TypeRef::List(inner) => Type::List(Box::new(Type::from_type_ref(inner))),
            TypeRef::Map(k, v) => Type::Map(
                Box::new(Type::from_type_ref(k)),
                Box::new(Type::from_type_ref(v)),
            ),
            TypeRef::Set(elem) => Type::Set(Box::new(Type::from_type_ref(elem))),
            TypeRef::Id(entity) => Type::Id(Box::new(Type::from_type_ref(entity))),
            TypeRef::Tuple(elems) => Type::Tuple(elems.iter().map(Type::from_type_ref).collect()),
            TypeRef::Optional(inner) => Type::optional(Type::from_type_ref(inner)),
            TypeRef::Ref(inner) => Type::Ref(Box::new(Type::from_type_ref(inner))),
        }
    }

    /// Convert a resolved [`Type`] back into an AST [`TypeRef`] (used during monomorphization).
    pub fn to_type_ref(&self) -> TypeRef {
        match self {
            Type::Int => TypeRef::Scalar(ScalarKind::Int),
            Type::Float => TypeRef::Scalar(ScalarKind::Float),
            Type::Bool => TypeRef::Scalar(ScalarKind::Bool),
            Type::String => TypeRef::Scalar(ScalarKind::String),
            Type::Char => TypeRef::Scalar(ScalarKind::Char),
            Type::Bytes => TypeRef::Scalar(ScalarKind::Bytes),
            Type::Sized(kind) => TypeRef::Scalar(*kind),
            Type::None | Type::Never => TypeRef::Scalar(ScalarKind::None),
            Type::Any => TypeRef::Scalar(ScalarKind::Any),
            Type::Json => TypeRef::Scalar(ScalarKind::Json),
            Type::Optional(inner) => TypeRef::Optional(Box::new(inner.to_type_ref())),
            Type::List(inner) => TypeRef::List(Box::new(inner.to_type_ref())),
            Type::Map(k, v) => TypeRef::Map(Box::new(k.to_type_ref()), Box::new(v.to_type_ref())),
            Type::Set(elem) => TypeRef::Set(Box::new(elem.to_type_ref())),
            Type::Id(entity) => TypeRef::Id(Box::new(entity.to_type_ref())),
            Type::Tuple(elems) => TypeRef::Tuple(elems.iter().map(Type::to_type_ref).collect()),
            Type::Ref(inner) => TypeRef::Ref(Box::new(inner.to_type_ref())),
            Type::Named(name) => TypeRef::Named(name.clone()),
            Type::Generic { name, args } => TypeRef::Generic {
                name: name.clone(),
                args: args.iter().map(Type::to_type_ref).collect(),
            },
        }
    }

    /// Infer a [`Type`] from a static JSON value (such as a parameter default).
    pub fn from_json(value: &JsonValue) -> Type {
        match value {
            JsonValue::Null => Type::None,
            JsonValue::Bool(_) => Type::Bool,
            JsonValue::Number(number) if number.is_f64() => Type::Float,
            JsonValue::Number(_) => Type::Int,
            JsonValue::String(_) => Type::String,
            JsonValue::Array(_) => Type::List(Box::new(Type::Any)),
            JsonValue::Object(map) if map.len() == 1 && map.contains_key("$bytes") => Type::Bytes,
            JsonValue::Object(_) => Type::Any,
        }
    }

    /// Returns the inner non-optional type if `self` is `Optional(T)`.
    pub fn unwrap_optional(&self) -> Option<&Type> {
        match self {
            Type::Optional(inner) => Some(inner),
            _ => None,
        }
    }

    /// Returns the inner borrowed type if `self` is `Ref(T)`.
    pub fn unwrap_ref(&self) -> Option<&Type> {
        match self {
            Type::Ref(inner) => Some(inner),
            _ => None,
        }
    }

    /// True if `self` is `Optional(_)`, `None`, `Any`, or `Json`.
    pub fn accepts_none(&self) -> bool {
        matches!(
            self,
            Type::Optional(_) | Type::None | Type::Any | Type::Json
        )
    }

    pub fn is_dynamic(&self) -> bool {
        matches!(self, Type::Any | Type::Json)
    }

    pub fn scalar_kind(&self) -> Option<ScalarKind> {
        Some(match self {
            Type::Int => ScalarKind::Int,
            Type::Float => ScalarKind::Float,
            Type::Bool => ScalarKind::Bool,
            Type::String => ScalarKind::String,
            Type::Char => ScalarKind::Char,
            Type::Bytes => ScalarKind::Bytes,
            Type::Sized(k) => *k,
            Type::None => ScalarKind::None,
            Type::Any => ScalarKind::Any,
            Type::Json => ScalarKind::Json,
            _ => return None,
        })
    }

    pub fn is_integer(&self) -> bool {
        self.scalar_kind().is_some_and(ScalarKind::is_integer)
    }

    pub fn is_float(&self) -> bool {
        self.scalar_kind().is_some_and(ScalarKind::is_float)
    }

    pub fn is_numeric(&self) -> bool {
        self.scalar_kind().is_some_and(ScalarKind::is_numeric)
    }

    /// Narrow away `None` (e.g., in the `else` branch of `if x is None`, or the
    /// `_` arm of `match x { None => ..., _ => ... }`).
    pub fn without_none(&self) -> Type {
        match self {
            Type::Optional(inner) => (**inner).clone(),
            Type::None => Type::Never,
            other => other.clone(),
        }
    }

    /// True if this type directly contains a `ref` borrow or references a `ref struct`.
    pub fn contains_ref(&self, is_ref_struct: &impl Fn(&str) -> bool) -> bool {
        match self {
            Type::Ref(_) => true,
            Type::Named(name) => is_ref_struct(name),
            Type::Generic { name, args } => {
                is_ref_struct(name) || args.iter().any(|a| a.contains_ref(is_ref_struct))
            }
            Type::Optional(inner) | Type::List(inner) | Type::Set(inner) => {
                inner.contains_ref(is_ref_struct)
            }
            Type::Map(k, v) => k.contains_ref(is_ref_struct) || v.contains_ref(is_ref_struct),
            Type::Tuple(elems) => elems.iter().any(|e| e.contains_ref(is_ref_struct)),
            _ => false,
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Int => f.write_str("Int"),
            Type::Float => f.write_str("Float"),
            Type::Bool => f.write_str("Bool"),
            Type::String => f.write_str("String"),
            Type::Char => f.write_str("Char"),
            Type::Bytes => f.write_str("Bytes"),
            Type::Sized(kind) => f.write_str(kind.as_str()),
            Type::None => f.write_str("None"),
            Type::Never => f.write_str("nothing"),
            Type::Any => f.write_str("Any"),
            Type::Json => f.write_str("Json"),
            Type::Optional(inner) => write!(f, "{inner}?"),
            Type::List(inner) => write!(f, "[{inner}]"),
            Type::Map(k, v) => write!(f, "Map<{k}, {v}>"),
            Type::Set(elem) => write!(f, "Set<{elem}>"),
            Type::Id(entity) => write!(f, "Id<{entity}>"),
            Type::Tuple(elems) => {
                f.write_str("(")?;
                for (i, elem) in elems.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{elem}")?;
                }
                f.write_str(")")
            }
            Type::Ref(inner) => write!(f, "ref {inner}"),
            Type::Named(name) => f.write_str(name),
            Type::Generic { name, args } => {
                write!(f, "{name}<")?;
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{arg}")?;
                }
                f.write_str(">")
            }
        }
    }
}

/// Format an AST [`TypeRef`] using canonical Grapheme type notation (`T?`, `[T]`, `Map<K, V>`, `Set<T>`, `(A, B)`, `ref T`, `None`, ...).
pub fn type_ref_label(type_ref: &TypeRef) -> String {
    Type::from_type_ref(type_ref).to_string()
}

/// True if `ty` has deterministic structural equality and total ordering,
/// allowing it to be used as a `Map<K, V>` key or `Set<T>` element (RFC-0008 §B.2 & §D.2).
///
/// Keyable types: `String`, integer scalars (`Int`, `u8`..`usize`, `i8`..`isize`), `Bool`, `Char`,
/// declared unit-only `enum`s, and tuples whose elements are all keyable.
pub fn is_keyable(ty: &Type, is_unit_enum: impl Fn(&str) -> bool) -> bool {
    is_keyable_ref(ty, &is_unit_enum)
}

fn is_keyable_ref(ty: &Type, is_unit_enum: &impl Fn(&str) -> bool) -> bool {
    match ty {
        Type::String | Type::Int | Type::Bool | Type::Char | Type::Id(_) => true,
        Type::Sized(kind) => kind.is_integer(),
        Type::Named(name) => is_unit_enum(name),
        Type::Tuple(elems) => elems.iter().all(|e| is_keyable_ref(e, is_unit_enum)),
        _ => false,
    }
}

/// Validate that every nested `Map<K, V>` key and `Set<T>` element inside `ty` is keyable.
pub fn validate_keyability(ty: &Type, is_unit_enum: &impl Fn(&str) -> bool) -> Result<(), String> {
    match ty {
        Type::Map(k, v) => {
            if !is_keyable_ref(k, is_unit_enum) {
                return Err(format!(
                    "error[non_keyable_type]: type '{k}' cannot be used as a Map key; only String, Int, Bool, Char, unit enums, and tuples of keyable types are keyable"
                ));
            }
            validate_keyability(k, is_unit_enum)?;
            validate_keyability(v, is_unit_enum)
        }
        Type::Set(elem) => {
            if !is_keyable_ref(elem, is_unit_enum) {
                return Err(format!(
                    "error[non_keyable_type]: type '{elem}' cannot be used as a Set element; only String, Int, Bool, Char, unit enums, and tuples of keyable types are keyable"
                ));
            }
            validate_keyability(elem, is_unit_enum)
        }
        Type::List(inner) | Type::Optional(inner) | Type::Ref(inner) => {
            validate_keyability(inner, is_unit_enum)
        }
        Type::Tuple(elems) => {
            for elem in elems {
                validate_keyability(elem, is_unit_enum)?;
            }
            Ok(())
        }
        Type::Generic { args, .. } => {
            for arg in args {
                validate_keyability(arg, is_unit_enum)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validate keyability for an AST [`TypeRef`].
pub fn validate_type_ref_keyability(
    type_ref: &TypeRef,
    is_unit_enum: &impl Fn(&str) -> bool,
) -> Result<(), String> {
    validate_keyability(&Type::from_type_ref(type_ref), is_unit_enum)
}

/// Fail-closed assignability check:
/// - `Any` and `Json` remain dynamic escape hatches.
/// - `None` is assignable ONLY to `None`, `T?`, `Any`, or `Json`.
/// - `T` auto-lifts into `T?`.
/// - `T?` is NOT assignable to non-optional `T`.
/// - `ref T` is assignable to `ref U` when `T` is assignable to `U` (and auto-lifts to `(ref U)?`),
///   but `ref T` is NEVER implicitly assignable to owned `T` (requires explicit `.to_owned()`).
/// - `Int` widens to `Float` (and `Float?`).
pub fn is_assignable(got: &Type, expected: &Type) -> bool {
    match (got, expected) {
        (Type::Any | Type::Json, _) | (_, Type::Any | Type::Json) => true,
        (Type::Never, _) => false,
        (Type::None, Type::None | Type::Optional(_)) => true,
        (Type::None, _) => false,
        (Type::Optional(g), Type::Optional(e)) => is_assignable(g, e),
        (Type::Optional(_), _) => false,
        (g, Type::Optional(e)) => is_assignable(g, e),
        (Type::Ref(g), Type::Ref(e)) => is_assignable(g, e),
        (Type::Ref(_), _) | (_, Type::Ref(_)) => false,
        (Type::Int, Type::Sized(ScalarKind::I64)) | (Type::Sized(ScalarKind::I64), Type::Int) => {
            true
        }
        (Type::Float, Type::Sized(ScalarKind::F64))
        | (Type::Sized(ScalarKind::F64), Type::Float) => true,
        (Type::Sized(a), Type::Sized(b)) => a.equivalent_to(*b),
        (Type::Int, Type::Float) => true,
        (Type::List(g), Type::List(e)) => is_assignable(g, e),
        (Type::Map(gk, gv), Type::Map(ek, ev)) => is_assignable(gk, ek) && is_assignable(gv, ev),
        (Type::Set(g), Type::Set(e)) => is_assignable(g, e),
        (Type::Id(g), Type::Id(e)) => g == e,
        (Type::Tuple(g), Type::Tuple(e)) => {
            g.len() == e.len() && g.iter().zip(e.iter()).all(|(gi, ei)| is_assignable(gi, ei))
        }
        (Type::Generic { name: gn, args: ga }, Type::Generic { name: en, args: ea }) => {
            gn == en
                && ga.len() == ea.len()
                && ga
                    .iter()
                    .zip(ea.iter())
                    .all(|(gi, ei)| is_assignable(gi, ei))
        }
        (left, right) => left == right,
    }
}

/// Merge two branch result types (e.g., `if`/`else` or `match` arms).
///
/// - `T` merged with `None` produces `T?`!
/// - `T` merged with `T?` produces `T?`!
/// - `Int` merged with `Float` produces `Float` (and `Int` with `Float?` produces `Float?`).
/// - Incompatible types widen to `Any`.
pub fn merge_branch_types(left: &Type, right: &Type) -> Type {
    match (left, right) {
        (Type::Never, other) | (other, Type::Never) => other.clone(),
        (Type::Any, _) | (_, Type::Any) => Type::Any,
        (Type::Json, _) | (_, Type::Json) => Type::Json,
        (Type::None, other) | (other, Type::None) => Type::optional(other.clone()),
        (Type::Optional(a), Type::Optional(b)) => Type::optional(merge_branch_types(a, b)),
        (Type::Optional(a), b) | (b, Type::Optional(a)) => Type::optional(merge_branch_types(a, b)),
        (Type::Ref(a), Type::Ref(b)) => Type::Ref(Box::new(merge_branch_types(a, b))),
        (Type::Int, Type::Sized(ScalarKind::I64)) | (Type::Sized(ScalarKind::I64), Type::Int) => {
            Type::Int
        }
        (Type::Float, Type::Sized(ScalarKind::F64))
        | (Type::Sized(ScalarKind::F64), Type::Float) => Type::Float,
        (Type::Int, Type::Float) | (Type::Float, Type::Int) => Type::Float,
        (Type::List(a), Type::List(b)) => Type::List(Box::new(merge_branch_types(a, b))),
        (Type::Map(ak, av), Type::Map(bk, bv)) => Type::Map(
            Box::new(merge_branch_types(ak, bk)),
            Box::new(merge_branch_types(av, bv)),
        ),
        (Type::Set(a), Type::Set(b)) => Type::Set(Box::new(merge_branch_types(a, b))),
        (Type::Id(a), Type::Id(b)) if a == b => Type::Id(a.clone()),
        (Type::Tuple(a), Type::Tuple(b)) if a.len() == b.len() => Type::Tuple(
            a.iter()
                .zip(b.iter())
                .map(|(ai, bi)| merge_branch_types(ai, bi))
                .collect(),
        ),
        (Type::Generic { name: an, args: aa }, Type::Generic { name: bn, args: ba })
            if an == bn && aa.len() == ba.len() =>
        {
            Type::Generic {
                name: an.clone(),
                args: aa
                    .iter()
                    .zip(ba.iter())
                    .map(|(ai, bi)| merge_branch_types(ai, bi))
                    .collect(),
            }
        }
        (a, b) if a == b => a.clone(),
        _ => Type::Any,
    }
}

/// Type-check `lhs ?? rhs` (short-circuiting optional coalesce).
///
/// - `T? ?? T` -> `T`
/// - `T? ?? T?` -> `T?`
/// - `None ?? T` -> `T`
/// - `Any ?? T` -> `T` (or `Any` if `T` is `None`)
/// - Non-optional `T ?? rhs` -> `error[non_optional_coalesce]`
pub fn coalesce_type(lhs: &Type, rhs: &Type) -> Result<Type, String> {
    match lhs {
        Type::Never => Ok(rhs.clone()),
        Type::None => Ok(rhs.clone()),
        Type::Any | Type::Json => {
            if matches!(rhs, Type::None) {
                Ok(lhs.clone())
            } else {
                Ok(rhs.clone())
            }
        }
        Type::Optional(inner) => match rhs {
            Type::Never => Ok((**inner).clone()),
            Type::None => Ok(lhs.clone()),
            Type::Any | Type::Json => Ok(rhs.clone()),
            Type::Optional(r_inner) => {
                if is_assignable(r_inner, inner) {
                    Ok(Type::optional((**inner).clone()))
                } else if is_assignable(inner, r_inner) {
                    Ok(Type::optional((**r_inner).clone()))
                } else {
                    Err(format!(
                        "error[type_mismatch]: '??' fallback has type {rhs}, incompatible with {lhs}"
                    ))
                }
            }
            other => {
                if is_assignable(other, inner) {
                    Ok((**inner).clone())
                } else if is_assignable(inner, other) {
                    Ok(other.clone())
                } else {
                    Err(format!(
                        "error[type_mismatch]: '??' fallback has type {other}, incompatible with {lhs}"
                    ))
                }
            }
        },
        other => Err(format!(
            "error[non_optional_coalesce]: '??' requires an optional left-hand operand, found {other}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_normalizes_nested_and_none() {
        let s = Type::String;
        let opt = Type::optional(s.clone());
        assert_eq!(opt, Type::Optional(Box::new(Type::String)));
        assert_eq!(Type::optional(opt.clone()), opt);
        assert_eq!(Type::optional(Type::None), Type::None);
        assert_eq!(Type::optional(Type::Never), Type::None);
        assert_eq!(Type::optional(Type::Any), Type::Any);
    }

    #[test]
    fn assignability_is_non_optional_by_default() {
        let int = Type::Int;
        let opt_int = Type::optional(Type::Int);
        assert!(is_assignable(&Type::None, &Type::None));
        assert!(is_assignable(&Type::None, &opt_int));
        assert!(is_assignable(&Type::None, &Type::Any));
        assert!(is_assignable(&Type::None, &Type::Json));
        assert!(!is_assignable(&Type::None, &int));
        assert!(!is_assignable(&Type::None, &Type::String));

        // Auto-lifting T -> T?, but never T? -> T
        assert!(is_assignable(&int, &opt_int));
        assert!(is_assignable(&int, &Type::optional(Type::Float)));
        assert!(!is_assignable(&opt_int, &int));
    }

    #[test]
    fn coalesce_rules() {
        let opt_str = Type::optional(Type::String);
        let opt_int = Type::optional(Type::Int);
        assert_eq!(coalesce_type(&opt_str, &Type::String), Ok(Type::String));
        assert_eq!(coalesce_type(&opt_str, &opt_str), Ok(opt_str.clone()));
        assert_eq!(coalesce_type(&Type::None, &Type::Int), Ok(Type::Int));
        assert_eq!(coalesce_type(&opt_int, &Type::Float), Ok(Type::Float));
        assert!(
            coalesce_type(&Type::String, &Type::String)
                .unwrap_err()
                .contains("error[non_optional_coalesce]")
        );
        assert!(
            coalesce_type(&opt_int, &Type::String)
                .unwrap_err()
                .contains("error[type_mismatch]")
        );
    }

    #[test]
    fn merge_branches_promotes_none_to_optional() {
        assert_eq!(
            merge_branch_types(&Type::Int, &Type::None),
            Type::optional(Type::Int)
        );
        assert_eq!(
            merge_branch_types(&Type::None, &Type::String),
            Type::optional(Type::String)
        );
    }
}
