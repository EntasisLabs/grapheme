//! Static typing for value expressions (RFC-0007 Part B).
//!
//! Types come from the executable's input type, its params and literals.
//! Anything else (locals, loop items, untyped input, `Any`) is `Unknown` and
//! accepted, so only definite mismatches are reported.

use std::collections::{HashMap, HashSet};
use std::fmt;

use grapheme_artifact::expr::expr_parts;
use serde_json::Value as JsonValue;

use crate::ast::{ScalarKind, TypeRef};
use crate::hir::{HirParam, HirStep};

#[derive(Debug, Clone, PartialEq)]
enum Ty {
    Int,
    Float,
    Str,
    Char,
    Bytes,
    /// String literals or bare symbols: a `String`, or members of an enum.
    Lit(Vec<String>),
    Bool,
    None,
    Optional(Box<Ty>),
    Enum(String),
    Struct(String),
    List(Box<Ty>),
    Map(Box<Ty>, Box<Ty>),
    Set(Box<Ty>),
    Tuple(Vec<Ty>),
    Unknown,
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ty::Int => f.write_str("Int"),
            Ty::Float => f.write_str("Float"),
            Ty::Str | Ty::Lit(_) => f.write_str("String"),
            Ty::Char => f.write_str("Char"),
            Ty::Bytes => f.write_str("Bytes"),
            Ty::Bool => f.write_str("Bool"),
            Ty::None => f.write_str("None"),
            Ty::Optional(inner) => write!(f, "{inner}?"),
            Ty::Enum(name) | Ty::Struct(name) => f.write_str(name),
            Ty::List(inner) => write!(f, "[{inner}]"),
            Ty::Map(k, v) => write!(f, "Map<{k}, {v}>"),
            Ty::Set(elem) => write!(f, "Set<{elem}>"),
            Ty::Tuple(elems) => {
                f.write_str("(")?;
                for (i, elem) in elems.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{elem}")?;
                }
                f.write_str(")")
            }
            Ty::Unknown => f.write_str("Any"),
        }
    }
}

impl Ty {
    fn optional(inner: Ty) -> Ty {
        match inner {
            Ty::Optional(_) | Ty::None | Ty::Unknown => inner,
            other => Ty::Optional(Box::new(other)),
        }
    }

    fn is_numeric(&self) -> bool {
        matches!(self, Ty::Int | Ty::Float)
    }

    fn is_stringy(&self) -> bool {
        matches!(self, Ty::Str | Ty::Lit(_))
    }
}

pub(crate) struct ExprTypeContext<'a> {
    pub input_type: Option<&'a TypeRef>,
    pub output_type: Option<&'a TypeRef>,
    pub params: &'a [HirParam],
    pub struct_field_types: &'a HashMap<String, HashMap<String, TypeRef>>,
    pub enum_members: &'a HashMap<String, HashSet<String>>,
}

impl ExprTypeContext<'_> {
    fn ty_of(&self, type_ref: &TypeRef) -> Ty {
        match type_ref {
            TypeRef::Scalar(kind) => match kind {
                ScalarKind::String => Ty::Str,
                ScalarKind::Int
                | ScalarKind::U8
                | ScalarKind::U16
                | ScalarKind::U32
                | ScalarKind::U64
                | ScalarKind::USize
                | ScalarKind::I8
                | ScalarKind::I16
                | ScalarKind::I32
                | ScalarKind::I64
                | ScalarKind::ISize => Ty::Int,
                ScalarKind::Float | ScalarKind::F32 | ScalarKind::F64 => Ty::Float,
                ScalarKind::Bool => Ty::Bool,
                ScalarKind::Char => Ty::Char,
                ScalarKind::Bytes => Ty::Bytes,
                ScalarKind::None => Ty::None,
                ScalarKind::Any | ScalarKind::Json => Ty::Unknown,
            },
            TypeRef::Named(name) if self.enum_members.contains_key(name) => Ty::Enum(name.clone()),
            TypeRef::Named(name) if self.struct_field_types.contains_key(name) => {
                Ty::Struct(name.clone())
            }
            TypeRef::Named(..) | TypeRef::Generic { .. } | TypeRef::Id(_) => Ty::Unknown,
            TypeRef::List(inner) => Ty::List(Box::new(self.ty_of(inner))),
            TypeRef::Map(k, v) => Ty::Map(Box::new(self.ty_of(k)), Box::new(self.ty_of(v))),
            TypeRef::Set(elem) => Ty::Set(Box::new(self.ty_of(elem))),
            TypeRef::Tuple(elems) => Ty::Tuple(elems.iter().map(|e| self.ty_of(e)).collect()),
            TypeRef::Optional(inner) => Ty::optional(self.ty_of(inner)),
            TypeRef::Ref(inner) => self.ty_of(inner),
        }
    }

    fn field(&self, owner: &Ty, field: &str, last: bool) -> Ty {
        match owner {
            Ty::Struct(name) => self
                .struct_field_types
                .get(name)
                .and_then(|fields| fields.get(field))
                .map(|type_ref| self.ty_of(type_ref))
                .unwrap_or(Ty::Unknown),
            Ty::List(_) | Ty::Map(_, _) | Ty::Set(_) | Ty::Str | Ty::Bytes
                if field == "count" && last =>
            {
                Ty::Int
            }
            _ => Ty::Unknown,
        }
    }

    fn walk(&self, mut ty: Ty, path: &str) -> Ty {
        let segments: Vec<&str> = path.split('.').collect();
        for (index, segment) in segments.iter().enumerate() {
            ty = self.field(&ty, segment, index + 1 == segments.len());
            if ty == Ty::Unknown {
                break;
            }
        }
        ty
    }

    fn variable(&self, reference: &str) -> Ty {
        let (root, path) = match reference.split_once('.') {
            Some((root, path)) => (root, Some(path)),
            None => (reference, None),
        };
        let (root_ty, path) = match (root, path) {
            ("state" | "current", path) => (
                self.input_type
                    .map(|type_ref| self.ty_of(type_ref))
                    .unwrap_or(Ty::Unknown),
                path,
            ),
            ("args", Some(path)) => match path.split_once('.') {
                Some((name, rest)) => (self.param(name), Some(rest)),
                None => (self.param(path), None),
            },
            ("args", None) => (Ty::Unknown, None),
            (name, path) => (self.param(name), path),
        };
        match path {
            Some(path) => self.walk(root_ty, path),
            None => root_ty,
        }
    }

    fn param(&self, name: &str) -> Ty {
        self.params
            .iter()
            .find(|param| param.name == name)
            .map(|param| self.ty_of(&param.type_ref))
            .unwrap_or(Ty::Unknown)
    }

    fn check_member(&self, enum_name: &str, literals: &[String]) -> Result<(), String> {
        let Some(members) = self.enum_members.get(enum_name) else {
            return Ok(());
        };
        match literals
            .iter()
            .find(|literal| !literal.contains('{') && !members.contains(*literal))
        {
            Some(literal) => Err(format!("'{literal}' is not a member of enum '{enum_name}'")),
            None => Ok(()),
        }
    }

    fn infer(&self, value: &JsonValue) -> Result<Ty, String> {
        Ok(match value {
            JsonValue::Null => Ty::None,
            JsonValue::Bool(_) => Ty::Bool,
            JsonValue::Number(n) if n.is_f64() => Ty::Float,
            JsonValue::Number(_) => Ty::Int,
            JsonValue::String(text) => Ty::Lit(vec![text.clone()]),
            JsonValue::Array(_) => Ty::List(Box::new(Ty::Unknown)),
            JsonValue::Object(map) => {
                if let Some((op, args)) = expr_parts(map) {
                    return self.infer_expr(op, args);
                }
                match map.get("$var").and_then(JsonValue::as_str) {
                    Some(reference) if map.len() == 1 => self.variable(reference),
                    _ => Ty::Unknown,
                }
            }
        })
    }

    fn infer_expr(&self, op: &str, args: &[JsonValue]) -> Result<Ty, String> {
        let arg = |index: usize| match args.get(index) {
            Some(value) => self.infer(value),
            None => Ok(Ty::Unknown),
        };
        let expect_bool = |ty: &Ty| match ty {
            Ty::Bool | Ty::Unknown => Ok(()),
            other => Err(format!("'{op}' expects Bool, found {other}")),
        };
        match op {
            "if" => {
                let cond = arg(0)?;
                if !matches!(cond, Ty::Bool | Ty::Unknown) {
                    return Err(format!("'if' condition must be Bool, found {cond}"));
                }
                self.unify_branches(arg(1)?, arg(2)?)
            }
            "??" => {
                let (left, right) = (arg(0)?, arg(1)?);
                self.coalesce(left, right)
            }
            "&&" | "||" => {
                expect_bool(&arg(0)?)?;
                expect_bool(&arg(1)?)?;
                Ok(Ty::Bool)
            }
            "!" => {
                expect_bool(&arg(0)?)?;
                Ok(Ty::Bool)
            }
            "neg" => match arg(0)? {
                ty @ (Ty::Int | Ty::Float | Ty::Unknown) => Ok(ty),
                other => Err(format!("cannot apply '-' to {other}")),
            },
            "==" | "!=" => {
                self.comparable(&arg(0)?, &arg(1)?, op)?;
                Ok(Ty::Bool)
            }
            "<" | "<=" | ">" | ">=" => {
                let (left, right) = (arg(0)?, arg(1)?);
                let ordered = left == Ty::Unknown
                    || right == Ty::Unknown
                    || (left.is_numeric() && right.is_numeric())
                    || (left.is_stringy() && right.is_stringy())
                    || (left == Ty::Char && right == Ty::Char);
                if ordered {
                    Ok(Ty::Bool)
                } else {
                    Err(format!("cannot apply '{op}' to {left} and {right}"))
                }
            }
            "+" | "-" | "*" | "/" | "%" => {
                let (left, right) = (arg(0)?, arg(1)?);
                match (&left, &right) {
                    (Ty::Unknown, _) | (_, Ty::Unknown) => Ok(Ty::Unknown),
                    (Ty::Int, Ty::Int) => Ok(Ty::Int),
                    (a, b) if a.is_numeric() && b.is_numeric() => Ok(Ty::Float),
                    (a, b) if op == "+" && a.is_stringy() && b.is_stringy() => Ok(Ty::Str),
                    _ => Err(format!("cannot apply '{op}' to {left} and {right}")),
                }
            }
            "char.lit" => Ok(Ty::Char),
            "char.to_int" => {
                let _ = arg(0)?;
                Ok(Ty::Int)
            }
            "char.from_int" => {
                let _ = arg(0)?;
                Ok(Ty::optional(Ty::Char))
            }
            "char.is_ascii_digit"
            | "char.is_ascii_alpha"
            | "char.is_ascii_alnum"
            | "char.is_whitespace" => {
                let _ = arg(0)?;
                Ok(Ty::Bool)
            }
            "char.to_string" => {
                let _ = arg(0)?;
                Ok(Ty::Str)
            }
            "bytes.empty" | "bytes.from_utf8" | "bytes.slice" | "bytes.concat" => {
                for a in args {
                    self.infer(a)?;
                }
                Ok(Ty::Bytes)
            }
            "bytes.to_utf8" => {
                let _ = arg(0)?;
                Ok(Ty::optional(Ty::Str))
            }
            "bytes.from_list" => {
                let _ = arg(0)?;
                Ok(Ty::optional(Ty::Bytes))
            }
            "bytes.len" => {
                let _ = arg(0)?;
                Ok(Ty::Int)
            }
            "bytes.is_empty" => {
                let _ = arg(0)?;
                Ok(Ty::Bool)
            }
            "bytes.get" => {
                let _ = arg(0)?;
                let _ = arg(1)?;
                Ok(Ty::optional(Ty::Int))
            }
            "str.len_bytes" => {
                let _ = arg(0)?;
                Ok(Ty::Int)
            }
            "str.byte_at" | "str.next_char_offset" => {
                let _ = arg(0)?;
                let _ = arg(1)?;
                Ok(Ty::optional(Ty::Int))
            }
            "str.char_at_byte" => {
                let _ = arg(0)?;
                let _ = arg(1)?;
                Ok(Ty::optional(Ty::Char))
            }
            "str.slice_bytes" => {
                let _ = arg(0)?;
                let _ = arg(1)?;
                let _ = arg(2)?;
                Ok(Ty::optional(Ty::Str))
            }
            "str.starts_with_at" => {
                let _ = arg(0)?;
                let _ = arg(1)?;
                let _ = arg(2)?;
                Ok(Ty::Bool)
            }
            "map.from" => {
                let mut key_ty = Ty::Unknown;
                let mut val_ty = Ty::Unknown;
                for pair in args.chunks(2) {
                    if let [k, v] = pair {
                        let kt = self.infer(k)?;
                        let vt = self.infer(v)?;
                        key_ty = if key_ty == Ty::Unknown {
                            kt
                        } else {
                            self.unify_branches(key_ty, kt)?
                        };
                        val_ty = if val_ty == Ty::Unknown {
                            vt
                        } else {
                            self.unify_branches(val_ty, vt)?
                        };
                    }
                }
                Ok(Ty::Map(Box::new(key_ty), Box::new(val_ty)))
            }
            "set.from" => {
                let mut elem_ty = Ty::Unknown;
                for item in args {
                    let it = self.infer(item)?;
                    elem_ty = if elem_ty == Ty::Unknown {
                        it
                    } else {
                        self.unify_branches(elem_ty, it)?
                    };
                }
                Ok(Ty::Set(Box::new(elem_ty)))
            }
            "tuple.from" => {
                let mut elem_tys = Vec::with_capacity(args.len());
                for item in args {
                    elem_tys.push(self.infer(item)?);
                }
                Ok(Ty::Tuple(elem_tys))
            }
            "tuple.get" => {
                let tup = arg(0)?;
                let idx = args.get(1).and_then(JsonValue::as_u64).map(|v| v as usize);
                match (&tup, idx) {
                    (Ty::Optional(_), _) => Err(format!(
                        "error[optional_access]: cannot index optional type {tup}; narrow with 'is None' or coalesce with '??' first"
                    )),
                    (Ty::Tuple(elems), Some(i)) => {
                        if let Some(elem) = elems.get(i) {
                            Ok(elem.clone())
                        } else {
                            Err(format!(
                                "error[tuple_index_out_of_bounds]: tuple index '.{i}' out of bounds for {tup} (length {})",
                                elems.len()
                            ))
                        }
                    }
                    (Ty::Unknown, _) => Ok(Ty::Unknown),
                    (other, _) => Err(format!(
                        "error[type_mismatch]: tuple index requires a tuple, found {other}"
                    )),
                }
            }
            "variant.unit" | "variant.tuple" | "variant.record" => {
                for a in args.iter().skip(2) {
                    self.infer(a)?;
                }
                if let Some(enum_name) = args.first().and_then(JsonValue::as_str) {
                    Ok(Ty::Enum(enum_name.to_string()))
                } else {
                    Ok(Ty::Unknown)
                }
            }
            "method" => {
                let recv = arg(0)?;
                let method = args.get(1).and_then(JsonValue::as_str).unwrap_or("");
                let method_args = if args.len() > 2 { &args[2..] } else { &[] };
                for a in method_args {
                    self.infer(a)?;
                }
                match (&recv, method) {
                    (Ty::Map(_, v), "get") => Ok(Ty::optional((**v).clone())),
                    (Ty::Map(_, _), "has" | "is_empty") => Ok(Ty::Bool),
                    (Ty::Map(k, v), "set" | "remove") => Ok(Ty::Map(k.clone(), v.clone())),
                    (Ty::Map(k, _), "keys") => Ok(Ty::List(k.clone())),
                    (Ty::Map(_, v), "values") => Ok(Ty::List(v.clone())),
                    (Ty::Map(_, _), "len") => Ok(Ty::Int),
                    (Ty::Set(_), "has" | "is_empty") => Ok(Ty::Bool),
                    (Ty::Set(e), "insert" | "remove" | "union" | "intersect" | "diff") => {
                        Ok(Ty::Set(e.clone()))
                    }
                    (Ty::Set(_), "len") => Ok(Ty::Int),
                    (Ty::Set(e), "to_list") => Ok(Ty::List(e.clone())),
                    (Ty::List(e), "get" | "first" | "last") => Ok(Ty::optional((**e).clone())),
                    (Ty::List(e), "push" | "set") => Ok(Ty::List(e.clone())),
                    (Ty::List(_), "len") => Ok(Ty::Int),
                    (Ty::List(_), "is_empty") => Ok(Ty::Bool),
                    (Ty::Char, "to_int") => Ok(Ty::Int),
                    (
                        Ty::Char,
                        "is_ascii_digit" | "is_ascii_alpha" | "is_ascii_alnum" | "is_whitespace",
                    ) => Ok(Ty::Bool),
                    (Ty::Char, "to_string") => Ok(Ty::Str),
                    (Ty::Bytes, "len") => Ok(Ty::Int),
                    (Ty::Bytes, "is_empty") => Ok(Ty::Bool),
                    (Ty::Bytes, "get") => Ok(Ty::optional(Ty::Int)),
                    (Ty::Bytes, "slice" | "concat") => Ok(Ty::Bytes),
                    (Ty::Bytes, "to_utf8") => Ok(Ty::optional(Ty::Str)),
                    (t, "len_bytes") if t.is_stringy() => Ok(Ty::Int),
                    (t, "byte_at" | "next_char_offset") if t.is_stringy() => {
                        Ok(Ty::optional(Ty::Int))
                    }
                    (t, "char_at_byte") if t.is_stringy() => Ok(Ty::optional(Ty::Char)),
                    (t, "slice_bytes") if t.is_stringy() => Ok(Ty::optional(Ty::Str)),
                    (t, "slice_chars") if t.is_stringy() => Ok(Ty::Str),
                    (t, "starts_with_at") if t.is_stringy() => Ok(Ty::Bool),
                    _ => Ok(Ty::Unknown),
                }
            }
            _ => Ok(Ty::Unknown),
        }
    }

    fn coalesce(&self, left: Ty, right: Ty) -> Result<Ty, String> {
        match left {
            Ty::None => Ok(right),
            Ty::Unknown => {
                if matches!(right, Ty::None) {
                    Ok(Ty::Unknown)
                } else {
                    Ok(right)
                }
            }
            Ty::Optional(inner) => match right {
                Ty::None => Ok(Ty::Optional(inner)),
                Ty::Unknown => Ok(Ty::Unknown),
                Ty::Optional(r_inner) => Ok(Ty::optional(self.unify_branches(*inner, *r_inner)?)),
                other => self.unify_branches(*inner, other),
            },
            other => Err(format!(
                "error[non_optional_coalesce]: '??' requires an optional left-hand operand, found {other}"
            )),
        }
    }

    fn comparable(&self, left: &Ty, right: &Ty, op: &str) -> Result<(), String> {
        match (left, right) {
            (Ty::Unknown, _) | (_, Ty::Unknown) => Ok(()),
            (Ty::None, Ty::None) | (Ty::Optional(_), Ty::None) | (Ty::None, Ty::Optional(_)) => {
                Ok(())
            }
            (Ty::Optional(a), Ty::Optional(b)) => self.comparable(a, b, op),
            (Ty::Optional(a), b) | (b, Ty::Optional(a)) => self.comparable(a, b, op),
            (Ty::Enum(name), Ty::Lit(literal)) | (Ty::Lit(literal), Ty::Enum(name)) => {
                self.check_member(name, literal)
            }
            (a, b) if a.is_numeric() && b.is_numeric() => Ok(()),
            (a, b) if a.is_stringy() && b.is_stringy() => Ok(()),
            (Ty::List(_), Ty::List(_))
            | (Ty::Map(_, _), Ty::Map(_, _))
            | (Ty::Set(_), Ty::Set(_)) => Ok(()),
            (Ty::Tuple(a), Ty::Tuple(b)) if a.len() == b.len() => {
                for (ai, bi) in a.iter().zip(b.iter()) {
                    self.comparable(ai, bi, op)?;
                }
                Ok(())
            }
            (a, b) if a == b => Ok(()),
            _ => Err(format!("cannot apply '{op}' to {left} and {right}")),
        }
    }

    fn unify_branches(&self, then: Ty, otherwise: Ty) -> Result<Ty, String> {
        Ok(match (then, otherwise) {
            (Ty::Unknown, other) | (other, Ty::Unknown) => other,
            (Ty::None, other) | (other, Ty::None) => Ty::optional(other),
            (Ty::Optional(a), Ty::Optional(b)) => Ty::optional(self.unify_branches(*a, *b)?),
            (Ty::Optional(a), b) | (b, Ty::Optional(a)) => {
                Ty::optional(self.unify_branches(*a, b)?)
            }
            (Ty::Lit(mut a), Ty::Lit(b)) => {
                a.extend(b);
                Ty::Lit(a)
            }
            (Ty::Lit(_), Ty::Str) | (Ty::Str, Ty::Lit(_)) => Ty::Str,
            (Ty::Enum(name), Ty::Lit(literal)) | (Ty::Lit(literal), Ty::Enum(name)) => {
                self.check_member(&name, &literal)?;
                Ty::Enum(name)
            }
            (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => Ty::Float,
            (Ty::List(_), Ty::List(_)) => Ty::List(Box::new(Ty::Unknown)),
            (Ty::Map(ak, av), Ty::Map(bk, bv)) => Ty::Map(
                Box::new(self.unify_branches(*ak, *bk)?),
                Box::new(self.unify_branches(*av, *bv)?),
            ),
            (Ty::Set(a), Ty::Set(b)) => Ty::Set(Box::new(self.unify_branches(*a, *b)?)),
            (Ty::Tuple(a), Ty::Tuple(b)) if a.len() == b.len() => {
                let mut elems = Vec::with_capacity(a.len());
                for (ai, bi) in a.into_iter().zip(b) {
                    elems.push(self.unify_branches(ai, bi)?);
                }
                Ty::Tuple(elems)
            }
            (a, b) if a == b => a,
            (a, b) => {
                return Err(format!(
                    "'if' branches must have the same type, found {a} and {b}"
                ));
            }
        })
    }

    fn assignable(&self, target: &Ty, value: &Ty) -> Result<bool, String> {
        Ok(match (target, value) {
            (Ty::Unknown, _) | (_, Ty::Unknown) => true,
            (Ty::None, Ty::None) => true,
            (Ty::Optional(_), Ty::None) => true,
            (_, Ty::None) => false,
            (Ty::Optional(t), Ty::Optional(v)) => self.assignable(t, v)?,
            (Ty::Optional(t), v) => self.assignable(t, v)?,
            (_, Ty::Optional(_)) => false,
            (Ty::Float, Ty::Int) => true,
            (Ty::Str, Ty::Lit(_)) => true,
            (Ty::Enum(name), Ty::Lit(literal)) => {
                self.check_member(name, literal)?;
                true
            }
            (Ty::List(_), Ty::List(_)) => true,
            (Ty::Map(tk, tv), Ty::Map(vk, vv)) => {
                self.assignable(tk, vk)? && self.assignable(tv, vv)?
            }
            (Ty::Set(te), Ty::Set(ve)) => self.assignable(te, ve)?,
            (Ty::Tuple(te), Ty::Tuple(ve)) => {
                if te.len() != ve.len() {
                    return Ok(false);
                }
                for (t, v) in te.iter().zip(ve.iter()) {
                    if !self.assignable(t, v)? {
                        return Ok(false);
                    }
                }
                true
            }
            (a, b) => a == b,
        })
    }

    fn check_assignable(&self, field: &str, target: &Ty, value: &Ty) -> Result<(), String> {
        match self.assignable(target, value) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "field '{field}' has type {target} but its expression has type {value}"
            )),
            Err(message) => Err(format!("field '{field}': {message}")),
        }
    }

    /// An expression body's value must fit the declared `-> T`.
    fn check_body_result(&self, value: &JsonValue) -> Result<(), String> {
        let ty = self.infer(value)?;
        let Some(output) = self.output_type else {
            return Ok(());
        };
        let target = self.ty_of(output);
        match self.assignable(&target, &ty) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "expression body has type {ty} but the declared output type is {target}"
            )),
            Err(message) => Err(format!("expression body: {message}")),
        }
    }

    fn patch_target(&self) -> Ty {
        let struct_ty = |type_ref: Option<&TypeRef>| match type_ref.map(|t| self.ty_of(t)) {
            Some(ty @ Ty::Struct(_)) => Some(ty),
            _ => None,
        };
        struct_ty(self.output_type)
            .or_else(|| struct_ty(self.input_type))
            .unwrap_or(Ty::Unknown)
    }

    /// Type errors in the value expressions of one step.
    pub(crate) fn check_step(&self, step: &HirStep) -> Vec<String> {
        let mut errors = Vec::new();
        if step.module.as_deref() == Some("core") && step.op == "value" {
            if let Some(Err(message)) = step.args.get("value").map(|v| self.check_body_result(v)) {
                errors.push(message);
            }
            return errors;
        }
        let patch = match (step.module.as_deref(), step.op.as_str()) {
            (Some("core"), "set_fields") => step.args.get("fields"),
            (Some("core"), "merge") => step.args.get("right"),
            _ => None,
        }
        .and_then(JsonValue::as_object);

        if let Some(patch) = patch {
            let target = self.patch_target();
            for (field, value) in patch {
                if !is_expr(value) {
                    self.collect(value, &mut errors);
                    continue;
                }
                match self.infer(value) {
                    Ok(ty) => {
                        let field_ty = self.field(&target, field, false);
                        if let Err(message) = self.check_assignable(field, &field_ty, &ty) {
                            errors.push(message);
                        }
                    }
                    Err(message) => errors.push(message),
                }
            }
            for (key, value) in step.args.as_object().into_iter().flatten() {
                if key != "fields" && key != "right" {
                    self.collect(value, &mut errors);
                }
            }
            return errors;
        }

        self.collect(&step.args, &mut errors);
        errors
    }

    fn collect(&self, value: &JsonValue, errors: &mut Vec<String>) {
        match value {
            _ if is_expr(value) => {
                if let Err(message) = self.infer(value) {
                    errors.push(message);
                }
            }
            JsonValue::Object(map) => map.values().for_each(|v| self.collect(v, errors)),
            JsonValue::Array(items) => items.iter().for_each(|v| self.collect(v, errors)),
            _ => {}
        }
    }
}

fn is_expr(value: &JsonValue) -> bool {
    value.as_object().and_then(expr_parts).is_some()
}
