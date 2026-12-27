use std::path::{Path, PathBuf};

use grapheme_compiler::{
    ast::{
        self, BinaryOp, Cond, ContractMethodDef, Definition, EnumVariantKind, ExecutableSignature,
        ForBinding, ForIterable, ImportKind, MatchArm, MatchPattern, OpKind, ProofClause, SExpr,
        ScalarKind, Stmt, TestExpr, TestStmt, TypeBound, TypeRef, UnaryOp, Value, ValueExpr,
        ValueVariantPayload, VariableDef,
    },
    mir_verify, parser,
};
use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::{Map, Value as Json, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

// ── Raw Lexeme Unescaping (Stage 1 Lexer stores raw source quotes/escapes) ───

fn unescape_gr_string(raw: &str) -> String {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    unescape_gr_body(inner)
}

fn unescape_gr_char(raw: &str) -> String {
    let inner = raw
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(raw);
    unescape_gr_body(inner)
}

fn unescape_gr_body(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('0') => out.push('\0'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('\'') => out.push('\''),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ── Stage 0 Rust AST -> Canonical JSON Tree ──────────────────────────────────

fn canonical_rust_scalar(k: ScalarKind) -> &'static str {
    k.as_str()
}

fn canonical_rust_type(ty: &TypeRef) -> Json {
    match ty {
        TypeRef::Named(name) => json!({ "kind": "Named", "name": name }),
        TypeRef::Scalar(k) => json!({ "kind": "Named", "name": canonical_rust_scalar(*k) }),
        TypeRef::Generic { name, args } => json!({
            "kind": "Generic",
            "name": name,
            "args": args.iter().map(canonical_rust_type).collect::<Vec<_>>(),
        }),
        TypeRef::List(inner) => json!({ "kind": "List", "elem": canonical_rust_type(inner) }),
        TypeRef::Map(k, v) => json!({
            "kind": "Map",
            "key": canonical_rust_type(k),
            "val": canonical_rust_type(v),
        }),
        TypeRef::Set(inner) => json!({ "kind": "Set", "elem": canonical_rust_type(inner) }),
        TypeRef::Id(entity) => json!({ "kind": "Id", "entity": canonical_rust_type(entity) }),
        TypeRef::Tuple(elems) => json!({
            "kind": "Tuple",
            "elems": elems.iter().map(canonical_rust_type).collect::<Vec<_>>(),
        }),
        TypeRef::Optional(inner) => {
            json!({ "kind": "Optional", "inner": canonical_rust_type(inner) })
        }
        TypeRef::Ref(inner) => json!({ "kind": "Ref", "inner": canonical_rust_type(inner) }),
    }
}

fn canonical_rust_field_type(f: &ast::StructFieldDef) -> Json {
    if f.optional && !matches!(f.type_ref, TypeRef::Optional(_)) {
        json!({ "kind": "Optional", "inner": canonical_rust_type(&f.type_ref) })
    } else {
        canonical_rust_type(&f.type_ref)
    }
}

fn canonical_rust_type_params(params: &[ast::TypeParam]) -> Vec<Json> {
    params
        .iter()
        .map(|tp| {
            json!({
                "name": tp.name,
                "bounds": tp.bounds.iter().map(TypeBound::as_str).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn canonical_rust_sign_attrs(attrs: &[ast::SignAttr]) -> Vec<Json> {
    attrs
        .iter()
        .map(|a| {
            let args: Vec<String> = a
                .config
                .iter()
                .map(|(k, v)| format!("{k}:{}", canonical_rust_attr_val(v)))
                .collect();
            json!({ "name": a.contract, "args": args })
        })
        .collect()
}

fn canonical_rust_attr_val(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Symbol(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

fn canonical_rust_path_expr(path: &str) -> Json {
    let mut parts = path.split('.');
    let first = parts.next().unwrap_or("");
    let mut expr = json!({ "kind": "Ident", "name": first });
    for field in parts {
        expr = json!({ "kind": "Field", "base": expr, "field": field });
    }
    expr
}

fn canonical_rust_unary_op(op: UnaryOp) -> &'static str {
    match op {
        UnaryOp::Not => "!",
        UnaryOp::Neg => "-",
        UnaryOp::BitNot => "~",
    }
}

fn canonical_rust_binary_op(op: BinaryOp) -> &'static str {
    op.as_str()
}

fn canonical_rust_value_as_expr(val: &Value) -> Json {
    match val {
        Value::Int(i) => json!({ "kind": "Int", "value": i }),
        Value::UInt(u) => json!({ "kind": "Int", "value": u }),
        Value::SizedInt { bits, kind } => json!({
            "kind": "Int",
            "value": if kind.is_unsigned_int() {
                Json::from(kind.normalize_bits(*bits))
            } else {
                Json::from(kind.normalize_bits(*bits) as i64)
            },
            "suffix": kind.as_str(),
        }),
        Value::Float(f) => json!({ "kind": "Float", "value": f }),
        Value::SizedFloat { value, kind } => json!({
            "kind": "Float",
            "value": value,
            "suffix": kind.as_str(),
        }),
        Value::Bool(b) => json!({ "kind": "Bool", "value": b }),
        Value::None => json!({ "kind": "None" }),
        Value::String(s) => json!({ "kind": "String", "value": s }),
        Value::Char(c) => json!({ "kind": "Char", "value": c.to_string() }),
        Value::Variable(v) => json!({ "kind": "DollarVar", "name": v }),
        Value::Symbol(s) => {
            if let Some((e, v)) = s.split_once("::") {
                json!({ "kind": "VariantUnit", "enum_name": e, "variant": v })
            } else {
                json!({ "kind": "Ident", "name": s })
            }
        }
        Value::Path(p) => canonical_rust_path_expr(p),
        Value::List(items) => json!({
            "kind": "List",
            "items": items.iter().map(canonical_rust_value_as_expr).collect::<Vec<_>>(),
        }),
        Value::Tuple(items) => json!({
            "kind": "Tuple",
            "items": items.iter().map(canonical_rust_value_as_expr).collect::<Vec<_>>(),
        }),
        Value::Variant {
            enum_name,
            variant,
            payload,
        } => match payload {
            ValueVariantPayload::Unit => json!({
                "kind": "VariantUnit",
                "enum_name": enum_name,
                "variant": variant,
            }),
            ValueVariantPayload::Tuple(args) => json!({
                "kind": "VariantTuple",
                "enum_name": enum_name,
                "type_args": [],
                "variant": variant,
                "args": args.iter().map(canonical_rust_value_as_expr).collect::<Vec<_>>(),
            }),
            ValueVariantPayload::Record(fields) => json!({
                "kind": "StructLit",
                "name": format!("{enum_name}::{variant}"),
                "type_args": [],
                "fields": fields
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": canonical_rust_value_as_expr(v) }))
                    .collect::<Vec<_>>(),
            }),
        },
        Value::Map { entries, .. } => json!({
            "kind": "Map",
            "entries": entries
                .iter()
                .map(|(k, v)| json!({
                    "key": canonical_rust_value_as_expr(k),
                    "value": canonical_rust_value_as_expr(v),
                }))
                .collect::<Vec<_>>(),
        }),
        Value::Set { items, .. } => json!({
            "kind": "Set",
            "items": items.iter().map(canonical_rust_value_as_expr).collect::<Vec<_>>(),
        }),
        Value::Object(fields) => json!({
            "kind": "Object",
            "fields": fields
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": canonical_rust_value_as_expr(v) }))
                .collect::<Vec<_>>(),
        }),
        Value::Expr(ve) => match ve.as_ref() {
            ValueExpr::Unary(op, inner) => json!({
                "kind": "Unary",
                "op": canonical_rust_unary_op(*op),
                "expr": canonical_rust_value_as_expr(inner),
            }),
            ValueExpr::Binary(op, l, r) => json!({
                "kind": "Binary",
                "op": canonical_rust_binary_op(*op),
                "left": canonical_rust_value_as_expr(l),
                "right": canonical_rust_value_as_expr(r),
            }),
            ValueExpr::Cast { expr, target_ty } => json!({
                "kind": "Cast",
                "expr": canonical_rust_value_as_expr(expr),
                "ty": canonical_rust_type(target_ty),
            }),
            ValueExpr::If(c, t, e) => json!({
                "kind": "IfExpr",
                "cond": canonical_rust_value_as_expr(c),
                "then_expr": canonical_rust_value_as_expr(t),
                "else_expr": canonical_rust_value_as_expr(e),
            }),
            ValueExpr::MethodCall {
                receiver,
                method,
                args,
            } => json!({
                "kind": "MethodCall",
                "receiver": canonical_rust_value_as_expr(receiver),
                "method": method,
                "args": args
                    .iter()
                    .map(|a| json!({ "name": Json::Null, "value": canonical_rust_value_as_expr(a) }))
                    .collect::<Vec<_>>(),
            }),
            ValueExpr::TupleIndex { tuple, index } => json!({
                "kind": "TupleIndex",
                "base": canonical_rust_value_as_expr(tuple),
                "index": index,
            }),
        },
        Value::Length(l) => json!({ "kind": "Length", "debug": format!("{l:?}") }),
    }
}

fn canonical_rust_sexpr(expr: &SExpr) -> Json {
    match expr {
        SExpr::Value(v) => canonical_rust_value_as_expr(v),
        SExpr::Name(n) => {
            if let Some((e, v)) = n.split_once("::") {
                json!({ "kind": "VariantUnit", "enum_name": e, "variant": v })
            } else {
                json!({ "kind": "Ident", "name": n })
            }
        }
        SExpr::Field { base, field } => json!({
            "kind": "Field",
            "base": canonical_rust_sexpr(base),
            "field": field,
        }),
        SExpr::Call {
            module,
            name,
            type_args,
            args,
        } => {
            let canon_args: Vec<Json> = args
                .iter()
                .map(|(k, v)| {
                    let arg_name = if k.is_empty() {
                        Json::Null
                    } else {
                        Json::String(k.clone())
                    };
                    json!({ "name": arg_name, "value": canonical_rust_sexpr(v) })
                })
                .collect();
            if let Some(m) = module
                && type_args.is_empty()
            {
                json!({
                    "kind": "MethodCall",
                    "receiver": { "kind": "Ident", "name": m },
                    "method": name,
                    "args": canon_args,
                })
            } else {
                let callee = match module {
                    Some(m) => format!("{m}.{name}"),
                    None => name.clone(),
                };
                json!({
                    "kind": "Call",
                    "callee": callee,
                    "type_args": type_args.iter().map(canonical_rust_type).collect::<Vec<_>>(),
                    "args": canon_args,
                })
            }
        }
        SExpr::Struct {
            name,
            type_args,
            fields,
        } => json!({
            "kind": "StructLit",
            "name": name,
            "type_args": type_args.iter().map(canonical_rust_type).collect::<Vec<_>>(),
            "fields": fields
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": canonical_rust_sexpr(v) }))
                .collect::<Vec<_>>(),
        }),
        SExpr::Match { scrutinee, arms } => json!({
            "kind": "MatchExpr",
            "scrutinee": canonical_rust_sexpr(scrutinee),
            "arms": arms.iter().map(canonical_rust_match_arm).collect::<Vec<_>>(),
        }),
        SExpr::If {
            cond,
            then_expr,
            else_expr,
        } => json!({
            "kind": "IfExpr",
            "cond": canonical_rust_sexpr(cond),
            "then_expr": canonical_rust_sexpr(then_expr),
            "else_expr": canonical_rust_sexpr(else_expr),
        }),
        SExpr::Question(inner) => json!({
            "kind": "Question",
            "expr": canonical_rust_sexpr(inner),
        }),
        SExpr::Unary(op, inner) => {
            if matches!(op, UnaryOp::Neg)
                && let SExpr::Value(Value::Int(n)) = inner.as_ref()
            {
                return json!({ "kind": "Int", "value": -n });
            }
            json!({
                "kind": "Unary",
                "op": canonical_rust_unary_op(*op),
                "expr": canonical_rust_sexpr(inner),
            })
        }
        SExpr::Binary(op, left, right) => json!({
            "kind": "Binary",
            "op": canonical_rust_binary_op(*op),
            "left": canonical_rust_sexpr(left),
            "right": canonical_rust_sexpr(right),
        }),
        SExpr::Cast { expr, target_ty } => json!({
            "kind": "Cast",
            "expr": canonical_rust_sexpr(expr),
            "ty": canonical_rust_type(target_ty),
        }),
        SExpr::List(items) => json!({
            "kind": "List",
            "items": items.iter().map(canonical_rust_sexpr).collect::<Vec<_>>(),
        }),
        SExpr::Tuple(items) => json!({
            "kind": "Tuple",
            "items": items.iter().map(canonical_rust_sexpr).collect::<Vec<_>>(),
        }),
        SExpr::TupleIndex { tuple, index } => json!({
            "kind": "TupleIndex",
            "base": canonical_rust_sexpr(tuple),
            "index": index,
        }),
        SExpr::VariantUnit {
            enum_name, variant, ..
        } => json!({
            "kind": "VariantUnit",
            "enum_name": enum_name,
            "variant": variant,
        }),
        SExpr::VariantTuple {
            enum_name,
            type_args,
            variant,
            args,
        } => json!({
            "kind": "VariantTuple",
            "enum_name": enum_name,
            "type_args": type_args.iter().map(canonical_rust_type).collect::<Vec<_>>(),
            "variant": variant,
            "args": args.iter().map(canonical_rust_sexpr).collect::<Vec<_>>(),
        }),
        SExpr::Map { entries, .. } => json!({
            "kind": "Map",
            "entries": entries
                .iter()
                .map(|(k, v)| json!({
                    "key": canonical_rust_sexpr(k),
                    "value": canonical_rust_sexpr(v),
                }))
                .collect::<Vec<_>>(),
        }),
        SExpr::Set { items, .. } => json!({
            "kind": "Set",
            "items": items.iter().map(canonical_rust_sexpr).collect::<Vec<_>>(),
        }),
        SExpr::MethodCall {
            receiver,
            method,
            args,
        } => json!({
            "kind": "MethodCall",
            "receiver": canonical_rust_sexpr(receiver),
            "method": method,
            "args": args
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": canonical_rust_sexpr(v) }))
                .collect::<Vec<_>>(),
        }),
        SExpr::Object(fields) => json!({
            "kind": "Object",
            "fields": fields
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": canonical_rust_sexpr(v) }))
                .collect::<Vec<_>>(),
        }),
        SExpr::Move(inner) => json!({ "kind": "Move", "expr": canonical_rust_sexpr(inner) }),
        SExpr::Ref(inner) => json!({ "kind": "Ref", "expr": canonical_rust_sexpr(inner) }),
        SExpr::MutArg(inner) => json!({ "kind": "MutArg", "expr": canonical_rust_sexpr(inner) }),
        SExpr::Pipe { left, right } => json!({
            "kind": "Pipe",
            "left": canonical_rust_sexpr(left),
            "right": canonical_rust_sexpr(right),
        }),
    }
}

fn canonical_rust_pattern(pat: &MatchPattern) -> Json {
    match pat {
        MatchPattern::Wildcard => json!({ "kind": "Wildcard" }),
        MatchPattern::None => json!({ "kind": "None" }),
        MatchPattern::Type { name, binding } => json!({
            "kind": "TypeBind",
            "ty_name": name,
            "binding": binding,
        }),
        MatchPattern::VariantUnit { enum_name, variant } => json!({
            "kind": "VariantUnit",
            "enum_name": enum_name,
            "variant": variant,
        }),
        MatchPattern::VariantTuple {
            enum_name,
            variant,
            bindings,
        } => json!({
            "kind": "VariantTuple",
            "enum_name": enum_name,
            "variant": variant,
            "bindings": bindings,
        }),
        MatchPattern::VariantRecord {
            enum_name,
            variant,
            fields,
        } => json!({
            "kind": "VariantRecord",
            "enum_name": enum_name,
            "variant": variant,
            "fields": fields
                .iter()
                .map(|(f, b)| json!({ "field": f, "binding": b }))
                .collect::<Vec<_>>(),
        }),
        MatchPattern::Literal(v) => match v {
            Value::Char(c) => json!({ "kind": "LitChar", "value": c.to_string() }),
            Value::String(s) => json!({ "kind": "LitString", "value": s }),
            Value::Int(i) => json!({ "kind": "LitInt", "value": i }),
            Value::Bool(b) => json!({ "kind": "LitBool", "value": b }),
            other => panic!("unexpected literal match pattern in Stage 0 AST: {other:?}"),
        },
        MatchPattern::Or(pats) => json!({
            "kind": "Or",
            "patterns": pats.iter().map(canonical_rust_pattern).collect::<Vec<_>>(),
        }),
    }
}

fn canonical_rust_match_arm(arm: &MatchArm) -> Json {
    let body = if let Some(block) = &arm.block {
        json!({ "Block": block.iter().map(canonical_rust_stmt).collect::<Vec<_>>() })
    } else if let Some(expr) = &arm.expr {
        json!({ "Expr": canonical_rust_sexpr(expr) })
    } else {
        json!({ "Block": [] })
    };
    json!({
        "pattern": canonical_rust_pattern(&arm.pattern),
        "body": body,
    })
}

fn canonical_rust_cond(cond: &Cond) -> Json {
    match cond {
        Cond::Expr(e) => json!({ "kind": "BoolCond", "expr": canonical_rust_sexpr(e) }),
        Cond::IsNone { expr } => json!({ "kind": "IsNone", "expr": canonical_rust_sexpr(expr) }),
        Cond::Is {
            expr,
            ty_name,
            binding,
        } => json!({
            "kind": "IsType",
            "expr": canonical_rust_sexpr(expr),
            "ty_name": ty_name,
            "binding": binding,
        }),
    }
}

fn canonical_rust_stmt(stmt: &Stmt) -> Json {
    match stmt {
        Stmt::Let {
            name,
            ty,
            expr,
            mutable,
            ..
        } => json!({
            "kind": "Let",
            "name": name,
            "is_mut": mutable,
            "ty": ty.as_ref().map(canonical_rust_type),
            "value": canonical_rust_sexpr(expr),
        }),
        Stmt::LetTuple {
            names, ty, expr, ..
        } => json!({
            "kind": "LetTuple",
            "names": names,
            "ty": ty.as_ref().map(canonical_rust_type),
            "value": canonical_rust_sexpr(expr),
        }),
        Stmt::Assign {
            target,
            fields,
            expr,
            ..
        } => json!({
            "kind": "Assign",
            "target": target,
            "fields": fields,
            "value": canonical_rust_sexpr(expr),
        }),
        Stmt::While {
            cond, max, body, ..
        } => json!({
            "kind": "While",
            "cond": canonical_rust_sexpr(cond),
            "max": max.as_ref().map(canonical_rust_sexpr),
            "body": body.iter().map(canonical_rust_stmt).collect::<Vec<_>>(),
        }),
        Stmt::Loop { max, body, .. } => json!({
            "kind": "Loop",
            "max": max.as_ref().map(canonical_rust_sexpr),
            "body": body.iter().map(canonical_rust_stmt).collect::<Vec<_>>(),
        }),
        Stmt::For {
            binding,
            iterable,
            body,
            ..
        } => {
            let canon_binding = match binding {
                ForBinding::Single(n) => json!({ "kind": "Single", "name": n }),
                ForBinding::Ref(n) => json!({ "kind": "Ref", "name": n }),
                ForBinding::Indexed { item, index } => {
                    json!({ "kind": "Indexed", "item": item, "index": index })
                }
                ForBinding::Tuple(names) => json!({ "kind": "Tuple", "names": names }),
            };
            let canon_iter = match iterable {
                ForIterable::Collection(e) => {
                    json!({ "kind": "Collection", "expr": canonical_rust_sexpr(e) })
                }
                ForIterable::Range {
                    start,
                    end,
                    inclusive,
                } => json!({
                    "kind": "Range",
                    "start": canonical_rust_sexpr(start),
                    "end": canonical_rust_sexpr(end),
                    "inclusive": inclusive,
                }),
            };
            json!({
                "kind": "For",
                "binding": canon_binding,
                "iterable": canon_iter,
                "body": body.iter().map(canonical_rust_stmt).collect::<Vec<_>>(),
            })
        }
        Stmt::Break { .. } => json!({ "kind": "Break" }),
        Stmt::Continue { .. } => json!({ "kind": "Continue" }),
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => json!({
            "kind": "If",
            "cond": canonical_rust_cond(cond),
            "then_body": then_body.iter().map(canonical_rust_stmt).collect::<Vec<_>>(),
            "else_body": else_body
                .as_ref()
                .map(|b| b.iter().map(canonical_rust_stmt).collect::<Vec<_>>()),
        }),
        Stmt::Match {
            scrutinee, arms, ..
        } => json!({
            "kind": "Match",
            "scrutinee": canonical_rust_sexpr(scrutinee),
            "arms": arms.iter().map(canonical_rust_match_arm).collect::<Vec<_>>(),
        }),
        Stmt::Return { expr, .. } => json!({
            "kind": "Return",
            "value": expr.as_ref().map(canonical_rust_sexpr),
        }),
        Stmt::Fail { name, fields, .. } => json!({
            "kind": "Fail",
            "name": name,
            "fields": fields
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": canonical_rust_sexpr(v) }))
                .collect::<Vec<_>>(),
        }),
        Stmt::Assert { cond, message, .. } => json!({
            "kind": "Assert",
            "cond": canonical_rust_sexpr(cond),
            "message": message,
        }),
        Stmt::Expr { expr, .. } => json!({
            "kind": "ExprStmt",
            "expr": canonical_rust_sexpr(expr),
        }),
    }
}

fn canonical_rust_receiver(sig: Option<&ExecutableSignature>) -> Json {
    let Some(sig) = sig else {
        return Json::Null;
    };
    if sig.input_mut {
        json!({ "mode": "Mut", "ty": canonical_rust_type(&sig.input) })
    } else if matches!(sig.input, TypeRef::Ref(_)) {
        json!({ "mode": "Ref", "ty": canonical_rust_type(&sig.input) })
    } else if matches!(sig.input, TypeRef::Scalar(ScalarKind::Any)) {
        Json::Null
    } else {
        json!({ "mode": "Owned", "ty": canonical_rust_type(&sig.input) })
    }
}

#[allow(clippy::too_many_arguments)]
fn canonical_rust_fn(
    op_kind: &str,
    name: &str,
    type_params: &[ast::TypeParam],
    variables: &[VariableDef],
    signature: Option<&ExecutableSignature>,
    throws: &[TypeRef],
    has_body: bool,
    statements: &[Stmt],
) -> Json {
    let params: Vec<Json> = variables
        .iter()
        .map(|v| {
            json!({
                "name": v.name,
                "is_mut": v.is_mut,
                "ty": canonical_rust_type(&v.type_ref),
            })
        })
        .collect();
    let return_ty = signature.and_then(|s| s.output.as_ref().map(canonical_rust_type));
    let return_on = signature.map(|s| s.return_on.clone()).unwrap_or_default();
    json!({
        "kind": "Fn",
        "op_kind": op_kind,
        "name": name,
        "type_params": canonical_rust_type_params(type_params),
        "params": params,
        "receiver": canonical_rust_receiver(signature),
        "throws": throws.iter().map(canonical_rust_type).collect::<Vec<_>>(),
        "return_ty": return_ty,
        "return_on": return_on,
        "has_body": has_body,
        "body": statements.iter().map(canonical_rust_stmt).collect::<Vec<_>>(),
    })
}

fn canonical_rust_method(m: &ContractMethodDef) -> Json {
    let op_kind = match m.kind {
        OpKind::Query => "query",
        OpKind::Mutation => "mutation",
    };
    canonical_rust_fn(
        op_kind,
        &m.name,
        &m.type_params,
        &m.variables,
        m.signature.as_ref(),
        &m.throws,
        m.body.is_some(),
        m.body.as_deref().unwrap_or(&[]),
    )
}

fn canonical_rust_proof_clause(clause: &ProofClause, target_method: Option<&str>) -> Json {
    let (kind, args): (&str, Vec<String>) = match clause {
        ProofClause::Pure { .. } => (
            "pure",
            target_method
                .map(|m| vec![m.to_string()])
                .unwrap_or_default(),
        ),
        ProofClause::Forbids { caps, .. } => {
            ("forbids", caps.iter().map(ast::CapRef::label).collect())
        }
        ProofClause::AllowsOnly { caps, .. } => {
            ("allows_only", caps.iter().map(ast::CapRef::label).collect())
        }
        ProofClause::NeverThrows { .. } => ("never_throws", vec![]),
        ProofClause::ThrowsOnly { errors, .. } => ("throws_only", errors.clone()),
        ProofClause::Terminates { .. } => ("terminates", vec![]),
        other => panic!("unsupported proof clause in self-hosted comparison: {other:?}"),
    };
    json!({ "kind": kind, "args": args })
}

fn canonical_rust_test_expr(expr: &TestExpr) -> Json {
    match expr {
        TestExpr::Value(v) => canonical_rust_value_as_expr(v),
        TestExpr::StructLit { name, fields } => json!({
            "kind": "StructLit",
            "name": name,
            "type_args": [],
            "fields": fields
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": canonical_rust_test_expr(v) }))
                .collect::<Vec<_>>(),
        }),
        TestExpr::List(items) => json!({
            "kind": "List",
            "items": items.iter().map(canonical_rust_test_expr).collect::<Vec<_>>(),
        }),
        TestExpr::Tuple(items) => json!({
            "kind": "Tuple",
            "items": items.iter().map(canonical_rust_test_expr).collect::<Vec<_>>(),
        }),
        TestExpr::TupleIndex { tuple, index } => json!({
            "kind": "TupleIndex",
            "base": canonical_rust_test_expr(tuple),
            "index": index,
        }),
        TestExpr::VariantTuple {
            enum_name,
            variant,
            args,
        } => json!({
            "kind": "VariantTuple",
            "enum_name": enum_name,
            "type_args": [],
            "variant": variant,
            "args": args.iter().map(canonical_rust_test_expr).collect::<Vec<_>>(),
        }),
        TestExpr::VariantRecord {
            enum_name,
            variant,
            fields,
        } => json!({
            "kind": "StructLit",
            "name": format!("{enum_name}::{variant}"),
            "type_args": [],
            "fields": fields
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": canonical_rust_test_expr(v) }))
                .collect::<Vec<_>>(),
        }),
        TestExpr::Map(entries) => json!({
            "kind": "Map",
            "entries": entries
                .iter()
                .map(|(k, v)| json!({
                    "key": canonical_rust_test_expr(k),
                    "value": canonical_rust_test_expr(v),
                }))
                .collect::<Vec<_>>(),
        }),
        TestExpr::Set(items) => json!({
            "kind": "Set",
            "items": items.iter().map(canonical_rust_test_expr).collect::<Vec<_>>(),
        }),
        TestExpr::MethodCall {
            receiver,
            method,
            args,
        } => json!({
            "kind": "MethodCall",
            "receiver": canonical_rust_test_expr(receiver),
            "method": method,
            "args": args
                .iter()
                .map(|a| json!({ "name": Json::Null, "value": canonical_rust_test_expr(a) }))
                .collect::<Vec<_>>(),
        }),
        TestExpr::Unary { op, expr } => json!({
            "kind": "Unary",
            "op": canonical_rust_unary_op(*op),
            "expr": canonical_rust_test_expr(expr),
        }),
        TestExpr::Binary { op, left, right } => json!({
            "kind": "Binary",
            "op": canonical_rust_binary_op(*op),
            "left": canonical_rust_test_expr(left),
            "right": canonical_rust_test_expr(right),
        }),
        TestExpr::If {
            cond,
            then_expr,
            else_expr,
        } => json!({
            "kind": "IfExpr",
            "cond": canonical_rust_test_expr(cond),
            "then_expr": canonical_rust_test_expr(then_expr),
            "else_expr": canonical_rust_test_expr(else_expr),
        }),
        other => panic!("unsupported TestExpr in self-hosted comparison: {other:?}"),
    }
}

fn canonical_rust_test_stmt(stmt: &TestStmt) -> Json {
    match stmt {
        TestStmt::Let {
            name,
            run_call: Some(rc),
            ..
        } => json!({
            "kind": "TestRun",
            "name": name,
            "target": rc.target.clone().unwrap_or_default(),
            "args": rc
                .args
                .iter()
                .map(|(k, v)| json!({
                    "name": if k.is_empty() { Json::Null } else { Json::String(k.clone()) },
                    "value": canonical_rust_test_expr(v),
                }))
                .collect::<Vec<_>>(),
        }),
        TestStmt::Let {
            name,
            run_call: None,
            expr: Some(e),
            ..
        } => json!({
            "kind": "TestLet",
            "name": name,
            "value": canonical_rust_test_expr(e),
        }),
        TestStmt::Run { call, .. } => json!({
            "kind": "TestRun",
            "name": "",
            "target": call.target.clone().unwrap_or_default(),
            "args": call
                .args
                .iter()
                .map(|(k, v)| json!({
                    "name": if k.is_empty() { Json::Null } else { Json::String(k.clone()) },
                    "value": canonical_rust_test_expr(v),
                }))
                .collect::<Vec<_>>(),
        }),
        TestStmt::Assert { expr, .. } => json!({
            "kind": "TestAssert",
            "cond": canonical_rust_test_expr(expr),
        }),
        other => panic!("unsupported TestStmt in self-hosted comparison: {other:?}"),
    }
}

fn canonicalize_rust_program(program: &ast::Program) -> Json {
    let imports: Vec<Json> = program
        .imports
        .iter()
        .map(|imp| match imp.kind {
            ImportKind::Module => json!({
                "kind": "Namespace",
                "name": imp.alias,
                "path": imp.path,
            }),
            ImportKind::Types => json!({
                "kind": "TypeOnly",
                "name": imp.alias,
                "path": imp.path,
            }),
            ImportKind::Named => json!({
                "kind": "Named",
                "names": imp
                    .items
                    .iter()
                    .map(|it| it.alias.as_deref().unwrap_or(&it.name))
                    .collect::<Vec<_>>(),
                "path": imp.path,
            }),
        })
        .collect();

    let decls: Vec<Json> = program
        .definitions
        .iter()
        .map(|def| match def {
            Definition::Struct(s) => json!({
                "kind": "Struct",
                "name": s.name,
                "is_ref": s.is_ref,
                "type_params": canonical_rust_type_params(&s.type_params),
                "sign_attrs": canonical_rust_sign_attrs(&s.sign_attrs),
                "fields": s
                    .fields
                    .iter()
                    .map(|f| json!({ "name": f.name, "ty": canonical_rust_field_type(f) }))
                    .collect::<Vec<_>>(),
            }),
            Definition::Enum(e) => {
                let variants: Vec<Json> = if !e.variants.is_empty() {
                    e.variants
                        .iter()
                        .map(|v| {
                            let vk = match &v.kind {
                                EnumVariantKind::Unit => json!("Unit"),
                                EnumVariantKind::Tuple(ts) => json!({
                                    "Tuple": ts.iter().map(canonical_rust_type).collect::<Vec<_>>()
                                }),
                                EnumVariantKind::Record(fs) => json!({
                                    "Record": fs
                                        .iter()
                                        .map(|f| json!({
                                            "name": f.name,
                                            "ty": canonical_rust_field_type(f),
                                        }))
                                        .collect::<Vec<_>>()
                                }),
                            };
                            json!({ "name": v.name, "kind": vk })
                        })
                        .collect()
                } else {
                    e.members
                        .iter()
                        .map(|m| json!({ "name": m, "kind": "Unit" }))
                        .collect()
                };
                json!({
                    "kind": "Enum",
                    "name": e.name,
                    "type_params": canonical_rust_type_params(&e.type_params),
                    "sign_attrs": canonical_rust_sign_attrs(&e.sign_attrs),
                    "variants": variants,
                })
            }
            Definition::Error(e) => json!({
                "kind": "Error",
                "name": e.name,
                "fields": e
                    .fields
                    .iter()
                    .map(|f| json!({ "name": f.name, "ty": canonical_rust_field_type(f) }))
                    .collect::<Vec<_>>(),
            }),
            Definition::Contract(c) => json!({
                "kind": "Contract",
                "name": c.name,
                "type_params": canonical_rust_type_params(&c.type_params),
                "super_contracts": c.super_contracts.iter().map(|s| &s.name).collect::<Vec<_>>(),
                "methods": c.methods.iter().map(canonical_rust_method).collect::<Vec<_>>(),
                "proof_clauses": c
                    .proof_clauses
                    .iter()
                    .map(|pc| canonical_rust_proof_clause(&pc.clause, pc.target_method.as_deref()))
                    .collect::<Vec<_>>(),
            }),
            Definition::Sign(s) => json!({
                "kind": "SignBlock",
                "target": canonical_rust_type(&s.target),
                "contracts": s.contracts.iter().map(|c| &c.name).collect::<Vec<_>>(),
                "methods": s.methods.iter().map(canonical_rust_method).collect::<Vec<_>>(),
            }),
            Definition::Query(q) => canonical_rust_fn(
                "query",
                &q.name,
                &q.type_params,
                &q.variables,
                q.signature.as_ref(),
                &q.throws,
                true,
                &q.statements,
            ),
            Definition::Mutation(m) => canonical_rust_fn(
                "mutation",
                &m.name,
                &m.type_params,
                &m.variables,
                m.signature.as_ref(),
                &m.throws,
                true,
                &m.statements,
            ),
            Definition::Task(t) => canonical_rust_fn(
                "task",
                &t.name,
                &t.type_params,
                &t.variables,
                t.signature.as_ref(),
                &t.throws,
                true,
                &t.statements,
            ),
            Definition::Proof(p) => json!({
                "kind": "Proof",
                "name": p.name,
                "target": p.target,
                "clauses": p
                    .clauses
                    .iter()
                    .map(|c| canonical_rust_proof_clause(c, None))
                    .collect::<Vec<_>>(),
            }),
            Definition::Test(t) => json!({
                "kind": "Test",
                "name": t.name,
                "target": t.target,
                "stmts": t.body.iter().map(canonical_rust_test_stmt).collect::<Vec<_>>(),
            }),
            Definition::Const(c) => json!({
                "kind": "Const",
                "name": c.name,
                "value": canonical_rust_value_as_expr(&c.value),
            }),
            other => panic!("unexpected top-level Definition in compiler/*.gr: {other:?}"),
        })
        .collect();

    json!({
        "imports": imports,
        "decls": decls,
    })
}

// ── Stage 1 Self-Hosted Grapheme AST JSON -> Canonical JSON Tree ─────────────

fn canonical_gr_type(v: &Json) -> Json {
    let variant = v["$variant"].as_str().expect("TypeExpr $variant");
    match variant {
        "Named" => json!({ "kind": "Named", "name": v["$values"][0] }),
        "Generic" => json!({
            "kind": "Generic",
            "name": v["name"],
            "args": v["args"]
                .as_array()
                .expect("Generic.args")
                .iter()
                .map(canonical_gr_type)
                .collect::<Vec<_>>(),
        }),
        "List" => json!({ "kind": "List", "elem": canonical_gr_type(&v["$values"][0]) }),
        "Map" => json!({
            "kind": "Map",
            "key": canonical_gr_type(&v["key"]),
            "val": canonical_gr_type(&v["val"]),
        }),
        "Set" => json!({ "kind": "Set", "elem": canonical_gr_type(&v["$values"][0]) }),
        "Tuple" => json!({
            "kind": "Tuple",
            "elems": v["$values"][0]
                .as_array()
                .expect("Tuple elems")
                .iter()
                .map(canonical_gr_type)
                .collect::<Vec<_>>(),
        }),
        "Optional" => json!({ "kind": "Optional", "inner": canonical_gr_type(&v["$values"][0]) }),
        "Ref" => json!({ "kind": "Ref", "inner": canonical_gr_type(&v["$values"][0]) }),
        other => panic!("unknown Stage 1 TypeExpr variant: {other}"),
    }
}

fn canonical_gr_type_params(v: &Json) -> Vec<Json> {
    v.as_array()
        .expect("type_params array")
        .iter()
        .map(|tp| {
            json!({
                "name": tp["name"],
                "bounds": tp["bounds"],
            })
        })
        .collect()
}

fn canonical_gr_sign_attrs(v: &Json) -> Vec<Json> {
    v.as_array()
        .expect("sign_attrs array")
        .iter()
        .map(|a| {
            let args: Vec<String> = a["args"]
                .as_array()
                .expect("sign_attr.args")
                .iter()
                .map(|raw| {
                    let s = raw.as_str().expect("sign_attr arg string");
                    if let Some((k, val)) = s.split_once(':') {
                        format!("{k}:{}", unescape_gr_string(val))
                    } else {
                        s.to_string()
                    }
                })
                .collect();
            json!({ "name": a["name"], "args": args })
        })
        .collect()
}

fn canonical_gr_named_args(v: &Json) -> Vec<Json> {
    v.as_array()
        .expect("named args array")
        .iter()
        .map(|a| {
            json!({
                "name": a["name"],
                "value": canonical_gr_expr(&a["value"]),
            })
        })
        .collect()
}

fn canonical_gr_fields(v: &Json) -> Vec<Json> {
    v.as_array()
        .expect("fields array")
        .iter()
        .map(|f| {
            json!({
                "name": f["name"],
                "value": canonical_gr_expr(&f["value"]),
            })
        })
        .collect()
}

fn parse_gr_int_lit(raw: &str) -> Json {
    let clean = raw.replace('_', "");
    let suffixes = [
        "usize", "isize", "u16", "u32", "u64", "u8", "i16", "i32", "i64", "i8",
    ];
    let (body, suffix) = suffixes
        .iter()
        .find_map(|s| clean.strip_suffix(s).map(|b| (b, Some(*s))))
        .unwrap_or((clean.as_str(), None));
    let val: u64 = if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).expect("valid hex IntLit")
    } else if let Some(bin) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
        u64::from_str_radix(bin, 2).expect("valid bin IntLit")
    } else {
        body.parse::<u64>().expect("valid dec IntLit")
    };
    if let Some(suf) = suffix {
        let kind = grapheme_compiler::ast::ScalarKind::from_name(suf).expect("valid suffix");
        json!({
            "kind": "Int",
            "value": if kind.is_unsigned_int() {
                Json::from(kind.normalize_bits(val))
            } else {
                Json::from(kind.normalize_bits(val) as i64)
            },
            "suffix": suf,
        })
    } else if val <= i64::MAX as u64 {
        json!({ "kind": "Int", "value": val as i64 })
    } else {
        json!({ "kind": "Int", "value": val })
    }
}

fn canonical_gr_expr(v: &Json) -> Json {
    let variant = v["$variant"].as_str().expect("Expr $variant");
    match variant {
        "IntLit" => {
            let raw = v["$values"][0].as_str().expect("IntLit string");
            parse_gr_int_lit(raw)
        }
        "FloatLit" => {
            let raw = v["$values"][0].as_str().expect("FloatLit string");
            let clean = raw.replace('_', "");
            if let Some(body) = clean.strip_suffix("f32") {
                let parsed: f64 = body.parse().expect("valid f32 FloatLit");
                json!({ "kind": "Float", "value": parsed, "suffix": "f32" })
            } else if let Some(body) = clean.strip_suffix("f64") {
                let parsed: f64 = body.parse().expect("valid f64 FloatLit");
                json!({ "kind": "Float", "value": parsed, "suffix": "f64" })
            } else {
                let parsed: f64 = clean.parse().expect("valid f64 FloatLit");
                json!({ "kind": "Float", "value": parsed })
            }
        }
        "StringLit" => {
            let raw = v["$values"][0].as_str().expect("StringLit string");
            json!({ "kind": "String", "value": unescape_gr_string(raw) })
        }
        "CharLit" => {
            let raw = v["$values"][0].as_str().expect("CharLit string");
            json!({ "kind": "Char", "value": unescape_gr_char(raw) })
        }
        "BoolLit" => json!({ "kind": "Bool", "value": v["$values"][0] }),
        "NoneLit" => json!({ "kind": "None" }),
        "Ident" => json!({ "kind": "Ident", "name": v["$values"][0] }),
        "DollarVar" => json!({ "kind": "DollarVar", "name": v["$values"][0] }),
        "Unary" => {
            let op = v["op"].as_str().expect("Unary.op");
            let inner = canonical_gr_expr(&v["expr"]);
            if op == "-"
                && inner["kind"].as_str() == Some("Int")
                && inner.get("suffix").is_none()
                && let Some(n) = inner["value"].as_i64()
            {
                return json!({ "kind": "Int", "value": -n });
            }
            if op == "-"
                && inner["kind"].as_str() == Some("Float")
                && inner.get("suffix").is_none()
                && let Some(f) = inner["value"].as_f64()
            {
                return json!({ "kind": "Float", "value": -f });
            }
            json!({ "kind": "Unary", "op": op, "expr": inner })
        }
        "Cast" => json!({
            "kind": "Cast",
            "expr": canonical_gr_expr(&v["expr"]),
            "ty": canonical_gr_type(&v["ty"]),
        }),
        "Binary" => json!({
            "kind": "Binary",
            "op": v["op"],
            "left": canonical_gr_expr(&v["left"]),
            "right": canonical_gr_expr(&v["right"]),
        }),
        "Move" => json!({ "kind": "Move", "expr": canonical_gr_expr(&v["$values"][0]) }),
        "Ref" => json!({ "kind": "Ref", "expr": canonical_gr_expr(&v["$values"][0]) }),
        "MutArg" => json!({ "kind": "MutArg", "expr": canonical_gr_expr(&v["$values"][0]) }),
        "Field" => json!({
            "kind": "Field",
            "base": canonical_gr_expr(&v["base"]),
            "field": v["field"],
        }),
        "TupleIndex" => {
            let raw = v["index"].as_str().expect("TupleIndex.index");
            let idx: u64 = raw.parse().expect("valid tuple index");
            json!({
                "kind": "TupleIndex",
                "base": canonical_gr_expr(&v["base"]),
                "index": idx,
            })
        }
        "Question" => json!({ "kind": "Question", "expr": canonical_gr_expr(&v["$values"][0]) }),
        "Call" => json!({
            "kind": "Call",
            "callee": v["callee"],
            "type_args": v["type_args"]
                .as_array()
                .expect("Call.type_args")
                .iter()
                .map(canonical_gr_type)
                .collect::<Vec<_>>(),
            "args": canonical_gr_named_args(&v["args"]),
        }),
        "MethodCall" => json!({
            "kind": "MethodCall",
            "receiver": canonical_gr_expr(&v["receiver"]),
            "method": v["method"],
            "args": canonical_gr_named_args(&v["args"]),
        }),
        "StructLit" => json!({
            "kind": "StructLit",
            "name": v["name"],
            "type_args": v["type_args"]
                .as_array()
                .expect("StructLit.type_args")
                .iter()
                .map(canonical_gr_type)
                .collect::<Vec<_>>(),
            "fields": canonical_gr_fields(&v["fields"]),
        }),
        "VariantUnit" => json!({
            "kind": "VariantUnit",
            "enum_name": v["enum_name"],
            "variant": v["variant"],
        }),
        "VariantTuple" => json!({
            "kind": "VariantTuple",
            "enum_name": v["enum_name"],
            "type_args": v["type_args"]
                .as_array()
                .expect("VariantTuple.type_args")
                .iter()
                .map(canonical_gr_type)
                .collect::<Vec<_>>(),
            "variant": v["variant"],
            "args": v["args"]
                .as_array()
                .expect("VariantTuple.args")
                .iter()
                .map(canonical_gr_expr)
                .collect::<Vec<_>>(),
        }),
        "VariantRecord" => {
            let enum_name = v["enum_name"].as_str().expect("VariantRecord.enum_name");
            let var_name = v["variant"].as_str().expect("VariantRecord.variant");
            json!({
                "kind": "StructLit",
                "name": format!("{enum_name}::{var_name}"),
                "type_args": v["type_args"]
                    .as_array()
                    .expect("VariantRecord.type_args")
                    .iter()
                    .map(canonical_gr_type)
                    .collect::<Vec<_>>(),
                "fields": canonical_gr_fields(&v["fields"]),
            })
        }
        "ListLit" => json!({
            "kind": "List",
            "items": v["$values"][0]
                .as_array()
                .expect("ListLit items")
                .iter()
                .map(canonical_gr_expr)
                .collect::<Vec<_>>(),
        }),
        "TupleLit" => json!({
            "kind": "Tuple",
            "items": v["$values"][0]
                .as_array()
                .expect("TupleLit items")
                .iter()
                .map(canonical_gr_expr)
                .collect::<Vec<_>>(),
        }),
        "MapLit" => json!({
            "kind": "Map",
            "entries": v["$values"][0]
                .as_array()
                .expect("MapLit entries")
                .iter()
                .map(|e| json!({
                    "key": canonical_gr_expr(&e["key"]),
                    "value": canonical_gr_expr(&e["value"]),
                }))
                .collect::<Vec<_>>(),
        }),
        "SetLit" => json!({
            "kind": "Set",
            "items": v["$values"][0]
                .as_array()
                .expect("SetLit items")
                .iter()
                .map(canonical_gr_expr)
                .collect::<Vec<_>>(),
        }),
        "MatchExpr" => json!({
            "kind": "MatchExpr",
            "scrutinee": canonical_gr_expr(&v["scrutinee"]),
            "arms": v["arms"]
                .as_array()
                .expect("MatchExpr.arms")
                .iter()
                .map(canonical_gr_match_arm)
                .collect::<Vec<_>>(),
        }),
        "IfExpr" => json!({
            "kind": "IfExpr",
            "cond": canonical_gr_expr(&v["cond"]),
            "then_expr": canonical_gr_expr(&v["then_expr"]),
            "else_expr": canonical_gr_expr(&v["else_expr"]),
        }),
        other => panic!("unexpected Stage 1 Expr variant: {other} ({v})"),
    }
}

fn canonical_gr_pattern(v: &Json) -> Json {
    let variant = v["$variant"].as_str().expect("MatchPattern $variant");
    match variant {
        "Wildcard" => json!({ "kind": "Wildcard" }),
        "NonePat" => json!({ "kind": "None" }),
        "LitChar" => {
            let raw = v["$values"][0].as_str().expect("LitChar raw");
            json!({ "kind": "LitChar", "value": unescape_gr_char(raw) })
        }
        "LitString" => {
            let raw = v["$values"][0].as_str().expect("LitString raw");
            json!({ "kind": "LitString", "value": unescape_gr_string(raw) })
        }
        "LitInt" => {
            let raw = v["$values"][0].as_str().expect("LitInt raw");
            let parsed: i64 = raw.replace('_', "").parse().expect("valid i64 LitInt");
            json!({ "kind": "LitInt", "value": parsed })
        }
        "LitBool" => json!({ "kind": "LitBool", "value": v["$values"][0] }),
        "VariantUnit" => json!({
            "kind": "VariantUnit",
            "enum_name": v["enum_name"],
            "variant": v["variant"],
        }),
        "VariantTuple" => json!({
            "kind": "VariantTuple",
            "enum_name": v["enum_name"],
            "variant": v["variant"],
            "bindings": v["bindings"],
        }),
        "VariantRecord" => json!({
            "kind": "VariantRecord",
            "enum_name": v["enum_name"],
            "variant": v["variant"],
            "fields": v["fields"]
                .as_array()
                .expect("VariantRecord.fields")
                .iter()
                .map(|f| json!({ "field": f["field"], "binding": f["binding"] }))
                .collect::<Vec<_>>(),
        }),
        "TypeBind" => json!({
            "kind": "TypeBind",
            "ty_name": v["ty_name"],
            "binding": v["binding"],
        }),
        "Or" => json!({
            "kind": "Or",
            "patterns": v["$values"][0]
                .as_array()
                .expect("Or patterns")
                .iter()
                .map(canonical_gr_pattern)
                .collect::<Vec<_>>(),
        }),
        other => panic!("unknown Stage 1 MatchPattern variant: {other}"),
    }
}

fn canonical_gr_match_arm(v: &Json) -> Json {
    let is_block = v["is_block"].as_bool().expect("MatchArm.is_block");
    let body = if is_block {
        json!({
            "Block": v["block"]
                .as_array()
                .expect("MatchArm.block")
                .iter()
                .map(canonical_gr_stmt)
                .collect::<Vec<_>>()
        })
    } else {
        json!({ "Expr": canonical_gr_expr(&v["expr"]) })
    };
    json!({
        "pattern": canonical_gr_pattern(&v["pattern"]),
        "body": body,
    })
}

fn canonical_gr_cond(v: &Json) -> Json {
    let variant = v["$variant"].as_str().expect("IfCond $variant");
    match variant {
        "BoolCond" => json!({ "kind": "BoolCond", "expr": canonical_gr_expr(&v["$values"][0]) }),
        "IsNone" => json!({ "kind": "IsNone", "expr": canonical_gr_expr(&v["$values"][0]) }),
        "IsType" => json!({
            "kind": "IsType",
            "expr": canonical_gr_expr(&v["expr"]),
            "ty_name": v["ty_name"],
            "binding": v["binding"],
        }),
        other => panic!("unknown Stage 1 IfCond variant: {other}"),
    }
}

fn canonical_gr_place(target: &str, fields: &[String]) -> Json {
    let mut expr = json!({ "kind": "Ident", "name": target });
    for field in fields {
        expr = json!({ "kind": "Field", "base": expr, "field": field });
    }
    expr
}

fn canonical_gr_stmt(v: &Json) -> Json {
    let variant = v["$variant"].as_str().expect("Stmt $variant");
    match variant {
        "Let" => json!({
            "kind": "Let",
            "name": v["name"],
            "is_mut": v["is_mut"],
            "ty": if v["ty"].is_null() { Json::Null } else { canonical_gr_type(&v["ty"]) },
            "value": canonical_gr_expr(&v["value"]),
        }),
        "LetTuple" => json!({
            "kind": "LetTuple",
            "names": v["names"],
            "ty": if v["ty"].is_null() { Json::Null } else { canonical_gr_type(&v["ty"]) },
            "value": canonical_gr_expr(&v["value"]),
        }),
        "Assign" => {
            let target = v["target"].as_str().expect("Assign.target");
            let fields: Vec<String> = v["fields"]
                .as_array()
                .expect("Assign.fields")
                .iter()
                .map(|f| f.as_str().expect("field str").to_string())
                .collect();
            let op = v["op"].as_str().expect("Assign.op");
            let rhs = canonical_gr_expr(&v["value"]);
            let value = match op {
                "=" => rhs,
                "+=" => json!({
                    "kind": "Binary",
                    "op": "+",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                "-=" => json!({
                    "kind": "Binary",
                    "op": "-",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                "*=" => json!({
                    "kind": "Binary",
                    "op": "*",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                "/=" => json!({
                    "kind": "Binary",
                    "op": "/",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                "%=" => json!({
                    "kind": "Binary",
                    "op": "%",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                "&=" => json!({
                    "kind": "Binary",
                    "op": "&",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                "|=" => json!({
                    "kind": "Binary",
                    "op": "|",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                "^=" => json!({
                    "kind": "Binary",
                    "op": "^",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                "<<=" => json!({
                    "kind": "Binary",
                    "op": "<<",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                ">>=" => json!({
                    "kind": "Binary",
                    "op": ">>",
                    "left": canonical_gr_place(target, &fields),
                    "right": rhs,
                }),
                other => panic!("unknown Assign.op: {other}"),
            };
            json!({
                "kind": "Assign",
                "target": target,
                "fields": fields,
                "value": value,
            })
        }
        "While" => json!({
            "kind": "While",
            "cond": canonical_gr_expr(&v["cond"]),
            "max": if v["max"].is_null() { Json::Null } else { canonical_gr_expr(&v["max"]) },
            "body": v["body"]
                .as_array()
                .expect("While.body")
                .iter()
                .map(canonical_gr_stmt)
                .collect::<Vec<_>>(),
        }),
        "Loop" => json!({
            "kind": "Loop",
            "max": if v["max"].is_null() { Json::Null } else { canonical_gr_expr(&v["max"]) },
            "body": v["body"]
                .as_array()
                .expect("Loop.body")
                .iter()
                .map(canonical_gr_stmt)
                .collect::<Vec<_>>(),
        }),
        "For" => {
            let b = &v["binding"];
            let canon_binding = match b["$variant"].as_str().expect("ForBinding $variant") {
                "Single" => json!({ "kind": "Single", "name": b["$values"][0] }),
                "RefBind" => json!({ "kind": "Ref", "name": b["$values"][0] }),
                "Indexed" => json!({
                    "kind": "Indexed",
                    "item": b["item"],
                    "index": b["index"],
                }),
                "TupleBind" => json!({ "kind": "Tuple", "names": b["$values"][0] }),
                other => panic!("unknown Stage 1 ForBinding variant: {other}"),
            };
            let it = &v["iterable"];
            let canon_iter = match it["$variant"].as_str().expect("ForIterable $variant") {
                "Collection" => json!({
                    "kind": "Collection",
                    "expr": canonical_gr_expr(&it["$values"][0]),
                }),
                "Range" => json!({
                    "kind": "Range",
                    "start": canonical_gr_expr(&it["start"]),
                    "end": canonical_gr_expr(&it["end"]),
                    "inclusive": it["inclusive"],
                }),
                other => panic!("unknown Stage 1 ForIterable variant: {other}"),
            };
            json!({
                "kind": "For",
                "binding": canon_binding,
                "iterable": canon_iter,
                "body": v["body"]
                    .as_array()
                    .expect("For.body")
                    .iter()
                    .map(canonical_gr_stmt)
                    .collect::<Vec<_>>(),
            })
        }
        "Break" => json!({ "kind": "Break" }),
        "Continue" => json!({ "kind": "Continue" }),
        "If" => {
            let has_else = v["has_else"].as_bool().expect("If.has_else");
            let else_body = if has_else {
                Json::Array(
                    v["else_body"]
                        .as_array()
                        .expect("If.else_body")
                        .iter()
                        .map(canonical_gr_stmt)
                        .collect(),
                )
            } else {
                Json::Null
            };
            json!({
                "kind": "If",
                "cond": canonical_gr_cond(&v["cond"]),
                "then_body": v["then_body"]
                    .as_array()
                    .expect("If.then_body")
                    .iter()
                    .map(canonical_gr_stmt)
                    .collect::<Vec<_>>(),
                "else_body": else_body,
            })
        }
        "Match" => json!({
            "kind": "Match",
            "scrutinee": canonical_gr_expr(&v["scrutinee"]),
            "arms": v["arms"]
                .as_array()
                .expect("Match.arms")
                .iter()
                .map(canonical_gr_match_arm)
                .collect::<Vec<_>>(),
        }),
        "Return" => json!({
            "kind": "Return",
            "value": if v["value"].is_null() {
                Json::Null
            } else {
                canonical_gr_expr(&v["value"])
            },
        }),
        "Fail" => json!({
            "kind": "Fail",
            "name": v["name"],
            "fields": canonical_gr_fields(&v["fields"]),
        }),
        "Assert" => json!({
            "kind": "Assert",
            "cond": canonical_gr_expr(&v["cond"]),
            "message": v["message"]
                .as_str()
                .map(|raw| Json::String(unescape_gr_string(raw)))
                .unwrap_or(Json::Null),
        }),
        "ExprStmt" => json!({
            "kind": "ExprStmt",
            "expr": canonical_gr_expr(&v["expr"]),
        }),
        other => panic!("unknown Stage 1 Stmt variant: {other}"),
    }
}

fn canonical_gr_fn(v: &Json) -> Json {
    let params: Vec<Json> = v["params"]
        .as_array()
        .expect("FnDef.params")
        .iter()
        .map(|p| {
            json!({
                "name": p["name"],
                "is_mut": p["is_mut"],
                "ty": if p["ty"].is_null() { Json::Null } else { canonical_gr_type(&p["ty"]) },
            })
        })
        .collect();
    let receiver = match v["receiver_mode"].as_str().expect("FnDef.receiver_mode") {
        "NoReceiver" => Json::Null,
        "OwnedSelf" => json!({ "mode": "Owned", "ty": canonical_gr_type(&v["receiver_ty"]) }),
        "RefSelf" => json!({ "mode": "Ref", "ty": canonical_gr_type(&v["receiver_ty"]) }),
        "MutSelf" => json!({ "mode": "Mut", "ty": canonical_gr_type(&v["receiver_ty"]) }),
        other => panic!("unknown Stage 1 ReceiverMode: {other}"),
    };
    json!({
        "kind": "Fn",
        "op_kind": v["kind"],
        "name": v["name"],
        "type_params": canonical_gr_type_params(&v["type_params"]),
        "params": params,
        "receiver": receiver,
        "throws": v["throws"]
            .as_array()
            .expect("FnDef.throws")
            .iter()
            .map(canonical_gr_type)
            .collect::<Vec<_>>(),
        "return_ty": if v["return_ty"].is_null() {
            Json::Null
        } else {
            canonical_gr_type(&v["return_ty"])
        },
        "return_on": v["return_on"],
        "has_body": v["has_body"],
        "body": v["body"]
            .as_array()
            .expect("FnDef.body")
            .iter()
            .map(canonical_gr_stmt)
            .collect::<Vec<_>>(),
    })
}

fn canonical_gr_target_type(name: &Json, args: &Json) -> Json {
    let args_arr = args.as_array().expect("target_args array");
    if args_arr.is_empty() {
        json!({ "kind": "Named", "name": name })
    } else {
        json!({
            "kind": "Generic",
            "name": name,
            "args": args_arr.iter().map(canonical_gr_type).collect::<Vec<_>>(),
        })
    }
}

fn canonical_gr_test_stmt(v: &Json) -> Json {
    match v["$variant"].as_str().expect("TestStmt $variant") {
        "TestRun" => json!({
            "kind": "TestRun",
            "name": v["name"],
            "target": v["target"],
            "args": canonical_gr_named_args(&v["args"]),
        }),
        "TestLet" => json!({
            "kind": "TestLet",
            "name": v["name"],
            "value": canonical_gr_expr(&v["value"]),
        }),
        "TestAssert" => json!({
            "kind": "TestAssert",
            "cond": canonical_gr_expr(&v["cond"]),
        }),
        other => panic!("unexpected Stage 1 TestStmt variant: {other} ({v})"),
    }
}

fn canonicalize_self_hosted_program(output: &Json) -> Json {
    let program = &output["program"];
    let imports: Vec<Json> = program["imports"]
        .as_array()
        .expect("program.imports")
        .iter()
        .map(|imp| {
            let path = unescape_gr_string(imp["path"].as_str().expect("import.path"));
            let kind = &imp["kind"];
            match kind["$variant"].as_str().expect("ImportKind $variant") {
                "Namespace" => json!({
                    "kind": "Namespace",
                    "name": kind["$values"][0],
                    "path": path,
                }),
                "TypeOnly" => json!({
                    "kind": "TypeOnly",
                    "name": kind["$values"][0],
                    "path": path,
                }),
                "Named" => json!({
                    "kind": "Named",
                    "names": kind["$values"][0],
                    "path": path,
                }),
                other => panic!("unknown Stage 1 ImportKind: {other}"),
            }
        })
        .collect();

    let decls: Vec<Json> = program["decls"]
        .as_array()
        .expect("program.decls")
        .iter()
        .map(|d| {
            let variant = d["$variant"].as_str().expect("TopDecl $variant");
            let inner = &d["$values"][0];
            match variant {
                "StructDecl" => json!({
                    "kind": "Struct",
                    "name": inner["name"],
                    "is_ref": inner["is_ref"],
                    "type_params": canonical_gr_type_params(&inner["type_params"]),
                    "sign_attrs": canonical_gr_sign_attrs(&inner["sign_attrs"]),
                    "fields": inner["fields"]
                        .as_array()
                        .expect("Struct.fields")
                        .iter()
                        .map(|f| json!({
                            "name": f["name"],
                            "ty": canonical_gr_type(&f["ty"]),
                        }))
                        .collect::<Vec<_>>(),
                }),
                "EnumDecl" => json!({
                    "kind": "Enum",
                    "name": inner["name"],
                    "type_params": canonical_gr_type_params(&inner["type_params"]),
                    "sign_attrs": canonical_gr_sign_attrs(&inner["sign_attrs"]),
                    "variants": inner["variants"]
                        .as_array()
                        .expect("Enum.variants")
                        .iter()
                        .map(|var| {
                            let vk = &var["kind"];
                            let canon_vk = match vk["$variant"].as_str().expect("EnumVariantKind") {
                                "Unit" => json!("Unit"),
                                "Tuple" => json!({
                                    "Tuple": vk["$values"][0]
                                        .as_array()
                                        .expect("Tuple variant types")
                                        .iter()
                                        .map(canonical_gr_type)
                                        .collect::<Vec<_>>()
                                }),
                                "Record" => json!({
                                    "Record": vk["$values"][0]
                                        .as_array()
                                        .expect("Record variant fields")
                                        .iter()
                                        .map(|f| json!({
                                            "name": f["name"],
                                            "ty": canonical_gr_type(&f["ty"]),
                                        }))
                                        .collect::<Vec<_>>()
                                }),
                                other => panic!("unknown EnumVariantKind: {other}"),
                            };
                            json!({ "name": var["name"], "kind": canon_vk })
                        })
                        .collect::<Vec<_>>(),
                }),
                "ErrorDecl" => json!({
                    "kind": "Error",
                    "name": inner["name"],
                    "fields": inner["fields"]
                        .as_array()
                        .expect("Error.fields")
                        .iter()
                        .map(|f| json!({
                            "name": f["name"],
                            "ty": canonical_gr_type(&f["ty"]),
                        }))
                        .collect::<Vec<_>>(),
                }),
                "ContractDecl" => json!({
                    "kind": "Contract",
                    "name": inner["name"],
                    "type_params": canonical_gr_type_params(&inner["type_params"]),
                    "super_contracts": inner["super_contracts"],
                    "methods": inner["methods"]
                        .as_array()
                        .expect("Contract.methods")
                        .iter()
                        .map(canonical_gr_fn)
                        .collect::<Vec<_>>(),
                    "proof_clauses": inner["proof_clauses"],
                }),
                "SignDecl" => json!({
                    "kind": "SignBlock",
                    "target": canonical_gr_target_type(&inner["target_name"], &inner["target_args"]),
                    "contracts": [inner["contract_name"]],
                    "methods": inner["methods"]
                        .as_array()
                        .expect("Sign.methods")
                        .iter()
                        .map(canonical_gr_fn)
                        .collect::<Vec<_>>(),
                }),
                "OnBlockDecl" => json!({
                    "kind": "SignBlock",
                    "target": canonical_gr_target_type(&inner["target_name"], &inner["target_args"]),
                    "contracts": inner["signed_contracts"],
                    "methods": inner["methods"]
                        .as_array()
                        .expect("OnBlock.methods")
                        .iter()
                        .map(canonical_gr_fn)
                        .collect::<Vec<_>>(),
                }),
                "FnDecl" => canonical_gr_fn(inner),
                "ProofDecl" => json!({
                    "kind": "Proof",
                    "name": inner["name"],
                    "target": inner["target"],
                    "clauses": inner["clauses"],
                }),
                "TestDecl" => json!({
                    "kind": "Test",
                    "name": inner["name"],
                    "target": inner["target"],
                    "stmts": inner["stmts"]
                        .as_array()
                        .expect("Test.stmts")
                        .iter()
                        .map(canonical_gr_test_stmt)
                        .collect::<Vec<_>>(),
                }),
                "ConstDecl" => json!({
                    "kind": "Const",
                    "name": inner["name"],
                    "value": canonical_gr_expr(&inner["value"]),
                }),
                other => panic!("unknown Stage 1 TopDecl variant: {other}"),
            }
        })
        .collect();

    json!({
        "imports": imports,
        "decls": decls,
    })
}

// ── Recursive Structural Equivalence & Node Counting ─────────────────────────

fn count_ast_nodes(v: &Json) -> usize {
    match v {
        Json::Object(map) => 1 + map.values().map(count_ast_nodes).sum::<usize>(),
        Json::Array(arr) => arr.iter().map(count_ast_nodes).sum(),
        _ => 0,
    }
}

fn assert_json_tree_eq(file: &str, path: &str, expected: &Json, actual: &Json) {
    if expected == actual {
        return;
    }
    match (expected, actual) {
        (Json::Object(exp_map), Json::Object(act_map)) => {
            assert_json_object_eq(file, path, exp_map, act_map);
        }
        (Json::Array(exp_arr), Json::Array(act_arr)) => {
            if exp_arr.len() != act_arr.len() {
                panic!(
                    "AST array length mismatch at {file} :: {path}\n  expected len: {}\n  actual len:   {}\n  expected: {exp_arr:#?}\n  actual:   {act_arr:#?}",
                    exp_arr.len(),
                    act_arr.len()
                );
            }
            for (i, (e, a)) in exp_arr.iter().zip(act_arr.iter()).enumerate() {
                assert_json_tree_eq(file, &format!("{path}[{i}]"), e, a);
            }
        }
        _ => {
            panic!(
                "AST structural mismatch at {file} :: {path}\n  Stage 0 Rust AST (expected): {expected:#}\n  Stage 1 Self-Hosted AST (actual): {actual:#}"
            );
        }
    }
}

fn assert_json_object_eq(
    file: &str,
    path: &str,
    exp_map: &Map<String, Json>,
    act_map: &Map<String, Json>,
) {
    // Check discriminant `kind` first so mismatched AST node kinds report clearly.
    if exp_map.get("kind") != act_map.get("kind") {
        panic!(
            "AST node kind mismatch at {file} :: {path}\n  Stage 0 Rust AST (expected): {}\n  Stage 1 Self-Hosted AST (actual): {}",
            Json::Object(exp_map.clone()),
            Json::Object(act_map.clone()),
        );
    }
    for (k, exp_val) in exp_map {
        let Some(act_val) = act_map.get(k) else {
            panic!("AST missing field '{k}' in Stage 1 output at {file} :: {path}");
        };
        assert_json_tree_eq(file, &format!("{path}.{k}"), exp_val, act_val);
    }
    for k in act_map.keys() {
        if !exp_map.contains_key(k) {
            panic!("AST unexpected extra field '{k}' in Stage 1 output at {file} :: {path}");
        }
    }
}

#[test]
fn compiler_parser_gr_compiles_verifies_mir_and_passes_smoke_test() {
    let parser_path = repo_root().join("compiler/parser.gr");
    let engine = GraphemeEngine::builder().build();

    let compilation = engine
        .compile_file_for_eval(&parser_path)
        .unwrap_or_else(|e| panic!("failed to compile compiler/parser.gr:\n{e}"));
    for func in &compilation.mir.functions {
        mir_verify::verify_function(func).unwrap_or_else(|e| {
            panic!(
                "MIR verification failed for '{}' in compiler/parser.gr:\n{e}",
                func.name
            )
        });
    }

    let report = engine
        .run_tests_file(&parser_path, &TestRunOptions::all())
        .unwrap_or_else(|e| panic!("failed to run compiler/parser.gr tests:\n{e}"));
    assert!(
        report.passed,
        "compiler/parser.gr tests or proofs failed:\n{report:#?}"
    );
}

#[test]
fn self_hosted_parser_parses_all_five_compiler_files_and_matches_rust_ast() {
    // Debug Rust builds of recursive statement evaluation use larger stack frames;
    // run on an explicit 16MB thread stack so CI passes cleanly across all platforms.
    std::thread::Builder::new()
        .name("self-hosted-parser-test".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let parser_path = root.join("compiler/parser.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&parser_path)
                .expect("compiler/parser.gr compiles");

            let mut total_nodes_verified: usize = 0;

            for rel in [
                "compiler/span.gr",
                "compiler/token.gr",
                "compiler/lexer.gr",
                "compiler/ast.gr",
                "compiler/parser.gr",
            ] {
                let full = root.join(rel);
                let src = std::fs::read_to_string(&full)
                    .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));

                // Stage 0 Rust parser
                let rust_ast = parser::parse(&src)
                    .unwrap_or_else(|e| panic!("Stage 0 Rust parser failed on {rel}:\n{e}"));

                // Stage 1 Self-Hosted Grapheme parser!
                let gr_output = engine
                    .eval_statement_op(&compilation, "Parse", &json!({ "source": src }))
                    .unwrap_or_else(|e| panic!("Stage 1 Grapheme Parse failed on {rel}:\n{e}"));

                let errors = gr_output["errors"]
                    .as_array()
                    .expect("ParseOutput.errors array");
                assert!(
                    errors.is_empty(),
                    "Stage 1 Grapheme parser reported errors on {rel}:\n{errors:#?}"
                );

                // Full recursive structural equivalence across every import, decl, type,
                // signature, statement, pattern, expression, proof clause, and test statement.
                let expected_tree = canonicalize_rust_program(&rust_ast);
                let actual_tree = canonicalize_self_hosted_program(&gr_output);
                assert_json_tree_eq(rel, "program", &expected_tree, &actual_tree);

                total_nodes_verified += count_ast_nodes(&expected_tree);
            }

            // Sanity-check that we recursively verified the full deep AST across all 5 files
            // (~8,857 AST object nodes across ~2,800 LOC of compiler/*.gr).
            assert!(
                total_nodes_verified >= 8_000,
                "expected deep recursive AST verification (>=8,000 nodes), got {total_nodes_verified}"
            );
        })
        .expect("spawn self-hosted parser thread")
        .join()
        .expect("self-hosted parser thread panicked");
}

#[test]
fn self_hosted_parser_full_language_construct_structural_equivalence() {
    std::thread::Builder::new()
        .name("self-hosted-parser-full-constructs".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let parser_path = repo_root().join("compiler/parser.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&parser_path)
                .expect("compiler/parser.gr compiles");

            // Exercises every major Grapheme syntax construct (imports, generics, bounds,
            // @sign derives, ref structs, ADTs, errors, contracts, sign/on blocks, throws,
            // return_on, compound assigns, all loop forms, pattern variants, if/match exprs,
            // ownership keywords, proofs, tests, and full operator precedence).
            let src = r#"
import Foo from "./foo.gr"
import types Domain from "./domain.gr"
import { Alpha, Beta as Gamma } from "./mod.gr"

const MAX_DEPTH = 64

@sign(Debug, Display { field: "name" })
struct User<T: Eq + Ord> {
    name: String
    email: String?
    tags: [String]
    meta: Map<String, Int>
    flags: Set<Bool>
    pair: (Int, Char)
}

ref struct Slice {
    text: ref String
}

enum Outcome<T> {
    Ok(T),
    Err { code: Int, msg: String },
    Empty
}

error ParseFail {
    line: Int,
    message: String
}

contract Cursor<T>: Display {
    query Peek() on ref Self -> T?
    query Advance() on mut Self -> T?

    proof {
        pure Peek
        forbids net, fs
    }
}

sign Cursor<Char> for Slice {
    query Peek() on ref Self -> Char? {
        return None
    }

    query Advance() on mut Self -> Char? {
        return None
    }
}

on Slice sign Debug, Display {
    query Format() on ref Self -> String {
        return "slice\n"
    }
}

query KitchenSink(source: String, mut acc: Int, items: [Int], m: Map<String, Int>, opt: Int?, res: Outcome<Int>) throws ParseFail -> ref String on source {
    let (a, b) = (1, 2)
    let mut x: Int = -5
    x += 1
    x -= 2
    x *= 3
    x /= 4
    let prec = 1 + 2 * 3 - 4 / 2 % 2
    let logic = !false && (a < b || a >= b) && (opt ?? 0) == 0
    let p0 = (10, 20).0
    let mp = Map { "k": 1, "m": 2 }
    let st = Set [1, 2, 3]
    let owned = move mp
    let borrowed = ref source
    let mut_call = Bump(acc: mut acc)
    let q = opt?
    let ternary = if a == b then 1 else 2
    let matched = match res {
        Outcome::Ok(v) => v,
        Outcome::Err { code, msg: m_txt } => code,
        Outcome::Empty | _ => -1
    }
    let lit_match = match 'a' {
        'a' | 'b' => 1,
        '\'' => 2,
        _ => 0
    }
    @max(10)
    while x > 0 {
        break
    }
    @max(5)
    loop {
        continue
    }
    for item in items {
        acc += item
    }
    for ref elem in items {
        let _e = elem
    }
    for item, idx in items {
        acc += idx
    }
    for (k, v) in m {
        acc += v
    }
    for i in 0..10 {
        acc += i
    }
    for j in 0..=10 {
        acc += j
    }
    if opt is None {
        return borrowed
    } else if res is ParseFail(err) {
        fail ParseFail { line: 1, message: err.message }
    } else {
        assert x != 0, "non-zero"
    }
    return ref source
}

proof PureKitchen on KitchenSink {
    pure
    terminates
    never_throws
}

test KitchenSmoke {
    let x = 42
    let out = run KitchenSink(source: "hi")
    assert out == "hi"
}
"#;

            let rust_ast = parser::parse(src)
                .unwrap_or_else(|e| panic!("Stage 0 Rust parser failed on KitchenSink:\n{e}"));
            let gr_output = engine
                .eval_statement_op(&compilation, "Parse", &json!({ "source": src }))
                .unwrap_or_else(|e| panic!("Stage 1 Grapheme Parse failed on KitchenSink:\n{e}"));

            let errors = gr_output["errors"]
                .as_array()
                .expect("ParseOutput.errors array");
            assert!(
                errors.is_empty(),
                "Stage 1 Grapheme parser reported errors on KitchenSink:\n{errors:#?}"
            );

            let expected_tree = canonicalize_rust_program(&rust_ast);
            let actual_tree = canonicalize_self_hosted_program(&gr_output);
            assert_json_tree_eq("kitchen_sink.gr", "program", &expected_tree, &actual_tree);

            // Sensitivity check: flipping a single deep leaf operator must fail the comparator.
            let mut mutated = actual_tree.clone();
            // Flip `1 + 2 * 3` operator inside KitchenSink (decls[8]) from "+" to "-".
            let prec_val = &mut mutated["decls"][8]["body"][6]["value"]["left"]["op"];
            assert_eq!(prec_val.as_str(), Some("+"));
            *prec_val = json!("-");
            let caught = std::panic::catch_unwind(|| {
                assert_json_tree_eq("kitchen_sink.gr", "program", &expected_tree, &mutated);
            });
            assert!(
                caught.is_err(),
                "recursive AST comparator must detect a single mutated deep expression operator"
            );
        })
        .expect("spawn full-constructs thread")
        .join()
        .expect("full-constructs thread panicked");
}

#[test]
fn self_hosted_parser_pratt_precedence_and_error_recovery() {
    let parser_path = repo_root().join("compiler/parser.gr");
    let engine = GraphemeEngine::builder().build();
    let compilation = engine
        .compile_file_for_eval(&parser_path)
        .expect("compiler/parser.gr compiles");

    // 1. Pratt precedence: `1 + 2 * 3` must parse as `Binary("+", 1, Binary("*", 2, 3))`
    // and right-associative `a ?? b ?? c` must parse as `Binary("??", a, Binary("??", b, c))`.
    let prec_src = r#"
query Prec() -> Int {
    let a = 1 + 2 * 3
    let b = x ?? y ?? z
    return a
}
"#;
    let out = engine
        .eval_statement_op(&compilation, "Parse", &json!({ "source": prec_src }))
        .expect("precedence sample parses");
    assert_eq!(out["errors"].as_array().unwrap().len(), 0);
    let body = out["program"]["decls"][0]["$values"][0]["body"]
        .as_array()
        .expect("fn body stmts");

    // First stmt: `let a = 1 + 2 * 3`
    let add_expr = &body[0]["value"];
    assert_eq!(add_expr["$variant"].as_str(), Some("Binary"));
    assert_eq!(add_expr["op"].as_str(), Some("+"));
    assert_eq!(add_expr["left"]["$variant"].as_str(), Some("IntLit"));
    assert_eq!(add_expr["right"]["$variant"].as_str(), Some("Binary"));
    assert_eq!(add_expr["right"]["op"].as_str(), Some("*"));

    // Second stmt: `let b = x ?? y ?? z` -> right-associative!
    let coal_expr = &body[1]["value"];
    assert_eq!(coal_expr["$variant"].as_str(), Some("Binary"));
    assert_eq!(coal_expr["op"].as_str(), Some("??"));
    assert_eq!(coal_expr["left"]["$variant"].as_str(), Some("Ident"));
    assert_eq!(coal_expr["right"]["$variant"].as_str(), Some("Binary"));
    assert_eq!(coal_expr["right"]["op"].as_str(), Some("??"));

    // 2. Malformed input recovers with structured ParseError(s) without panicking.
    let broken = "query Bad( { return }";
    let err_out = engine
        .eval_statement_op(&compilation, "Parse", &json!({ "source": broken }))
        .expect("malformed input should return ParseOutput without crashing");
    let errs = err_out["errors"].as_array().unwrap();
    assert!(
        !errs.is_empty(),
        "expected structured ParseError on malformed syntax"
    );
}

#[test]
fn self_hosted_parser_matches_rust_on_rfc0014_sized_primitives() {
    std::thread::Builder::new()
        .name("rfc0014-parser-equiv".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let parser_path = repo_root().join("compiler/parser.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&parser_path)
                .expect("compiler/parser.gr compiles");

            let src = r#"
struct Packet {
    flags: u8
    length: u16
    checksum: u32
    offset: usize
    temp: f32
    nested: Map<String, Set<u8>>
}

query BitPack(r: u8, g: u8, b: u8) -> u32 {
    let mut out: u32 = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
    let mask = 0xFF_00u32 & ~0b0000_1111u32
    let x = 1u8 as u16 + 2u16
    out |= 0xFF00_0000u32
    out &= mask
    out ^= 0b1010_0101u32
    out <<= 1
    out >>= 1
    let f = 1.5f32
    return out
}
"#;
            let rust_ast = parser::parse(src)
                .unwrap_or_else(|e| panic!("Stage 0 Rust parser failed on RFC-0014 snippet:\n{e}"));
            let gr_output = engine
                .eval_statement_op(&compilation, "Parse", &json!({ "source": src }))
                .unwrap_or_else(|e| {
                    panic!("Stage 1 Grapheme Parse failed on RFC-0014 snippet:\n{e}")
                });

            let errors = gr_output["errors"]
                .as_array()
                .expect("ParseOutput.errors array");
            assert!(
                errors.is_empty(),
                "Stage 1 Grapheme parser reported errors on RFC-0014 snippet:\n{errors:#?}"
            );

            let expected_tree = canonicalize_rust_program(&rust_ast);
            let actual_tree = canonicalize_self_hosted_program(&gr_output);
            assert_json_tree_eq("rfc0014.gr", "program", &expected_tree, &actual_tree);
        })
        .expect("spawn rfc0014-parser-equiv thread")
        .join()
        .expect("rfc0014-parser-equiv thread panicked");
}
