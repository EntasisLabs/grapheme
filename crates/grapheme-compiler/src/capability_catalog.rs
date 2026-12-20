//! Data-only external capability signature catalog.
//!
//! Mounted capabilities (`.gr`, `.wasm`, or hybrid bundles) declare their
//! exported module ops, arg types, and effects in a JSON document (either
//! directly or inside a `grapheme.capability/v1` manifest). The compiler checks
//! calls to those modules against this catalog without knowing anything about
//! the capability's domain or implementation.

use std::collections::BTreeMap;

use grapheme_signatures::{ArgType, SignatureEffect};
use serde_json::Value as JsonValue;

use crate::error::CompilerError;

/// Schema identifier for a full capability mount manifest.
pub const CAPABILITY_MANIFEST_SCHEMA: &str = "grapheme.capability/v1";

/// One argument accepted by an externally mounted capability operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityArgSpec {
    /// Named parameter as written in `.gr` (`op(name: value)`).
    pub name: String,
    /// Expected JSON scalar/container type.
    pub ty: ArgType,
    /// Whether omitting this argument is a compile-time error.
    pub required: bool,
}

/// One operation exported by an externally mounted capability module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityOpSpec {
    /// Operation name within the module (`redirect` for `serve.redirect`).
    pub op: String,
    /// Effect classification used for capability gating and audit receipts.
    pub effect: SignatureEffect,
    /// Declared named arguments.
    pub args: Vec<CapabilityArgSpec>,
    /// Optional input schema identifier.
    pub input_schema_ref: Option<String>,
    /// Optional output schema identifier.
    pub output_schema_ref: Option<String>,
}

/// One module namespace declared by an external capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityModuleSpec {
    /// Lowercased module identifier (e.g. `serve`, `browser`).
    pub module_id: String,
    /// Operations exported under `module_id`.
    pub ops: Vec<CapabilityOpSpec>,
}

/// Merged collection of externally mounted capability module signatures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityCatalog {
    modules: BTreeMap<String, CapabilityModuleSpec>,
}

impl CapabilityCatalog {
    /// An empty catalog (only built-in `grapheme-signatures` modules apply).
    pub fn empty() -> Self {
        Self::default()
    }

    /// True when no external modules are registered.
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    /// Parse external module signatures from JSON.
    ///
    /// Accepts either:
    /// - A `grapheme.capability/v1` mount manifest with `compiler.modules`, or
    /// - A standalone `{ "modules": [ ... ] }` signature catalog document.
    pub fn parse(raw: &str) -> Result<Self, CompilerError> {
        let doc: JsonValue = serde_json::from_str(raw).map_err(|err| {
            CompilerError::type_error(format!("invalid capability catalog JSON: {err}"))
        })?;
        Self::from_json_value(&doc)
    }

    /// Parse external module signatures from a parsed JSON document.
    pub fn from_json_value(doc: &JsonValue) -> Result<Self, CompilerError> {
        let obj = doc.as_object().ok_or_else(|| {
            CompilerError::type_error("capability catalog document must be a JSON object")
        })?;

        if let Some(schema) = obj.get("$schema").and_then(JsonValue::as_str)
            && schema != CAPABILITY_MANIFEST_SCHEMA
        {
            return Err(CompilerError::type_error(format!(
                "unsupported capability manifest schema '{schema}'; expected '{CAPABILITY_MANIFEST_SCHEMA}'"
            )));
        }

        let modules_val = if let Some(compiler) = obj.get("compiler") {
            let compiler_obj = compiler.as_object().ok_or_else(|| {
                CompilerError::type_error("capability manifest 'compiler' field must be an object")
            })?;
            match compiler_obj.get("modules") {
                Some(modules) => modules,
                None => return Ok(Self::empty()),
            }
        } else if let Some(modules) = obj.get("modules") {
            modules
        } else {
            return Ok(Self::empty());
        };

        let modules_arr = modules_val.as_array().ok_or_else(|| {
            CompilerError::type_error("capability catalog 'modules' must be an array")
        })?;

        let mut catalog = Self::empty();
        for (mod_idx, mod_val) in modules_arr.iter().enumerate() {
            let spec = parse_module_spec(mod_val, mod_idx)?;
            catalog.insert_module(spec)?;
        }
        Ok(catalog)
    }

    /// Register one external module. Rejects conflicting duplicate module ids.
    pub fn insert_module(&mut self, mut spec: CapabilityModuleSpec) -> Result<(), CompilerError> {
        spec.module_id = spec.module_id.trim().to_ascii_lowercase();
        if spec.module_id.is_empty() {
            return Err(CompilerError::type_error(
                "capability module_id cannot be empty",
            ));
        }
        if let Some(existing) = self.modules.get(&spec.module_id) {
            if existing == &spec {
                return Ok(());
            }
            return Err(CompilerError::type_error(format!(
                "conflicting capability module registration for '{}'",
                spec.module_id
            )));
        }
        self.modules.insert(spec.module_id.clone(), spec);
        Ok(())
    }

    /// Merge another catalog into `self`, failing closed on conflicting module ids.
    pub fn merge(&mut self, other: &Self) -> Result<(), CompilerError> {
        for spec in other.modules.values() {
            self.insert_module(spec.clone())?;
        }
        Ok(())
    }

    /// Whether `module` is declared in this catalog.
    pub fn has_module(&self, module: &str) -> bool {
        self.modules.contains_key(&module.to_ascii_lowercase())
    }

    /// Look up `module.op` in this catalog.
    pub fn find_op(&self, module: &str, op: &str) -> Option<&CapabilityOpSpec> {
        self.modules
            .get(&module.to_ascii_lowercase())?
            .ops
            .iter()
            .find(|entry| entry.op == op)
    }

    /// Iterate over all registered external modules in deterministic order.
    pub fn modules(&self) -> impl Iterator<Item = &CapabilityModuleSpec> {
        self.modules.values()
    }
}

fn parse_module_spec(value: &JsonValue, idx: usize) -> Result<CapabilityModuleSpec, CompilerError> {
    let obj = value.as_object().ok_or_else(|| {
        CompilerError::type_error(format!(
            "capability catalog modules[{idx}] must be an object"
        ))
    })?;
    let module_id = obj
        .get("module_id")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CompilerError::type_error(format!(
                "capability catalog modules[{idx}] requires non-empty string 'module_id'"
            ))
        })?
        .to_ascii_lowercase();

    let ops_arr = obj
        .get("ops")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| {
            CompilerError::type_error(format!(
                "capability module '{module_id}' requires array 'ops'"
            ))
        })?;

    let mut ops = Vec::with_capacity(ops_arr.len());
    for (op_idx, op_val) in ops_arr.iter().enumerate() {
        let op_spec = parse_op_spec(&module_id, op_val, op_idx)?;
        if ops
            .iter()
            .any(|existing: &CapabilityOpSpec| existing.op == op_spec.op)
        {
            return Err(CompilerError::type_error(format!(
                "capability module '{module_id}' declares duplicate op '{}'",
                op_spec.op
            )));
        }
        ops.push(op_spec);
    }

    Ok(CapabilityModuleSpec { module_id, ops })
}

fn parse_op_spec(
    module_id: &str,
    value: &JsonValue,
    idx: usize,
) -> Result<CapabilityOpSpec, CompilerError> {
    let obj = value.as_object().ok_or_else(|| {
        CompilerError::type_error(format!(
            "capability module '{module_id}' ops[{idx}] must be an object"
        ))
    })?;
    let op = obj
        .get("op")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CompilerError::type_error(format!(
                "capability module '{module_id}' ops[{idx}] requires non-empty string 'op'"
            ))
        })?
        .to_string();

    let effect_raw = obj
        .get("effect")
        .and_then(JsonValue::as_str)
        .unwrap_or("io");
    let effect = parse_effect(effect_raw).ok_or_else(|| {
        CompilerError::type_error(format!(
            "capability op '{module_id}.{op}' has unsupported effect '{effect_raw}' (expected pure, network, io, state, secrets, or control)"
        ))
    })?;

    let mut args = Vec::new();
    if let Some(args_val) = obj.get("args") {
        let args_arr = args_val.as_array().ok_or_else(|| {
            CompilerError::type_error(format!(
                "capability op '{module_id}.{op}' field 'args' must be an array"
            ))
        })?;
        for (arg_idx, arg_val) in args_arr.iter().enumerate() {
            let arg_spec = parse_arg_spec(module_id, &op, arg_val, arg_idx)?;
            if args
                .iter()
                .any(|existing: &CapabilityArgSpec| existing.name == arg_spec.name)
            {
                return Err(CompilerError::type_error(format!(
                    "capability op '{module_id}.{op}' declares duplicate arg '{}'",
                    arg_spec.name
                )));
            }
            args.push(arg_spec);
        }
    }

    let input_schema_ref = obj
        .get("input_schema_ref")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    let output_schema_ref = obj
        .get("output_schema_ref")
        .and_then(JsonValue::as_str)
        .map(str::to_string);

    Ok(CapabilityOpSpec {
        op,
        effect,
        args,
        input_schema_ref,
        output_schema_ref,
    })
}

fn parse_arg_spec(
    module_id: &str,
    op: &str,
    value: &JsonValue,
    idx: usize,
) -> Result<CapabilityArgSpec, CompilerError> {
    let obj = value.as_object().ok_or_else(|| {
        CompilerError::type_error(format!(
            "capability op '{module_id}.{op}' args[{idx}] must be an object"
        ))
    })?;
    let name = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CompilerError::type_error(format!(
                "capability op '{module_id}.{op}' args[{idx}] requires non-empty string 'name'"
            ))
        })?
        .to_string();
    let ty_raw = obj.get("type").and_then(JsonValue::as_str).unwrap_or("Any");
    let ty = parse_arg_type(ty_raw).ok_or_else(|| {
        CompilerError::type_error(format!(
            "capability op '{module_id}.{op}' arg '{name}' has unsupported type '{ty_raw}'"
        ))
    })?;
    let required = obj
        .get("required")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    Ok(CapabilityArgSpec { name, ty, required })
}

fn parse_effect(raw: &str) -> Option<SignatureEffect> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pure" => Some(SignatureEffect::Pure),
        "network" => Some(SignatureEffect::Network),
        "io" => Some(SignatureEffect::Io),
        "state" => Some(SignatureEffect::State),
        "secrets" => Some(SignatureEffect::Secrets),
        "control" => Some(SignatureEffect::Control),
        _ => None,
    }
}

fn parse_arg_type(raw: &str) -> Option<ArgType> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "string" | "text" => Some(ArgType::String),
        "number" | "int" | "float" => Some(ArgType::Number),
        "bool" | "boolean" => Some(ArgType::Boolean),
        "object" | "record" => Some(ArgType::Object),
        "array" | "list" => Some(ArgType::Array),
        "any" => Some(ArgType::Any),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompileOptions, Compiler, CompilerOptions};

    const SERVE_MANIFEST: &str = r#"{
      "$schema": "grapheme.capability/v1",
      "id": "serve",
      "version": "0.1.0",
      "compiler": {
        "modules": [
          {
            "module_id": "serve",
            "ops": [
              {
                "op": "redirect",
                "effect": "control",
                "args": [
                  { "name": "to", "type": "String", "required": true },
                  { "name": "status", "type": "Int", "required": false }
                ]
              }
            ]
          }
        ]
      }
    }"#;

    #[test]
    fn compiler_typechecks_mounted_capability_ops_and_rejects_bad_calls() {
        let catalog = CapabilityCatalog::parse(SERVE_MANIFEST).expect("parse manifest");
        let opts = || CompilerOptions {
            compile_options: CompileOptions {
                capability_catalog: catalog.clone(),
                ..CompileOptions::default()
            },
            ..CompilerOptions::default()
        };

        // Valid call compiles.
        let ok_src = r#"
query Go {
  serve.redirect(to: "/docs/why-grapheme", status: 302)
}
"#;
        Compiler::compile_source(ok_src, opts()).expect("valid mounted op compiles");

        // Unknown op on mounted module fails.
        let unknown_op = r#"
query Go {
  serve.not_a_real_op(to: "/docs")
}
"#;
        let err = Compiler::compile_source(unknown_op, opts())
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown op 'serve.not_a_real_op'"), "{err}");

        // Missing required arg fails.
        let missing_arg = r#"
query Go {
  serve.redirect(status: 302)
}
"#;
        let err = Compiler::compile_source(missing_arg, opts())
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing required arg 'to'"), "{err}");

        // Wrong arg type fails.
        let wrong_type = r#"
query Go {
  serve.redirect(to: 42)
}
"#;
        let err = Compiler::compile_source(wrong_type, opts())
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected string, got number"), "{err}");

        // Unknown arg fails.
        let extra_arg = r#"
query Go {
  serve.redirect(to: "/docs", bogus: true)
}
"#;
        let err = Compiler::compile_source(extra_arg, opts())
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown arg 'bogus'"), "{err}");
    }
}
