use grapheme_artifact::MirFunctionKind;
use serde_json::Value as JsonValue;

#[derive(Debug, Clone)]
pub struct CapabilityCall {
    pub module: Option<String>,
    pub op: String,
    pub capability: String,
    pub arg_count: u16,
    pub args: JsonValue,
    pub step_index: usize,
}

#[derive(Debug, Clone)]
pub enum HostCallError {
    Retryable(String),
    Fatal(String),
}

pub trait CapabilityHost {
    fn call(&mut self, call: &CapabilityCall) -> Result<JsonValue, HostCallError>;

    /// A Grapheme `call` is entering `name`. Store tasks use this to make a
    /// called mutation one transaction (RFC-0007 F.3).
    fn enter_call(&mut self, _name: &str, _kind: &MirFunctionKind) {}

    /// That call returned. `failed` is true when the callee did not succeed.
    /// A store task commits a called mutation's applies here, once.
    fn leave_call(&mut self, _name: &str, _failed: bool) -> Result<(), HostCallError> {
        Ok(())
    }

    /// Policy or the capability allow-list refused this call before dispatch.
    /// Store tasks record a `failed` effect receipt (RFC-0007 F.4).
    fn refuse_call(&mut self, _module: Option<&str>, _op: &str, _args: &JsonValue, _message: &str) {
    }
}

/// Configured behavior for a capability inside a `test` block.
#[derive(Debug, Clone)]
pub enum MockRule {
    Return(JsonValue),
    Fail(String),
    Deny,
}

/// One intercepted capability call recorded by [`MockingCapabilityHost`].
#[derive(Debug, Clone)]
pub struct RecordedCall {
    pub module: Option<String>,
    pub op: String,
    pub capability: String,
    pub args: JsonValue,
}

/// Capability host wrapper that intercepts mocked/denied capabilities and
/// records all observed capability invocations for `called(...)` assertions.
pub struct MockingCapabilityHost<'a, H: CapabilityHost + ?Sized> {
    inner: &'a mut H,
    rules: Vec<(String, Option<String>, MockRule)>,
    calls: std::sync::Arc<std::sync::Mutex<Vec<RecordedCall>>>,
}

impl<'a, H: CapabilityHost + ?Sized> MockingCapabilityHost<'a, H> {
    pub fn new(
        inner: &'a mut H,
        rules: Vec<(String, Option<String>, MockRule)>,
        calls: std::sync::Arc<std::sync::Mutex<Vec<RecordedCall>>>,
    ) -> Self {
        Self {
            inner,
            rules,
            calls,
        }
    }

    fn find_rule(&self, module: Option<&str>, op: &str) -> Option<&MockRule> {
        let module = module?;
        // Prefer exact module.op rule over module-wide rule (latest wins).
        for (m, o, rule) in self.rules.iter().rev() {
            if m == module && o.as_deref() == Some(op) {
                return Some(rule);
            }
        }
        for (m, o, rule) in self.rules.iter().rev() {
            if m == module && o.is_none() {
                return Some(rule);
            }
        }
        None
    }
}

impl<H: CapabilityHost + ?Sized> CapabilityHost for MockingCapabilityHost<'_, H> {
    fn call(&mut self, call: &CapabilityCall) -> Result<JsonValue, HostCallError> {
        if let Ok(mut log) = self.calls.lock() {
            log.push(RecordedCall {
                module: call.module.clone(),
                op: call.op.clone(),
                capability: call.capability.clone(),
                args: call.args.clone(),
            });
        }
        if let Some(rule) = self.find_rule(call.module.as_deref(), &call.op) {
            return match rule {
                MockRule::Return(val) => Ok(val.clone()),
                MockRule::Fail(msg) => Err(HostCallError::Fatal(msg.clone())),
                MockRule::Deny => Err(HostCallError::Fatal(format!(
                    "capability '{}' denied by test",
                    call.capability
                ))),
            };
        }
        self.inner.call(call)
    }

    fn enter_call(&mut self, name: &str, kind: &MirFunctionKind) {
        self.inner.enter_call(name, kind);
    }

    fn leave_call(&mut self, name: &str, failed: bool) -> Result<(), HostCallError> {
        self.inner.leave_call(name, failed)
    }

    fn refuse_call(&mut self, module: Option<&str>, op: &str, args: &JsonValue, message: &str) {
        self.inner.refuse_call(module, op, args, message);
    }
}
