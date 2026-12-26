//! Embedded RFC-0019 Grapheme standard library sources and `std::` resolution.
//!
//! The reserved import prefix `std::` resolves to these embedded modules so a
//! released CLI or Wasm compiler can load `"std::strings"`, `"std::lists"`,
//! `"std::maps"`, `"std::encode"`, `"std::url"`, `"std::json"`, `"std::http"`,
//! `"std::io"`, `"std::sql"`, `"std::csv"`, `"std::yaml"`, and `"std::html"`
//! without a git checkout, and so a user directory cannot shadow the library.
//!
//! Canonical sources live in repo-root `stdlib/`. This crate vendors a
//! byte-identical copy under `stdlib/` so `cargo package` can ship the files
//! inside the crate tarball.

use crate::error::GraphemeError;
use crate::modules::ResolvedModule;

/// Reserved first-party library import prefix locked by RFC-0019.
pub const STD_IMPORT_PREFIX: &str = "std::";

/// Canonical virtual id prefix for embedded stdlib modules.
pub const STD_CANONICAL_PREFIX: &str = "stdlib/";

struct EmbeddedModule {
    name: &'static str,
    source: &'static str,
}

/// Stage 2, Stage 3, Stage 4, and Stage 6 library modules.
const EMBEDDED_MODULES: &[EmbeddedModule] = &[
    EmbeddedModule {
        name: "strings",
        source: include_str!("../stdlib/strings.gr"),
    },
    EmbeddedModule {
        name: "lists",
        source: include_str!("../stdlib/lists.gr"),
    },
    EmbeddedModule {
        name: "maps",
        source: include_str!("../stdlib/maps.gr"),
    },
    EmbeddedModule {
        name: "encode",
        source: include_str!("../stdlib/encode.gr"),
    },
    EmbeddedModule {
        name: "url",
        source: include_str!("../stdlib/url.gr"),
    },
    EmbeddedModule {
        name: "json",
        source: include_str!("../stdlib/json.gr"),
    },
    EmbeddedModule {
        name: "http",
        source: include_str!("../stdlib/http.gr"),
    },
    EmbeddedModule {
        name: "io",
        source: include_str!("../stdlib/io.gr"),
    },
    EmbeddedModule {
        name: "sql",
        source: include_str!("../stdlib/sql.gr"),
    },
    EmbeddedModule {
        name: "csv",
        source: include_str!("../stdlib/csv.gr"),
    },
    EmbeddedModule {
        name: "yaml",
        source: include_str!("../stdlib/yaml.gr"),
    },
    EmbeddedModule {
        name: "html",
        source: include_str!("../stdlib/html.gr"),
    },
];

/// Returns true when `path` uses the reserved `std::` library prefix.
pub fn is_stdlib_import_path(path: &str) -> bool {
    path.starts_with(STD_IMPORT_PREFIX)
}

/// Embedded `(module_name, source)` pairs shipped with the compiler.
pub fn embedded_stdlib_modules() -> Vec<(&'static str, &'static str)> {
    EMBEDDED_MODULES
        .iter()
        .map(|module| (module.name, module.source))
        .collect()
}

/// Resolve a `"std::..."` specifier to an embedded library module.
///
/// Accepts only `std::<name>` where `<name>` is a single identifier
/// (`[A-Za-z_][A-Za-z0-9_]*`). Path separators, `..`, extra `::` segments, and
/// `.gr` suffixes are rejected so library imports cannot escape the embedded
/// tree.
pub fn resolve_stdlib_module(specifier: &str) -> Result<ResolvedModule, GraphemeError> {
    let Some(name) = stdlib_module_name(specifier)? else {
        return Err(GraphemeError::type_error(format!(
            "cannot resolve import '{specifier}': not a stdlib specifier"
        )));
    };

    for module in EMBEDDED_MODULES {
        if module.name == name {
            return Ok(ResolvedModule {
                canonical_id: format!("{STD_CANONICAL_PREFIX}{name}.gr"),
                source: module.source.to_string(),
            });
        }
    }

    Err(GraphemeError::type_error(format!(
        "unknown stdlib module '{specifier}'"
    )))
}

/// Parse and validate a `std::` specifier, returning the module name.
///
/// `Ok(None)` means the specifier is not a stdlib import. Invalid `std::`
/// forms (traversal, empty name, extra segments) return a type error.
pub fn stdlib_module_name(specifier: &str) -> Result<Option<&str>, GraphemeError> {
    let Some(rest) = specifier.strip_prefix(STD_IMPORT_PREFIX) else {
        return Ok(None);
    };

    if rest.is_empty() {
        return Err(GraphemeError::type_error(
            "invalid stdlib import 'std::': expected a module name such as 'std::strings'"
                .to_string(),
        ));
    }

    if rest.contains('/')
        || rest.contains('\\')
        || rest.contains("..")
        || rest.contains("::")
        || rest.contains('.')
        || rest.contains('\0')
    {
        return Err(GraphemeError::type_error(format!(
            "invalid stdlib import '{specifier}': path traversal and nested paths are not allowed"
        )));
    }

    if !is_stdlib_module_ident(rest) {
        return Err(GraphemeError::type_error(format!(
            "invalid stdlib import '{specifier}': module name must be an identifier"
        )));
    }

    Ok(Some(rest))
}

fn is_stdlib_module_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_embedded_strings_module() {
        let resolved = resolve_stdlib_module("std::strings").expect("std::strings");
        assert_eq!(resolved.canonical_id, "stdlib/strings.gr");
        assert!(resolved.source.contains("query StartsWith"));
        assert!(resolved.source.contains("query Split"));
        assert!(resolved.source.contains("query Trim"));
        assert!(resolved.source.contains("ASCII-only"));
        assert!(resolved.source.contains("ch == ' '"));
    }

    #[test]
    fn resolves_embedded_lists_and_maps_modules() {
        let lists = resolve_stdlib_module("std::lists").expect("std::lists");
        assert_eq!(lists.canonical_id, "stdlib/lists.gr");
        assert!(lists.source.contains("query First<T>"));
        assert!(lists.source.contains("query Unique<T: Eq>"));

        let maps = resolve_stdlib_module("std::maps").expect("std::maps");
        assert_eq!(maps.canonical_id, "stdlib/maps.gr");
        assert!(maps.source.contains("struct Entry<K, V>"));
        assert!(maps.source.contains("query Merge<K: Key, V>"));
    }

    #[test]
    fn resolves_embedded_encode_url_and_json_modules() {
        let encode = resolve_stdlib_module("std::encode").expect("std::encode");
        assert_eq!(encode.canonical_id, "stdlib/encode.gr");
        assert!(encode.source.contains("query HexEncode"));
        assert!(encode.source.contains("query Base64Decode"));
        assert!(!encode.source.contains("query Sha256"));
        assert!(!encode.source.contains("query HmacSha256"));

        let url = resolve_stdlib_module("std::url").expect("std::url");
        assert_eq!(url.canonical_id, "stdlib/url.gr");
        assert!(url.source.contains("query QueryParse"));
        assert!(url.source.contains("struct ParsedUrl"));

        let json = resolve_stdlib_module("std::json").expect("std::json");
        assert_eq!(json.canonical_id, "stdlib/json.gr");
        assert!(json.source.contains("enum JsonValue"));
        assert!(json.source.contains("query Parse"));
        assert!(json.source.contains("query Stringify"));
    }

    #[test]
    fn resolves_embedded_http_io_and_sql_modules() {
        let http = resolve_stdlib_module("std::http").expect("std::http");
        assert_eq!(http.canonical_id, "stdlib/http.gr");
        assert!(http.source.contains("query Get"));
        assert!(http.source.contains("http.get"));
        assert!(http.source.contains("grapheme/http"));

        let io = resolve_stdlib_module("std::io").expect("std::io");
        assert_eq!(io.canonical_id, "stdlib/io.gr");
        assert!(io.source.contains("query ReadText"));
        assert!(io.source.contains("io.read_text"));
        assert!(io.source.contains("grapheme/io"));

        let sql = resolve_stdlib_module("std::sql").expect("std::sql");
        assert_eq!(sql.canonical_id, "stdlib/sql.gr");
        assert!(sql.source.contains("query Query"));
        assert!(sql.source.contains("sql.query"));
        assert!(sql.source.contains("grapheme/sql"));
    }

    #[test]
    fn resolves_embedded_csv_yaml_and_html_modules() {
        let csv = resolve_stdlib_module("std::csv").expect("std::csv");
        assert_eq!(csv.canonical_id, "stdlib/csv.gr");
        assert!(csv.source.contains("query Parse"));
        assert!(csv.source.contains("query ToList"));
        assert!(csv.source.contains("query StringifyMaps"));

        let yaml = resolve_stdlib_module("std::yaml").expect("std::yaml");
        assert_eq!(yaml.canonical_id, "stdlib/yaml.gr");
        assert!(yaml.source.contains("enum YamlValue"));
        assert!(yaml.source.contains("query Parse"));
        assert!(yaml.source.contains("query Stringify"));

        let html = resolve_stdlib_module("std::html").expect("std::html");
        assert_eq!(html.canonical_id, "stdlib/html.gr");
        assert!(html.source.contains("query Escape"));
        assert!(html.source.contains("query Unescape"));
        assert!(html.source.contains("query Select"));
        assert!(html.source.contains("query ToMd"));
    }

    #[test]
    fn rejects_unknown_stdlib_module() {
        let err = resolve_stdlib_module("std::regex").expect_err("regex is not a stdlib module");
        assert!(
            err.to_string()
                .contains("unknown stdlib module 'std::regex'"),
            "{err}"
        );
    }

    #[test]
    fn rejects_path_traversal_and_nested_stdlib_specifiers() {
        for specifier in [
            "std::../strings",
            "std::strings/../maps",
            "std::foo/bar",
            "std::strings.gr",
            "std::",
            "std::strings::extra",
        ] {
            let err = resolve_stdlib_module(specifier).expect_err(specifier);
            let msg = err.to_string();
            assert!(
                msg.contains("invalid stdlib import") || msg.contains("unknown stdlib module"),
                "{specifier}: {msg}"
            );
        }
    }
}
