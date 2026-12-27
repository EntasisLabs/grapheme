use std::path::{Component, Path, PathBuf};

use serde_json::Value as JsonValue;

use crate::error::RuntimeError;
use crate::module_registry::ResolvedModuleCall;

#[derive(Debug, Clone, Default)]
pub struct PolicyGuard {
    pub allowed_http_domains: Vec<String>,
    pub allowed_tcp_targets: Vec<String>,
    pub allowed_smtp_domains: Vec<String>,
    pub allowed_secret_names: Vec<String>,
    pub allowed_sql_connections: Vec<String>,
    pub allowed_surreal_connections: Vec<String>,
    /// Allowlist of environment variable names or prefix wildcards (`*`, `LOKI_*`)
    /// permitted for `env.*`. Empty means `env.*` is denied (fail-closed).
    pub allowed_env_vars: Vec<String>,
    /// Optional project root used to resolve relative paths in `check_fs_read`
    /// and `check_fs_watch`.
    pub project_root: Option<PathBuf>,
    /// Bind address allowlist for `net.http_serve` (e.g. `127.0.0.1:*`, `localhost:4173`).
    /// Empty means `net.listen` is denied (fail-closed).
    pub allowed_listen_addrs: Vec<String>,
    /// Canonical/normalized directory roots permitted for host `fs.*` and `io.*` reads.
    /// Empty means `fs.read` / `io.read` is denied (fail-closed).
    pub allowed_fs_read_roots: Vec<PathBuf>,
    /// Canonical/normalized directory roots permitted for host `fs.write_*` and `io.*` writes.
    /// Empty means `fs.write` / `io.write` is denied (fail-closed).
    pub allowed_fs_write_roots: Vec<PathBuf>,
    /// Canonical/normalized directory roots permitted for host `fs.watch`.
    /// Empty means `fs.watch` is denied (fail-closed).
    pub allowed_fs_watch_roots: Vec<PathBuf>,
    /// Whether `runtime.compile` / `runtime.eval_store` host primitives are permitted.
    pub allow_compiler_compile: bool,
    /// Whether executing a `kind = "native"` capability binary is permitted.
    pub allow_native_exec: bool,
    /// Allowlist of `db.read` scopes (`Billing.claims`, `Billing.*`, `*`).
    /// Empty means relational reads are denied (fail-closed).
    pub allowed_db_read: Vec<String>,
    /// Allowlist of `db.write` scopes (`Billing.claims`, `Billing.*`, `*`).
    /// Empty means relational writes are denied (fail-closed).
    pub allowed_db_write: Vec<String>,
    /// Capabilities mocked in a test harness (`(module, optional_op)`).
    /// Calls matching an entry skip host policy checks because they are
    /// intercepted by `MockingCapabilityHost` and never perform real I/O.
    #[doc(hidden)]
    pub mocked_ops: Vec<(String, Option<String>)>,
}

impl PolicyGuard {
    /// Construct a fail-closed `PolicyGuard` from capability grant strings
    /// (e.g. `net.listen:127.0.0.1:*`, `fs.read:./`, `fs.write:./out`,
    /// `fs.watch:./routes`, `env:LOKI_*`, `compiler.compile`, `exec.native`).
    pub fn from_grants(project_root: &Path, grants: &[String]) -> Self {
        let mut guard = Self {
            project_root: Some(canonicalize_or_normalize(project_root)),
            ..Self::default()
        };
        for raw in grants {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "net.listen" {
                guard.allowed_listen_addrs.push("127.0.0.1:*".to_string());
                guard.allowed_listen_addrs.push("localhost:*".to_string());
            } else if let Some(pattern) = trimmed.strip_prefix("net.listen:") {
                let pattern = pattern.trim();
                if !pattern.is_empty() {
                    guard.allowed_listen_addrs.push(pattern.to_string());
                }
            } else if trimmed == "fs.read" || trimmed == "io.read" {
                guard
                    .allowed_fs_read_roots
                    .push(resolve_grant_root(project_root, "."));
            } else if let Some(root) = trimmed
                .strip_prefix("fs.read:")
                .or_else(|| trimmed.strip_prefix("io.read:"))
            {
                let root = root.trim();
                if !root.is_empty() {
                    guard
                        .allowed_fs_read_roots
                        .push(resolve_grant_root(project_root, root));
                }
            } else if trimmed == "fs.write" || trimmed == "io.write" {
                guard
                    .allowed_fs_write_roots
                    .push(resolve_grant_root(project_root, "."));
            } else if let Some(root) = trimmed
                .strip_prefix("fs.write:")
                .or_else(|| trimmed.strip_prefix("io.write:"))
            {
                let root = root.trim();
                if !root.is_empty() {
                    guard
                        .allowed_fs_write_roots
                        .push(resolve_grant_root(project_root, root));
                }
            } else if trimmed == "fs.watch" {
                guard
                    .allowed_fs_watch_roots
                    .push(resolve_grant_root(project_root, "."));
            } else if let Some(root) = trimmed.strip_prefix("fs.watch:") {
                let root = root.trim();
                if !root.is_empty() {
                    guard
                        .allowed_fs_watch_roots
                        .push(resolve_grant_root(project_root, root));
                }
            } else if trimmed == "env" || trimmed == "env:*" {
                guard.allowed_env_vars.push("*".to_string());
            } else if let Some(pattern) = trimmed.strip_prefix("env:") {
                let pattern = pattern.trim();
                if !pattern.is_empty() {
                    guard.allowed_env_vars.push(pattern.to_string());
                }
            } else if trimmed == "compiler.compile" || trimmed.starts_with("compiler.compile:") {
                guard.allow_compiler_compile = true;
            } else if trimmed == "exec.native" || trimmed.starts_with("exec.native:") {
                guard.allow_native_exec = true;
            } else if let Some(domain) = trimmed.strip_prefix("http:") {
                let domain = domain.trim();
                if !domain.is_empty() {
                    guard.allowed_http_domains.push(domain.to_string());
                }
            } else if let Some(target) = trimmed.strip_prefix("tcp:") {
                let target = target.trim();
                if !target.is_empty() {
                    guard.allowed_tcp_targets.push(target.to_string());
                }
            } else if trimmed == "db.read" || trimmed == "db.read:*" {
                guard.allowed_db_read.push("*".to_string());
            } else if let Some(scope) = trimmed.strip_prefix("db.read:") {
                let scope = scope.trim();
                if !scope.is_empty() {
                    guard.allowed_db_read.push(scope.to_string());
                }
            } else if trimmed == "db.write" || trimmed == "db.write:*" {
                guard.allowed_db_write.push("*".to_string());
            } else if let Some(scope) = trimmed.strip_prefix("db.write:") {
                let scope = scope.trim();
                if !scope.is_empty() {
                    guard.allowed_db_write.push(scope.to_string());
                }
            }
        }
        guard
    }

    pub fn check(&self, call: &ResolvedModuleCall, args: &JsonValue) -> Result<(), RuntimeError> {
        if self.mocked_ops.iter().any(|(m, op)| {
            m == call.module_id.as_str() && op.as_deref().is_none_or(|o| o == call.op.as_str())
        }) {
            return Ok(());
        }
        match (call.module_id.as_str(), call.op.as_str()) {
            ("http", _) => self.check_http(args),
            ("tcp", "connect") => self.check_tcp(args),
            ("smtp", "send_mail") | ("email", "smtp") | ("email", "gmail") => self.check_smtp(args),
            ("secrets", "get_secret_handle") | ("secrets", "sign_request") => {
                self.check_secrets(args)
            }
            ("sql", _) => self.check_sql(args),
            ("surreal", _) => self.check_surreal(args),
            ("env", "get" | "require" | "has") => {
                let name = args
                    .get("name")
                    .or_else(|| args.get("__input"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RuntimeError::RuntimeError("policy: missing env name arg".to_string())
                    })?;
                self.check_env_var(name)
            }
            ("env", "list") => {
                let prefix = args.get("prefix").and_then(|v| v.as_str());
                self.check_env_list(prefix)
            }
            ("io", "read_text" | "exists" | "stat") => {
                let path = args
                    .get("path")
                    .or_else(|| args.get("__input"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RuntimeError::RuntimeError("policy: missing io path arg".to_string())
                    })?;
                self.check_io_read(Path::new(path)).map(|_| ())
            }
            ("io", "list_dir") => {
                let path = args
                    .get("path")
                    .or_else(|| args.get("__input"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(".");
                self.check_io_read(Path::new(path)).map(|_| ())
            }
            ("io", "write_text" | "append_text" | "mkdir" | "remove") => {
                let path = args
                    .get("path")
                    .or_else(|| args.get("__input"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RuntimeError::RuntimeError("policy: missing io write path arg".to_string())
                    })?;
                self.check_io_write(Path::new(path)).map(|_| ())
            }
            ("net", "http_serve") => {
                let bind = args.get("bind").and_then(|v| v.as_str()).ok_or_else(|| {
                    RuntimeError::RuntimeError(
                        "policy: missing net.http_serve bind arg".to_string(),
                    )
                })?;
                self.check_listen(bind)
            }
            ("fs", "read_file" | "read_base64" | "list_dir" | "stat") => {
                let path = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                    RuntimeError::RuntimeError("policy: missing fs path arg".to_string())
                })?;
                if path.starts_with("package:") {
                    return Ok(());
                }
                self.check_fs_read(Path::new(path)).map(|_| ())
            }
            ("fs", "write_file" | "write_base64") => {
                let path = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                    RuntimeError::RuntimeError("policy: missing fs write path arg".to_string())
                })?;
                self.check_fs_write(Path::new(path)).map(|_| ())
            }
            ("fs", "watch") => {
                let path = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                    RuntimeError::RuntimeError("policy: missing fs.watch path arg".to_string())
                })?;
                self.check_fs_watch(Path::new(path)).map(|_| ())
            }
            ("compiler", "compile" | "eval_store" | "invoke_action")
            | ("runtime", "compile" | "eval_store") => self.check_compiler_compile(),
            _ => Ok(()),
        }
    }

    /// Verify that `bind_addr` (e.g. `127.0.0.1:4173`) is allowed by `allowed_listen_addrs`.
    pub fn check_listen(&self, bind_addr: &str) -> Result<(), RuntimeError> {
        if self.allowed_listen_addrs.is_empty() {
            return Err(RuntimeError::RuntimeError(
                "policy: net.listen is denied (no allowed listen addresses configured)".to_string(),
            ));
        }

        let trimmed = bind_addr.trim();
        let (host, port) = split_host_port(trimmed).ok_or_else(|| {
            RuntimeError::RuntimeError(format!(
                "policy: invalid listen address '{trimmed}' (expected host:port)"
            ))
        })?;
        if port.parse::<u16>().is_err() {
            return Err(RuntimeError::RuntimeError(format!(
                "policy: invalid listen port '{port}' in '{trimmed}'"
            )));
        }

        for pattern in &self.allowed_listen_addrs {
            if listen_pattern_matches(pattern.trim(), host, port) {
                return Ok(());
            }
        }

        Err(RuntimeError::RuntimeError(format!(
            "policy: listen address '{trimmed}' is not allowed (allowed: {})",
            self.allowed_listen_addrs.join(", ")
        )))
    }

    /// Verify that `path` stays inside one of `allowed_fs_read_roots`.
    pub fn check_fs_read(&self, path: &Path) -> Result<PathBuf, RuntimeError> {
        let candidate = if path.is_relative()
            && let Some(root) = self.project_root.as_ref()
        {
            root.join(path)
        } else {
            path.to_path_buf()
        };
        check_path_under_roots(&candidate, &self.allowed_fs_read_roots, "fs.read")
    }

    /// Verify that `path` stays inside one of `allowed_fs_write_roots`.
    pub fn check_fs_write(&self, path: &Path) -> Result<PathBuf, RuntimeError> {
        let candidate = if path.is_relative()
            && let Some(root) = self.project_root.as_ref()
        {
            root.join(path)
        } else {
            path.to_path_buf()
        };
        check_path_under_roots(&candidate, &self.allowed_fs_write_roots, "fs.write")
    }

    /// Verify that an `io.*` read path stays inside one of `allowed_fs_read_roots`.
    /// Relative paths resolve against process cwd (matching `std::fs`).
    pub fn check_io_read(&self, path: &Path) -> Result<PathBuf, RuntimeError> {
        check_path_under_roots(path, &self.allowed_fs_read_roots, "io.read")
    }

    /// Verify that an `io.*` write path stays inside one of `allowed_fs_write_roots`.
    /// Relative paths resolve against process cwd (matching `std::fs`).
    pub fn check_io_write(&self, path: &Path) -> Result<PathBuf, RuntimeError> {
        check_path_under_roots(path, &self.allowed_fs_write_roots, "io.write")
    }

    /// Verify that reading environment variable `name` is permitted by `allowed_env_vars`.
    pub fn check_env_var(&self, name: &str) -> Result<(), RuntimeError> {
        if self.allowed_env_vars.is_empty() {
            return Err(RuntimeError::RuntimeError(
                "policy: env module is disabled (no allowed env vars configured)".to_string(),
            ));
        }
        for pattern in &self.allowed_env_vars {
            let pat = pattern.trim();
            if pat == "*" || pat == name {
                return Ok(());
            }
            if let Some(prefix) = pat.strip_suffix('*')
                && name.starts_with(prefix)
            {
                return Ok(());
            }
        }
        Err(RuntimeError::RuntimeError(format!(
            "policy: env var '{name}' is not allowed"
        )))
    }

    /// Verify that listing environment variables (optionally under `prefix`) is permitted.
    pub fn check_env_list(&self, prefix: Option<&str>) -> Result<(), RuntimeError> {
        if self.allowed_env_vars.is_empty() {
            return Err(RuntimeError::RuntimeError(
                "policy: env module is disabled (no allowed env vars configured)".to_string(),
            ));
        }
        if self.allowed_env_vars.iter().any(|p| p.trim() == "*") {
            return Ok(());
        }
        if let Some(req_prefix) = prefix.filter(|s| !s.is_empty()) {
            for pattern in &self.allowed_env_vars {
                let pat = pattern.trim();
                if let Some(pat_prefix) = pat.strip_suffix('*')
                    && req_prefix.starts_with(pat_prefix)
                {
                    return Ok(());
                }
            }
        }
        Err(RuntimeError::RuntimeError(
            "policy: env.list is denied (requires '*' or matching prefix allowlist)".to_string(),
        ))
    }

    /// Verify that `path` stays inside one of `allowed_fs_watch_roots`.
    pub fn check_fs_watch(&self, path: &Path) -> Result<PathBuf, RuntimeError> {
        let candidate = if path.is_relative()
            && let Some(root) = self.project_root.as_ref()
        {
            root.join(path)
        } else {
            path.to_path_buf()
        };
        check_path_under_roots(&candidate, &self.allowed_fs_watch_roots, "fs.watch")
    }

    /// Verify that `compiler.compile` has been granted.
    pub fn check_compiler_compile(&self) -> Result<(), RuntimeError> {
        if self.allow_compiler_compile {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeError(
                "policy: compiler.compile is denied (grant 'compiler.compile' in grapheme.toml)"
                    .to_string(),
            ))
        }
    }

    /// Verify that a relational read of `database.table` is granted.
    pub fn check_db_read(&self, database: &str, table: &str) -> Result<(), RuntimeError> {
        check_db_scope(&self.allowed_db_read, "db.read", database, table)
    }

    /// Verify that a relational write of `database.table` is granted.
    pub fn check_db_write(&self, database: &str, table: &str) -> Result<(), RuntimeError> {
        check_db_scope(&self.allowed_db_write, "db.write", database, table)
    }

    /// Verify that executing a native capability binary has been granted.
    pub fn check_native_exec(&self) -> Result<(), RuntimeError> {
        if self.allow_native_exec {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeError(
                "policy: exec.native is denied (grant 'exec.native' in grapheme.toml)".to_string(),
            ))
        }
    }

    fn check_sql(&self, args: &JsonValue) -> Result<(), RuntimeError> {
        if self.allowed_sql_connections.is_empty() {
            return Err(RuntimeError::RuntimeError(
                "policy: sql module is disabled (no allowed sql connections configured)"
                    .to_string(),
            ));
        }

        let connection = args
            .get("connection")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                RuntimeError::RuntimeError("policy: missing sql connection arg".to_string())
            })?;

        if self.allowed_sql_connections.iter().any(|c| c == connection) {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeError(format!(
                "policy: sql connection '{}' is not allowed",
                connection
            )))
        }
    }

    fn check_surreal(&self, args: &JsonValue) -> Result<(), RuntimeError> {
        if self.allowed_surreal_connections.is_empty() {
            return Err(RuntimeError::RuntimeError(
                "policy: surreal module is disabled (no allowed surreal connections configured)"
                    .to_string(),
            ));
        }

        let connection = args
            .get("connection")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                RuntimeError::RuntimeError("policy: missing surreal connection arg".to_string())
            })?;

        if self
            .allowed_surreal_connections
            .iter()
            .any(|c| c == connection)
        {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeError(format!(
                "policy: surreal connection '{}' is not allowed",
                connection
            )))
        }
    }

    fn check_http(&self, args: &JsonValue) -> Result<(), RuntimeError> {
        if self.allowed_http_domains.is_empty() {
            return Ok(());
        }

        let url = args.get("url").and_then(|v| v.as_str()).ok_or_else(|| {
            RuntimeError::RuntimeError("policy: missing http url arg".to_string())
        })?;
        let host = extract_host(url).ok_or_else(|| {
            RuntimeError::RuntimeError(format!("policy: invalid http url '{url}'"))
        })?;

        if self.allowed_http_domains.iter().any(|d| d == &host) {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeError(format!(
                "policy: http domain '{}' is not allowed",
                host
            )))
        }
    }

    fn check_tcp(&self, args: &JsonValue) -> Result<(), RuntimeError> {
        if self.allowed_tcp_targets.is_empty() {
            return Ok(());
        }

        let target = args.get("target").and_then(|v| v.as_str()).ok_or_else(|| {
            RuntimeError::RuntimeError("policy: missing tcp target arg".to_string())
        })?;

        if self.allowed_tcp_targets.iter().any(|t| t == target) {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeError(format!(
                "policy: tcp target '{}' is not allowed",
                target
            )))
        }
    }

    fn check_smtp(&self, args: &JsonValue) -> Result<(), RuntimeError> {
        if self.allowed_smtp_domains.is_empty() {
            return Ok(());
        }

        let to = args
            .get("to")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RuntimeError::RuntimeError("policy: missing smtp to arg".to_string()))?;
        let domain = to
            .split('@')
            .nth(1)
            .ok_or_else(|| {
                RuntimeError::RuntimeError(format!("policy: invalid smtp recipient '{to}'"))
            })?
            .to_string();

        if self.allowed_smtp_domains.iter().any(|d| d == &domain) {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeError(format!(
                "policy: smtp domain '{}' is not allowed",
                domain
            )))
        }
    }

    fn check_secrets(&self, args: &JsonValue) -> Result<(), RuntimeError> {
        if self.allowed_secret_names.is_empty() {
            return Ok(());
        }

        let name = args
            .get("name")
            .or_else(|| args.get("secret"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                RuntimeError::RuntimeError("policy: missing secrets name arg".to_string())
            })?;

        if self.allowed_secret_names.iter().any(|s| s == name) {
            Ok(())
        } else {
            Err(RuntimeError::RuntimeError(format!(
                "policy: secret '{}' is not allowed",
                name
            )))
        }
    }
}

fn check_db_scope(
    allowed: &[String],
    grant_name: &str,
    database: &str,
    table: &str,
) -> Result<(), RuntimeError> {
    if allowed.is_empty() {
        return Err(RuntimeError::RuntimeError(format!(
            "policy: {grant_name} is denied (no allowed {grant_name} scopes configured)"
        )));
    }
    let qualified = format!("{database}.{table}");
    let db_wildcard = format!("{database}.*");
    for pattern in allowed {
        let pat = pattern.trim();
        if pat == "*" || pat == qualified || pat == db_wildcard || pat == database {
            return Ok(());
        }
        if let Some(prefix) = pat.strip_suffix(".*")
            && prefix == database
        {
            return Ok(());
        }
    }
    Err(RuntimeError::RuntimeError(format!(
        "policy: {grant_name}:{qualified} is not allowed"
    )))
}

fn extract_host(url: &str) -> Option<String> {
    let after_scheme = if let Some((_, rest)) = url.split_once("://") {
        rest
    } else {
        url
    };

    let host_port = after_scheme.split('/').next()?;
    let host = host_port.split(':').next()?.trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

fn split_host_port(addr: &str) -> Option<(&str, &str)> {
    if let Some(rest) = addr.strip_prefix('[') {
        let (host, after) = rest.split_once("]:")?;
        if host.is_empty() || after.is_empty() {
            return None;
        }
        return Some((host, after));
    }
    let (host, port) = addr.rsplit_once(':')?;
    if host.is_empty() || port.is_empty() {
        return None;
    }
    Some((host, port))
}

fn listen_pattern_matches(pattern: &str, host: &str, port: &str) -> bool {
    let Some((pat_host, pat_port)) = split_host_port(pattern) else {
        return false;
    };
    let host_ok = pat_host == "*" || pat_host.eq_ignore_ascii_case(host);
    let port_ok = pat_port == "*" || pat_port == port;
    host_ok && port_ok
}

fn resolve_grant_root(project_root: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root.join(path)
    };
    canonicalize_or_normalize(&joined)
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    canonicalize_or_normalize_depth(path, 0)
}

fn canonicalize_or_normalize_depth(path: &Path, depth: u8) -> PathBuf {
    #[cfg(not(target_arch = "wasm32"))]
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        #[cfg(not(target_arch = "wasm32"))]
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        #[cfg(target_arch = "wasm32")]
        let cwd = PathBuf::from("/");
        cwd.join(path)
    };
    let mut resolved = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => {
                resolved.push(other.as_os_str());
                #[cfg(not(target_arch = "wasm32"))]
                if depth < 32
                    && let Ok(meta) = std::fs::symlink_metadata(&resolved)
                    && meta.file_type().is_symlink()
                    && let Ok(link_target) = std::fs::read_link(&resolved)
                {
                    let base = resolved.parent().unwrap_or_else(|| Path::new("/"));
                    let next = if link_target.is_absolute() {
                        link_target
                    } else {
                        base.join(link_target)
                    };
                    resolved = canonicalize_or_normalize_depth(&next, depth + 1);
                }
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut anc = resolved.as_path();
        while let Some(parent) = anc.parent() {
            if let Ok(canon_parent) = std::fs::canonicalize(parent)
                && let Ok(tail) = resolved.strip_prefix(parent)
            {
                return canon_parent.join(tail);
            }
            anc = parent;
        }
    }
    resolved
}

fn check_path_under_roots(
    path: &Path,
    allowed_roots: &[PathBuf],
    grant_name: &str,
) -> Result<PathBuf, RuntimeError> {
    if allowed_roots.is_empty() {
        return Err(RuntimeError::RuntimeError(format!(
            "policy: {grant_name} is denied (no allowed roots configured)"
        )));
    }
    let resolved = canonicalize_or_normalize(path);
    for root in allowed_roots {
        let canon_root = canonicalize_or_normalize(root);
        if resolved.starts_with(&canon_root) {
            return Ok(resolved);
        }
    }
    Err(RuntimeError::RuntimeError(format!(
        "policy: {grant_name} denied for '{}' (outside allowed roots)",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module_manifest::ModuleAbi;
    use crate::module_registry::ResolvedModuleCall;
    use serde_json::json;

    #[test]
    fn sql_calls_are_denied_when_no_allowed_connections_configured() {
        let guard = PolicyGuard::default();
        let call = ResolvedModuleCall {
            module_id: "sql".to_string(),
            op: "query".to_string(),
            abi: ModuleAbi::MirV1,
            wasm_path: None,
            generation_id: None,
            content_hash: None,
        };

        let err = guard
            .check(&call, &json!({"connection": "local", "sql": "select 1"}))
            .expect_err("sql should be denied by default");
        assert!(err.to_string().contains("sql module is disabled"));
    }

    #[test]
    fn sql_calls_allowlisted_connection_is_permitted() {
        let guard = PolicyGuard {
            allowed_sql_connections: vec!["local".to_string()],
            ..PolicyGuard::default()
        };
        let call = ResolvedModuleCall {
            module_id: "sql".to_string(),
            op: "query".to_string(),
            abi: ModuleAbi::MirV1,
            wasm_path: None,
            generation_id: None,
            content_hash: None,
        };

        guard
            .check(&call, &json!({"connection": "local", "sql": "select 1"}))
            .expect("allowlisted sql connection should pass");
    }

    #[test]
    fn surreal_calls_are_denied_when_no_allowed_connections_configured() {
        let guard = PolicyGuard::default();
        let call = ResolvedModuleCall {
            module_id: "surreal".to_string(),
            op: "query".to_string(),
            abi: ModuleAbi::MirV1,
            wasm_path: None,
            generation_id: None,
            content_hash: None,
        };

        let err = guard
            .check(
                &call,
                &json!({"connection": "local", "query": "return true;"}),
            )
            .expect_err("surreal should be denied by default");
        assert!(err.to_string().contains("surreal module is disabled"));
    }

    #[test]
    fn surreal_calls_allowlisted_connection_is_permitted() {
        let guard = PolicyGuard {
            allowed_surreal_connections: vec!["local".to_string()],
            ..PolicyGuard::default()
        };
        let call = ResolvedModuleCall {
            module_id: "surreal".to_string(),
            op: "query".to_string(),
            abi: ModuleAbi::MirV1,
            wasm_path: None,
            generation_id: None,
            content_hash: None,
        };

        guard
            .check(
                &call,
                &json!({"connection": "local", "query": "return true;"}),
            )
            .expect("allowlisted surreal connection should pass");
    }

    #[test]
    fn mount_grants_fail_closed_and_enforce_scope() {
        let default_guard = PolicyGuard::default();
        assert!(default_guard.check_listen("127.0.0.1:4173").is_err());
        assert!(default_guard.check_fs_read(Path::new("/tmp")).is_err());
        assert!(default_guard.check_fs_write(Path::new("/tmp/a")).is_err());
        assert!(default_guard.check_fs_watch(Path::new("/tmp")).is_err());
        assert!(default_guard.check_compiler_compile().is_err());
        assert!(default_guard.check_native_exec().is_err());

        let root = std::env::temp_dir().join("grapheme_policy_mount_test");
        let guard = PolicyGuard::from_grants(
            &root,
            &[
                "net.listen:127.0.0.1:*".to_string(),
                "fs.read:./".to_string(),
                "fs.write:./out".to_string(),
                "fs.watch:./routes".to_string(),
                "compiler.compile".to_string(),
            ],
        );

        assert!(guard.check_listen("127.0.0.1:4173").is_ok());
        assert!(guard.check_listen("127.0.0.1:0").is_ok());
        assert!(guard.check_listen("0.0.0.0:4173").is_err());
        assert!(guard.check_fs_read(&root.join("routes/index.gr")).is_ok());
        assert!(guard.check_fs_read(&root.join("../etc/passwd")).is_err());
        assert!(
            guard
                .check_fs_write(&root.join("out/docs/index.html"))
                .is_ok()
        );
        assert!(guard.check_fs_write(&root.join("routes/index.gr")).is_err());
        assert!(
            guard
                .check_fs_write(&root.join("out/../escape.txt"))
                .is_err()
        );
        assert!(guard.check_fs_watch(&root.join("routes")).is_ok());
        assert!(guard.check_fs_watch(&root.join("public")).is_err());
        assert!(guard.check_compiler_compile().is_ok());
        assert!(guard.check_native_exec().is_err());
    }

    #[test]
    fn env_and_io_fail_closed_and_enforce_allowlists() {
        let default_guard = PolicyGuard::default();
        assert!(default_guard.check_env_var("PATH").is_err());
        assert!(default_guard.check_env_list(None).is_err());
        assert!(default_guard.check_io_read(Path::new("/tmp")).is_err());
        assert!(default_guard.check_io_write(Path::new("/tmp/a")).is_err());

        let root = std::env::temp_dir().join("grapheme_policy_env_io_test");
        let guard = PolicyGuard::from_grants(
            &root,
            &[
                "env:LOKI_*".to_string(),
                "env:APP_ENV".to_string(),
                "io.read:./".to_string(),
                "io.write:./out".to_string(),
            ],
        );

        assert!(guard.check_env_var("LOKI_URL").is_ok());
        assert!(guard.check_env_var("APP_ENV").is_ok());
        assert!(guard.check_env_var("AWS_SECRET_ACCESS_KEY").is_err());
        assert!(guard.check_env_list(Some("LOKI_")).is_ok());
        assert!(guard.check_env_list(Some("LOKI_PROD_")).is_ok());
        assert!(guard.check_env_list(Some("AWS_")).is_err());
        assert!(guard.check_env_list(None).is_err());

        assert!(guard.check_io_read(&root.join("data.json")).is_ok());
        assert!(guard.check_io_read(&root.join("../etc/passwd")).is_err());
        assert!(guard.check_io_write(&root.join("out/report.csv")).is_ok());
        assert!(guard.check_io_write(&root.join("data.json")).is_err());
    }

    #[test]
    fn db_read_and_write_fail_closed_and_honor_wildcards() {
        let default_guard = PolicyGuard::default();
        assert!(default_guard.check_db_read("Billing", "claims").is_err());
        assert!(default_guard.check_db_write("Billing", "claims").is_err());

        let root = std::env::temp_dir().join("grapheme_policy_db_test");
        let guard = PolicyGuard::from_grants(
            &root,
            &[
                "db.read:Billing.*".to_string(),
                "db.write:Billing.claims".to_string(),
            ],
        );
        assert!(guard.check_db_read("Billing", "claims").is_ok());
        assert!(guard.check_db_read("Billing", "patients").is_ok());
        assert!(guard.check_db_read("Other", "claims").is_err());
        assert!(guard.check_db_write("Billing", "claims").is_ok());
        assert!(guard.check_db_write("Billing", "patients").is_err());
    }
}
