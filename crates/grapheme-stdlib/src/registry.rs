use crate::{
    core, encode, env as env_mod, io as io_mod, json as json_mod, regex as regex_mod, time,
    url as url_mod,
};
use serde_json::Value as JsonValue;

#[cfg(any(feature = "http", feature = "net", feature = "web"))]
use serde_json::json;

#[cfg(feature = "transforms")]
use crate::{csv, html, yaml};
#[cfg(feature = "http")]
use crate::http;
#[cfg(feature = "web")]
use crate::{research, web};
#[cfg(feature = "net")]
use crate::{smtp, tcp};
#[cfg(feature = "email")]
use crate::email;
#[cfg(feature = "sql")]
use crate::sql;
#[cfg(feature = "surreal")]
use crate::surreal;

struct RegisteredModule {
    module_id: &'static str,
    handler: fn(&str, &JsonValue) -> Option<JsonValue>,
}

struct RegisteredOp {
    op: &'static str,
    handler: fn(&JsonValue) -> JsonValue,
}

const REGISTERED_MODULES: &[RegisteredModule] = &[
    RegisteredModule {
        module_id: "core",
        handler: dispatch_core,
    },
    RegisteredModule {
        module_id: "io",
        handler: dispatch_io,
    },
    RegisteredModule {
        module_id: "env",
        handler: dispatch_env,
    },
    RegisteredModule {
        module_id: "json",
        handler: dispatch_json,
    },
    RegisteredModule {
        module_id: "time",
        handler: dispatch_time,
    },
    RegisteredModule {
        module_id: "url",
        handler: dispatch_url,
    },
    RegisteredModule {
        module_id: "encode",
        handler: dispatch_encode,
    },
    RegisteredModule {
        module_id: "regex",
        handler: dispatch_regex,
    },
    #[cfg(feature = "transforms")]
    RegisteredModule {
        module_id: "html",
        handler: dispatch_html,
    },
    #[cfg(feature = "transforms")]
    RegisteredModule {
        module_id: "csv",
        handler: dispatch_csv,
    },
    #[cfg(feature = "transforms")]
    RegisteredModule {
        module_id: "yaml",
        handler: dispatch_yaml,
    },
    #[cfg(feature = "http")]
    RegisteredModule {
        module_id: "http",
        handler: dispatch_http,
    },
    #[cfg(feature = "web")]
    RegisteredModule {
        module_id: "web",
        handler: dispatch_web,
    },
    #[cfg(feature = "web")]
    RegisteredModule {
        module_id: "websearch",
        handler: dispatch_websearch,
    },
    #[cfg(feature = "net")]
    RegisteredModule {
        module_id: "tcp",
        handler: dispatch_tcp,
    },
    #[cfg(feature = "net")]
    RegisteredModule {
        module_id: "smtp",
        handler: dispatch_smtp,
    },
    #[cfg(feature = "email")]
    RegisteredModule {
        module_id: "email",
        handler: dispatch_email,
    },
    #[cfg(feature = "sql")]
    RegisteredModule {
        module_id: "sql",
        handler: dispatch_sql,
    },
    #[cfg(feature = "surreal")]
    RegisteredModule {
        module_id: "surreal",
        handler: dispatch_surreal,
    },
];

const CORE_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "echo",
        handler: core::echo,
    },
    RegisteredOp {
        op: "tap",
        handler: core::tap,
    },
    RegisteredOp {
        op: "value",
        handler: core::value,
    },
    RegisteredOp {
        op: "assert",
        handler: core::assert_op,
    },
    RegisteredOp {
        op: "pack_state_data",
        handler: core::pack_state_data,
    },
    RegisteredOp {
        op: "get_state",
        handler: core::get_state,
    },
    RegisteredOp {
        op: "get_data",
        handler: core::get_data,
    },
    RegisteredOp {
        op: "apply_lane",
        handler: core::apply_lane,
    },
    RegisteredOp {
        op: "map",
        handler: core::map,
    },
    RegisteredOp {
        op: "flat_map",
        handler: core::flat_map,
    },
    RegisteredOp {
        op: "filter",
        handler: core::filter,
    },
    RegisteredOp {
        op: "find",
        handler: core::find,
    },
    RegisteredOp {
        op: "reduce",
        handler: core::reduce,
    },
    RegisteredOp {
        op: "group_by",
        handler: core::group_by,
    },
    RegisteredOp {
        op: "merge",
        handler: core::merge,
    },
    RegisteredOp {
        op: "pick",
        handler: core::pick,
    },
    RegisteredOp {
        op: "validate_schema",
        handler: core::validate_schema,
    },
    RegisteredOp {
        op: "add",
        handler: core::add,
    },
    RegisteredOp {
        op: "sub",
        handler: core::sub,
    },
    RegisteredOp {
        op: "inc",
        handler: core::inc,
    },
    RegisteredOp {
        op: "dec",
        handler: core::dec,
    },
    RegisteredOp {
        op: "eq",
        handler: core::eq,
    },
    RegisteredOp {
        op: "lt",
        handler: core::lt,
    },
    RegisteredOp {
        op: "gt",
        handler: core::gt,
    },
    RegisteredOp {
        op: "gte",
        handler: core::gte,
    },
    RegisteredOp {
        op: "lte",
        handler: core::lte,
    },
    RegisteredOp {
        op: "inc_field",
        handler: core::inc_field,
    },
    RegisteredOp {
        op: "dec_field",
        handler: core::dec_field,
    },
    RegisteredOp {
        op: "set_fields",
        handler: core::set_fields,
    },
    RegisteredOp {
        op: "split",
        handler: core::split,
    },
    RegisteredOp {
        op: "join",
        handler: core::join,
    },
    RegisteredOp {
        op: "replace",
        handler: core::replace,
    },
    RegisteredOp {
        op: "trim",
        handler: core::trim,
    },
    RegisteredOp {
        op: "lower",
        handler: core::lower,
    },
    RegisteredOp {
        op: "upper",
        handler: core::upper,
    },
    RegisteredOp {
        op: "contains",
        handler: core::contains,
    },
    RegisteredOp {
        op: "get_path",
        handler: core::get_path,
    },
    RegisteredOp {
        op: "set_path",
        handler: core::set_path,
    },
    RegisteredOp {
        op: "has_path",
        handler: core::has_path,
    },
    RegisteredOp {
        op: "mul",
        handler: core::mul,
    },
    RegisteredOp {
        op: "div",
        handler: core::div,
    },
    RegisteredOp {
        op: "mod",
        handler: core::modulo,
    },
    RegisteredOp {
        op: "abs",
        handler: core::abs,
    },
    RegisteredOp {
        op: "round",
        handler: core::round,
    },
    RegisteredOp {
        op: "floor",
        handler: core::floor,
    },
    RegisteredOp {
        op: "ceil",
        handler: core::ceil,
    },
    RegisteredOp {
        op: "min",
        handler: core::min,
    },
    RegisteredOp {
        op: "max",
        handler: core::max,
    },
    RegisteredOp {
        op: "clamp",
        handler: core::clamp,
    },
    RegisteredOp {
        op: "neq",
        handler: core::neq,
    },
    RegisteredOp {
        op: "len",
        handler: core::len,
    },
    RegisteredOp {
        op: "first",
        handler: core::first,
    },
    RegisteredOp {
        op: "last",
        handler: core::last,
    },
    RegisteredOp {
        op: "slice",
        handler: core::slice,
    },
    RegisteredOp {
        op: "take",
        handler: core::take,
    },
    RegisteredOp {
        op: "skip",
        handler: core::skip,
    },
    RegisteredOp {
        op: "reverse",
        handler: core::reverse,
    },
    RegisteredOp {
        op: "sort_by",
        handler: core::sort_by,
    },
    RegisteredOp {
        op: "unique",
        handler: core::unique,
    },
    RegisteredOp {
        op: "flatten",
        handler: core::flatten,
    },
    RegisteredOp {
        op: "concat",
        handler: core::concat,
    },
    RegisteredOp {
        op: "keys",
        handler: core::keys,
    },
    RegisteredOp {
        op: "values",
        handler: core::values,
    },
    RegisteredOp {
        op: "entries",
        handler: core::entries,
    },
    RegisteredOp {
        op: "omit",
        handler: core::omit,
    },
    RegisteredOp {
        op: "coalesce",
        handler: core::coalesce,
    },
    RegisteredOp {
        op: "starts_with",
        handler: core::starts_with,
    },
    RegisteredOp {
        op: "ends_with",
        handler: core::ends_with,
    },
    RegisteredOp {
        op: "lines",
        handler: core::lines,
    },
    RegisteredOp {
        op: "pad_start",
        handler: core::pad_start,
    },
    RegisteredOp {
        op: "pad_end",
        handler: core::pad_end,
    },
    RegisteredOp {
        op: "to_string",
        handler: core::to_string,
    },
    RegisteredOp {
        op: "to_number",
        handler: core::to_number,
    },
    RegisteredOp {
        op: "to_int",
        handler: core::to_int,
    },
    RegisteredOp {
        op: "to_bool",
        handler: core::to_bool,
    },
    RegisteredOp {
        op: "type_of",
        handler: core::type_of,
    },
    RegisteredOp {
        op: "uuid",
        handler: core::uuid,
    },
];

const JSON_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "parse",
        handler: json_mod::parse,
    },
    RegisteredOp {
        op: "stringify",
        handler: json_mod::stringify,
    },
];

const TIME_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "now",
        handler: time::now,
    },
    RegisteredOp {
        op: "unix",
        handler: time::unix,
    },
    RegisteredOp {
        op: "parse",
        handler: time::parse,
    },
    RegisteredOp {
        op: "format",
        handler: time::format,
    },
    RegisteredOp {
        op: "add",
        handler: time::add,
    },
    RegisteredOp {
        op: "diff",
        handler: time::diff,
    },
    RegisteredOp {
        op: "sleep",
        handler: time::sleep,
    },
];

const REGEX_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "test",
        handler: regex_mod::test,
    },
    RegisteredOp {
        op: "find",
        handler: regex_mod::find,
    },
    RegisteredOp {
        op: "find_all",
        handler: regex_mod::find_all,
    },
    RegisteredOp {
        op: "replace",
        handler: regex_mod::replace,
    },
    RegisteredOp {
        op: "split",
        handler: regex_mod::split,
    },
];

const URL_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "encode",
        handler: url_mod::encode,
    },
    RegisteredOp {
        op: "decode",
        handler: url_mod::decode,
    },
    RegisteredOp {
        op: "query_stringify",
        handler: url_mod::query_stringify,
    },
    RegisteredOp {
        op: "query_parse",
        handler: url_mod::query_parse,
    },
    RegisteredOp {
        op: "build",
        handler: url_mod::build,
    },
    RegisteredOp {
        op: "parse",
        handler: url_mod::parse,
    },
];

const ENCODE_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "base64",
        handler: encode::base64,
    },
    RegisteredOp {
        op: "base64_decode",
        handler: encode::base64_decode,
    },
    RegisteredOp {
        op: "hex",
        handler: encode::hex,
    },
    RegisteredOp {
        op: "hex_decode",
        handler: encode::hex_decode,
    },
    RegisteredOp {
        op: "sha256",
        handler: encode::sha256,
    },
    RegisteredOp {
        op: "hmac_sha256",
        handler: encode::hmac_sha256,
    },
];

const IO_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "read_text",
        handler: io_mod::read_text,
    },
    RegisteredOp {
        op: "write_text",
        handler: io_mod::write_text,
    },
    RegisteredOp {
        op: "append_text",
        handler: io_mod::append_text,
    },
    RegisteredOp {
        op: "list_dir",
        handler: io_mod::list_dir,
    },
    RegisteredOp {
        op: "exists",
        handler: io_mod::exists,
    },
    RegisteredOp {
        op: "stat",
        handler: io_mod::stat,
    },
    RegisteredOp {
        op: "mkdir",
        handler: io_mod::mkdir,
    },
    RegisteredOp {
        op: "remove",
        handler: io_mod::remove,
    },
];

const ENV_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "get",
        handler: env_mod::get,
    },
    RegisteredOp {
        op: "require",
        handler: env_mod::require,
    },
    RegisteredOp {
        op: "has",
        handler: env_mod::has,
    },
    RegisteredOp {
        op: "list",
        handler: env_mod::list,
    },
];

#[cfg(feature = "transforms")]
const CSV_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "to_list",
        handler: csv::to_list,
    },
    RegisteredOp {
        op: "stringify",
        handler: csv::stringify,
    },
];

#[cfg(feature = "transforms")]
const YAML_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "to_json",
        handler: yaml::to_json,
    },
    RegisteredOp {
        op: "stringify",
        handler: yaml::stringify,
    },
];

#[cfg(feature = "transforms")]
const HTML_OPS: &[RegisteredOp] = &[
    RegisteredOp {
        op: "to_md",
        handler: html::to_md,
    },
    RegisteredOp {
        op: "clean_text",
        handler: html::clean_text,
    },
    RegisteredOp {
        op: "select",
        handler: html::select,
    },
];

const EXPLICIT_UNSUPPORTED_SIGNATURE_OPS: &[(&str, &str)] = &[];

pub fn dispatch(module: &str, op: &str, args: &JsonValue) -> Option<JsonValue> {
    REGISTERED_MODULES
        .iter()
        .find(|m| m.module_id == module)
        .and_then(|m| (m.handler)(op, args))
        .or_else(|| dispatch_capability(module, op, args))
}

/// Returns true iff `(module, op)` is a pure, non-effectful stdlib transform
/// safe to execute inside `core.map(op: "module.op")` without bypassing `PolicyGuard`.
pub fn is_pure_mappable_op(module: &str, op: &str) -> bool {
    match module {
        "core" => op != "map" && CORE_OPS.iter().any(|entry| entry.op == op),
        "json" => JSON_OPS.iter().any(|entry| entry.op == op),
        "url" => URL_OPS.iter().any(|entry| entry.op == op),
        "encode" => ENCODE_OPS.iter().any(|entry| entry.op == op),
        "regex" => REGEX_OPS.iter().any(|entry| entry.op == op),
        "time" => matches!(op, "parse" | "format" | "add" | "diff"),
        #[cfg(feature = "transforms")]
        "html" => HTML_OPS.iter().any(|entry| entry.op == op),
        #[cfg(feature = "transforms")]
        "csv" => CSV_OPS.iter().any(|entry| entry.op == op),
        #[cfg(feature = "transforms")]
        "yaml" => YAML_OPS.iter().any(|entry| entry.op == op),
        _ => false,
    }
}

pub(crate) fn dispatch_pure(module: &str, op: &str, args: &JsonValue) -> Result<JsonValue, String> {
    if module == "core" && op == "map" {
        return Err("core.map cannot recursively invoke 'core.map'".to_string());
    }
    if !is_pure_mappable_op(module, op) {
        if is_registered_op(module, op) {
            return Err(format!(
                "core.map op '{module}.{op}' is not pure; use an iterator @loop for effectful operations"
            ));
        }
        return Err(format!("core.map unknown op '{module}.{op}'"));
    }
    dispatch(module, op, args)
        .ok_or_else(|| format!("core.map op '{module}.{op}' is not available in this build"))
}

pub fn is_registered_op(module: &str, op: &str) -> bool {
    match module {
        "core" => CORE_OPS.iter().any(|entry| entry.op == op),
        "io" => IO_OPS.iter().any(|entry| entry.op == op),
        "env" => ENV_OPS.iter().any(|entry| entry.op == op),
        "json" => JSON_OPS.iter().any(|entry| entry.op == op),
        "time" => TIME_OPS.iter().any(|entry| entry.op == op),
        "url" => URL_OPS.iter().any(|entry| entry.op == op),
        "encode" => ENCODE_OPS.iter().any(|entry| entry.op == op),
        "regex" => REGEX_OPS.iter().any(|entry| entry.op == op),
        #[cfg(feature = "transforms")]
        "html" => HTML_OPS.iter().any(|entry| entry.op == op),
        #[cfg(feature = "transforms")]
        "csv" => CSV_OPS.iter().any(|entry| entry.op == op),
        #[cfg(feature = "transforms")]
        "yaml" => YAML_OPS.iter().any(|entry| entry.op == op),
        #[cfg(feature = "http")]
        "http" => matches!(
            op,
            "get" | "post" | "put" | "patch" | "delete" | "head" | "request"
        ),
        #[cfg(feature = "web")]
        "web" => matches!(
            op,
            "duckduckgo" | "google" | "xaviv" | "tavily" | "brave" | "providers" | "capabilities"
        ),
        #[cfg(feature = "web")]
        "websearch" => matches!(op, "search" | "research_materials" | "research_report"),
        #[cfg(feature = "net")]
        "tcp" => matches!(op, "connect" | "send" | "receive"),
        #[cfg(feature = "net")]
        "smtp" => matches!(op, "send_mail"),
        #[cfg(feature = "email")]
        "email" => matches!(op, "smtp" | "gmail" | "providers" | "capabilities"),
        #[cfg(feature = "sql")]
        "sql" => matches!(op, "query" | "execute" | "transaction" | "health"),
        #[cfg(feature = "surreal")]
        "surreal" => matches!(
            op,
            "query" | "select" | "create" | "update" | "delete" | "health"
        ),
        #[cfg(feature = "data")]
        "data" => matches!(
            op,
            "read_csv" | "filter" | "group_by" | "aggregate" | "to_json" | "schema"
        ),
        #[cfg(feature = "pdf")]
        "pdf" => matches!(op, "generate" | "extract_text"),
        #[cfg(feature = "image")]
        "image" => matches!(op, "resize" | "convert" | "metadata"),
        #[cfg(feature = "plot")]
        "plot" => matches!(op, "line" | "bar" | "scatter"),
        #[cfg(feature = "media")]
        "media" => matches!(op, "probe" | "transcode"),
        _ => false,
    }
}

pub fn registered_ops_for_module(module: &str) -> Vec<&'static str> {
    match module {
        "core" => CORE_OPS.iter().map(|entry| entry.op).collect(),
        "io" => IO_OPS.iter().map(|entry| entry.op).collect(),
        "env" => ENV_OPS.iter().map(|entry| entry.op).collect(),
        "json" => JSON_OPS.iter().map(|entry| entry.op).collect(),
        "time" => TIME_OPS.iter().map(|entry| entry.op).collect(),
        "url" => URL_OPS.iter().map(|entry| entry.op).collect(),
        "encode" => ENCODE_OPS.iter().map(|entry| entry.op).collect(),
        "regex" => REGEX_OPS.iter().map(|entry| entry.op).collect(),
        #[cfg(feature = "transforms")]
        "html" => HTML_OPS.iter().map(|entry| entry.op).collect(),
        #[cfg(feature = "transforms")]
        "csv" => CSV_OPS.iter().map(|entry| entry.op).collect(),
        #[cfg(feature = "transforms")]
        "yaml" => YAML_OPS.iter().map(|entry| entry.op).collect(),
        #[cfg(feature = "http")]
        "http" => vec!["get", "post", "put", "patch", "delete", "head", "request"],
        #[cfg(feature = "web")]
        "web" => vec![
            "duckduckgo",
            "google",
            "xaviv",
            "tavily",
            "brave",
            "providers",
            "capabilities",
        ],
        #[cfg(feature = "web")]
        "websearch" => vec!["search", "research_materials", "research_report"],
        #[cfg(feature = "net")]
        "tcp" => vec!["connect", "send", "receive"],
        #[cfg(feature = "net")]
        "smtp" => vec!["send_mail"],
        #[cfg(feature = "email")]
        "email" => vec!["smtp", "gmail", "providers", "capabilities"],
        #[cfg(feature = "sql")]
        "sql" => vec!["query", "execute", "transaction", "health"],
        #[cfg(feature = "surreal")]
        "surreal" => vec!["query", "select", "create", "update", "delete", "health"],
        #[cfg(feature = "data")]
        "data" => vec![
            "read_csv", "filter", "group_by", "aggregate", "to_json", "schema",
        ],
        #[cfg(feature = "pdf")]
        "pdf" => vec!["generate", "extract_text"],
        #[cfg(feature = "image")]
        "image" => vec!["resize", "convert", "metadata"],
        #[cfg(feature = "plot")]
        "plot" => vec!["line", "bar", "scatter"],
        #[cfg(feature = "media")]
        "media" => vec!["probe", "transcode"],
        _ => Vec::new(),
    }
}

pub fn is_explicitly_unsupported_signature_op(module: &str, op: &str) -> bool {
    EXPLICIT_UNSUPPORTED_SIGNATURE_OPS
        .iter()
        .any(|(m, o)| *m == module && *o == op)
}

fn dispatch_core(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, CORE_OPS)
}

fn dispatch_io(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, IO_OPS)
}

fn dispatch_env(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, ENV_OPS)
}

#[cfg(feature = "http")]
fn dispatch_http(op: &str, args: &JsonValue) -> Option<JsonValue> {
    match op {
        "get" => Some(http::call("GET", args)),
        "post" => Some(http::call("POST", args)),
        "put" => Some(http::call("PUT", args)),
        "patch" => Some(http::call("PATCH", args)),
        "delete" => Some(http::call("DELETE", args)),
        "head" => Some(http::call("HEAD", args)),
        "request" => Some(http::call("", args)),
        _ => None,
    }
}

#[cfg(feature = "web")]
fn dispatch_web(op: &str, args: &JsonValue) -> Option<JsonValue> {
    match op {
        "duckduckgo" => Some(web::search_provider(args, "duckduckgo")),
        "google" => Some(web::search_provider(args, "google")),
        "xaviv" => Some(web::search_provider(args, "xaviv")),
        "tavily" => Some(web::search_provider(args, "tavily")),
        "brave" => Some(web::search_provider(args, "brave")),
        "providers" => Some(web::providers()),
        "capabilities" => Some(web::capabilities(args)),
        _ => None,
    }
}

#[cfg(feature = "web")]
fn dispatch_websearch(op: &str, args: &JsonValue) -> Option<JsonValue> {
    match op {
        "search" => {
            let req = WebsearchSearchRequest::from_args(args);
            Some(web::search(&req.to_args_json()))
        }
        "research_materials" => {
            let req = ResearchMaterialsRequest::from_args(args);
            Some(research::materials(&req.to_args_json()))
        }
        "research_report" => {
            let req = ResearchReportRequest::from_args(args);
            Some(research::report(&req.to_args_json()))
        }
        _ => None,
    }
}

#[cfg(feature = "net")]
fn dispatch_tcp(op: &str, args: &JsonValue) -> Option<JsonValue> {
    match op {
        "connect" => {
            let req = TcpConnectRequest::from_args(args);
            Some(tcp::connect(&req.target))
        }
        "send" => {
            let req = TcpSendRequest::from_args(args);
            Some(tcp::send(&req.target, &req.data))
        }
        "receive" => {
            let req = TcpReceiveRequest::from_args(args);
            Some(tcp::receive(&req.target, req.max_bytes))
        }
        _ => None,
    }
}

#[cfg(feature = "net")]
fn dispatch_smtp(op: &str, args: &JsonValue) -> Option<JsonValue> {
    match op {
        "send_mail" => Some(smtp::send_mail(args)),
        _ => None,
    }
}

#[cfg(feature = "email")]
fn dispatch_email(op: &str, args: &JsonValue) -> Option<JsonValue> {
    match op {
        "smtp" => Some(email::send_provider(args, "smtp")),
        "gmail" => Some(email::send_provider(args, "gmail")),
        "providers" => Some(email::providers()),
        "capabilities" => Some(email::capabilities(args)),
        _ => None,
    }
}

#[cfg(feature = "sql")]
fn dispatch_sql(op: &str, args: &JsonValue) -> Option<JsonValue> {
    match op {
        "query" => Some(sql::query(args)),
        "execute" => Some(sql::execute(args)),
        "health" => Some(sql::health(args)),
        "transaction" => Some(sql::transaction(args)),
        _ => None,
    }
}

#[cfg(feature = "surreal")]
fn dispatch_surreal(op: &str, args: &JsonValue) -> Option<JsonValue> {
    match op {
        "query" => Some(surreal::query(args)),
        "select" => Some(surreal::select(args)),
        "create" => Some(surreal::create(args)),
        "update" => Some(surreal::update(args)),
        "delete" => Some(surreal::delete(args)),
        "health" => Some(surreal::health(args)),
        _ => None,
    }
}

#[cfg(feature = "transforms")]
fn dispatch_html(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, HTML_OPS)
}

fn dispatch_json(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, JSON_OPS)
}

fn dispatch_time(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, TIME_OPS)
}

fn dispatch_url(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, URL_OPS)
}

fn dispatch_encode(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, ENCODE_OPS)
}

fn dispatch_regex(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, REGEX_OPS)
}

#[cfg(feature = "transforms")]
fn dispatch_csv(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, CSV_OPS)
}

#[cfg(feature = "transforms")]
fn dispatch_yaml(op: &str, args: &JsonValue) -> Option<JsonValue> {
    dispatch_table(op, args, YAML_OPS)
}

fn dispatch_capability(module: &str, op: &str, args: &JsonValue) -> Option<JsonValue> {
    match module {
        #[cfg(feature = "data")]
        "data" => dispatch_data(op, args),
        #[cfg(feature = "pdf")]
        "pdf" => dispatch_pdf(op, args),
        #[cfg(feature = "image")]
        "image" => dispatch_image(op, args),
        #[cfg(feature = "plot")]
        "plot" => dispatch_plot(op, args),
        #[cfg(feature = "media")]
        "media" => dispatch_media(op, args),
        _ => {
            let _ = (op, args);
            None
        }
    }
}

#[cfg(feature = "data")]
fn dispatch_data(op: &str, args: &JsonValue) -> Option<JsonValue> {
    use crate::data;
    match op {
        "read_csv" => Some(data::read_csv(args)),
        "filter" => Some(data::filter(args)),
        "group_by" => Some(data::group_by(args)),
        "aggregate" => Some(data::aggregate(args)),
        "to_json" => Some(data::to_json(args)),
        "schema" => Some(data::schema(args)),
        _ => None,
    }
}

#[cfg(feature = "pdf")]
fn dispatch_pdf(op: &str, args: &JsonValue) -> Option<JsonValue> {
    use crate::pdf;
    match op {
        "generate" => Some(pdf::generate(args)),
        "extract_text" => Some(pdf::extract_text(args)),
        _ => None,
    }
}

#[cfg(feature = "image")]
fn dispatch_image(op: &str, args: &JsonValue) -> Option<JsonValue> {
    use crate::image;
    match op {
        "resize" => Some(image::resize(args)),
        "convert" => Some(image::convert(args)),
        "metadata" => Some(image::metadata(args)),
        _ => None,
    }
}

#[cfg(feature = "plot")]
fn dispatch_plot(op: &str, args: &JsonValue) -> Option<JsonValue> {
    use crate::plot;
    match op {
        "line" => Some(plot::line(args)),
        "bar" => Some(plot::bar(args)),
        "scatter" => Some(plot::scatter(args)),
        _ => None,
    }
}

#[cfg(feature = "media")]
fn dispatch_media(op: &str, args: &JsonValue) -> Option<JsonValue> {
    use crate::media;
    match op {
        "probe" => Some(media::probe(args)),
        "transcode" => Some(media::transcode(args)),
        _ => None,
    }
}

fn dispatch_table(op: &str, args: &JsonValue, ops: &[RegisteredOp]) -> Option<JsonValue> {
    ops.iter()
        .find(|entry| entry.op == op)
        .map(|entry| (entry.handler)(args))
}

#[cfg(feature = "net")]
#[derive(Debug, Clone)]
struct TcpConnectRequest {
    target: String,
}

#[cfg(feature = "net")]
impl TcpConnectRequest {
    fn from_args(args: &JsonValue) -> Self {
        Self {
            target: arg_str_alt(args, &["target", "session"]).unwrap_or_default(),
        }
    }
}

#[cfg(feature = "net")]
#[derive(Debug, Clone)]
struct TcpSendRequest {
    target: String,
    data: String,
}

#[cfg(feature = "net")]
impl TcpSendRequest {
    fn from_args(args: &JsonValue) -> Self {
        let data = arg_str(args, "data")
            .or_else(|| arg_str(args, "text"))
            .unwrap_or_default();

        Self {
            target: arg_str_alt(args, &["target", "session"]).unwrap_or_default(),
            data,
        }
    }
}

#[cfg(feature = "net")]
#[derive(Debug, Clone)]
struct TcpReceiveRequest {
    target: String,
    max_bytes: usize,
}

#[cfg(feature = "net")]
impl TcpReceiveRequest {
    fn from_args(args: &JsonValue) -> Self {
        let max_bytes = args
            .get("max_bytes")
            .and_then(|v| v.as_u64())
            .or_else(|| {
                args.get("__input")
                    .and_then(|v| v.as_object())
                    .and_then(|obj| obj.get("max_bytes"))
                    .and_then(|v| v.as_u64())
            })
            .map(|v| v as usize)
            .unwrap_or(1024);

        Self {
            target: arg_str_alt(args, &["target", "session"]).unwrap_or_default(),
            max_bytes,
        }
    }
}

#[cfg(any(feature = "http", feature = "net", feature = "web"))]
fn arg_str(args: &JsonValue, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            args.get("__input")
                .and_then(|v| v.as_object())
                .and_then(|obj| obj.get(key))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
}

#[cfg(any(feature = "http", feature = "net", feature = "web"))]
fn arg_str_alt(args: &JsonValue, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = arg_str(args, key) {
            return Some(value);
        }
    }
    None
}

#[cfg(feature = "web")]
fn arg_u64(args: &JsonValue, key: &str) -> Option<u64> {
    args.get(key)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .or_else(|| {
            args.get("__input")
                .and_then(|v| v.as_object())
                .and_then(|obj| obj.get(key))
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                })
        })
}

#[cfg(feature = "web")]
fn arg_bool(args: &JsonValue, key: &str) -> Option<bool> {
    args.get(key).and_then(parse_bool_value).or_else(|| {
        args.get("__input")
            .and_then(|v| v.as_object())
            .and_then(|obj| obj.get(key))
            .and_then(parse_bool_value)
    })
}

#[cfg(feature = "web")]
fn parse_bool_value(v: &JsonValue) -> Option<bool> {
    v.as_bool().or_else(|| {
        v.as_str()
            .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Some(true),
                "false" | "0" | "no" | "off" => Some(false),
                _ => None,
            })
    })
}

#[cfg(feature = "web")]
#[derive(Debug, Clone)]
struct WebsearchSearchRequest {
    query: Option<String>,
    provider: Option<String>,
    max_results: Option<u64>,
}

#[cfg(feature = "web")]
impl WebsearchSearchRequest {
    fn from_args(args: &JsonValue) -> Self {
        Self {
            query: arg_str(args, "query").or_else(|| arg_str(args, "text")),
            provider: arg_str(args, "provider"),
            max_results: arg_u64(args, "max_results"),
        }
    }

    fn to_args_json(&self) -> JsonValue {
        let mut out = json!({});
        if let Some(query) = &self.query {
            out["query"] = JsonValue::String(query.clone());
        }
        if let Some(provider) = &self.provider {
            out["provider"] = JsonValue::String(provider.clone());
        }
        if let Some(max_results) = self.max_results {
            out["max_results"] = JsonValue::Number(max_results.into());
        }
        out
    }
}

#[cfg(feature = "web")]
#[derive(Debug, Clone)]
struct ResearchMaterialsRequest {
    query: Option<String>,
    provider: Option<String>,
    max_results: Option<u64>,
    per_source_chars: Option<u64>,
    include_http_body: Option<bool>,
    md_options: Option<JsonValue>,
}

#[cfg(feature = "web")]
impl ResearchMaterialsRequest {
    fn from_args(args: &JsonValue) -> Self {
        Self {
            query: arg_str(args, "query").or_else(|| arg_str(args, "text")),
            provider: arg_str(args, "provider"),
            max_results: arg_u64(args, "max_results"),
            per_source_chars: arg_u64(args, "per_source_chars"),
            include_http_body: arg_bool(args, "include_http_body"),
            md_options: args.get("md_options").cloned().or_else(|| {
                args.get("__input")
                    .and_then(|v| v.as_object())
                    .and_then(|obj| obj.get("md_options").cloned())
            }),
        }
    }

    fn to_args_json(&self) -> JsonValue {
        let mut out = json!({});
        if let Some(query) = &self.query {
            out["query"] = JsonValue::String(query.clone());
        }
        if let Some(provider) = &self.provider {
            out["provider"] = JsonValue::String(provider.clone());
        }
        if let Some(max_results) = self.max_results {
            out["max_results"] = JsonValue::Number(max_results.into());
        }
        if let Some(per_source_chars) = self.per_source_chars {
            out["per_source_chars"] = JsonValue::Number(per_source_chars.into());
        }
        if let Some(include_http_body) = self.include_http_body {
            out["include_http_body"] = JsonValue::Bool(include_http_body);
        }
        if let Some(md_options) = &self.md_options {
            out["md_options"] = md_options.clone();
        }
        out
    }
}

#[cfg(feature = "web")]
#[derive(Debug, Clone)]
struct ResearchReportRequest {
    query: Option<String>,
    provider: Option<String>,
    max_results: Option<u64>,
    per_source_chars: Option<u64>,
    report_chars: Option<u64>,
    include_http_body: Option<bool>,
    md_options: Option<JsonValue>,
}

#[cfg(feature = "web")]
impl ResearchReportRequest {
    fn from_args(args: &JsonValue) -> Self {
        Self {
            query: arg_str(args, "query").or_else(|| arg_str(args, "text")),
            provider: arg_str(args, "provider"),
            max_results: arg_u64(args, "max_results"),
            per_source_chars: arg_u64(args, "per_source_chars"),
            report_chars: arg_u64(args, "report_chars"),
            include_http_body: arg_bool(args, "include_http_body"),
            md_options: args.get("md_options").cloned().or_else(|| {
                args.get("__input")
                    .and_then(|v| v.as_object())
                    .and_then(|obj| obj.get("md_options").cloned())
            }),
        }
    }

    fn to_args_json(&self) -> JsonValue {
        let mut out = json!({});
        if let Some(query) = &self.query {
            out["query"] = JsonValue::String(query.clone());
        }
        if let Some(provider) = &self.provider {
            out["provider"] = JsonValue::String(provider.clone());
        }
        if let Some(max_results) = self.max_results {
            out["max_results"] = JsonValue::Number(max_results.into());
        }
        if let Some(per_source_chars) = self.per_source_chars {
            out["per_source_chars"] = JsonValue::Number(per_source_chars.into());
        }
        if let Some(report_chars) = self.report_chars {
            out["report_chars"] = JsonValue::Number(report_chars.into());
        }
        if let Some(include_http_body) = self.include_http_body {
            out["include_http_body"] = JsonValue::Bool(include_http_body);
        }
        if let Some(md_options) = &self.md_options {
            out["md_options"] = md_options.clone();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapheme_signatures::op_specs;
    use serde_json::json;

    const SIGNATURE_SCOPE_MODULES: &[&str] = &[
        "core",
        "io",
        "env",
        "http",
        "web",
        "websearch",
        "tcp",
        "smtp",
        "email",
        "sql",
        "surreal",
        "html",
        "json",
        "time",
        "url",
        "encode",
        "regex",
        "csv",
        "yaml",
    ];

    #[cfg(feature = "net")]
    #[test]
    fn tcp_send_request_reads_target_and_data_from_pipeline_input_object() {
        let args = json!({
            "__input": {
                "target": "127.0.0.1:9000",
                "text": "hello"
            }
        });

        let req = TcpSendRequest::from_args(&args);
        assert_eq!(req.target, "127.0.0.1:9000");
        assert_eq!(req.data, "hello");
    }

    #[cfg(feature = "net")]
    #[test]
    fn tcp_receive_request_uses_session_fallback_and_default_max_bytes() {
        let args = json!({
            "session": "127.0.0.1:9100"
        });

        let req = TcpReceiveRequest::from_args(&args);
        assert_eq!(req.target, "127.0.0.1:9100");
        assert_eq!(req.max_bytes, 1024);
    }

    #[cfg(feature = "http")]
    #[test]
    fn http_verbs_are_dispatched_and_validate_scheme() {
        for op in ["get", "post", "put", "patch", "delete", "head"] {
            let out = dispatch("http", op, &json!({ "url": "ftp://invalid.example" }))
                .expect("http op should be registered");
            assert_eq!(out["ok"], json!(false));
            assert!(out["error"].as_str().unwrap().contains("http://"));
        }
    }

    #[cfg(feature = "web")]
    #[test]
    fn websearch_search_request_accepts_query_from_pipeline_text() {
        let args = json!({
            "__input": {
                "text": "rust async runtime"
            }
        });

        let req = WebsearchSearchRequest::from_args(&args);
        assert_eq!(req.query.as_deref(), Some("rust async runtime"));
    }

    #[cfg(feature = "web")]
    #[test]
    fn research_materials_request_reads_bool_and_numbers_from_pipeline_input() {
        let args = json!({
            "__input": {
                "query": "typed pipelines",
                "max_results": "7",
                "per_source_chars": 1200,
                "include_http_body": "true"
            }
        });

        let req = ResearchMaterialsRequest::from_args(&args);
        assert_eq!(req.query.as_deref(), Some("typed pipelines"));
        assert_eq!(req.max_results, Some(7));
        assert_eq!(req.per_source_chars, Some(1200));
        assert_eq!(req.include_http_body, Some(true));
    }

    #[cfg(feature = "web")]
    #[test]
    fn research_report_request_includes_report_chars_in_normalized_args() {
        let args = json!({
            "query": "normalization",
            "report_chars": "3000"
        });

        let req = ResearchReportRequest::from_args(&args);
        let normalized = req.to_args_json();
        assert_eq!(
            normalized.get("report_chars").and_then(|v| v.as_u64()),
            Some(3000)
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn signature_scope_ops_are_registered_or_explicitly_unsupported() {
        let mut missing = Vec::new();

        for spec in op_specs()
            .iter()
            .filter(|spec| SIGNATURE_SCOPE_MODULES.contains(&spec.module))
        {
            if !is_registered_op(spec.module, spec.op)
                && !is_explicitly_unsupported_signature_op(spec.module, spec.op)
            {
                missing.push(format!("{}.{}", spec.module, spec.op));
            }
        }

        assert!(
            missing.is_empty(),
            "signature ops missing registry coverage: {}",
            missing.join(", ")
        );
    }

    #[cfg(feature = "sql")]
    #[test]
    fn sql_query_executes_basic_select() {
        let out = dispatch(
            "sql",
            "query",
            &json!({
                "connection": "sqlite::memory:",
                "sql": "select 1"
            }),
        )
        .expect("sql.query should be registered");

        assert_eq!(out.get("ok").and_then(|v| v.as_bool()), Some(true));
    }

    #[cfg(feature = "sql")]
    #[test]
    fn sql_transaction_executes_registered_path() {
        let out = dispatch(
            "sql",
            "transaction",
            &json!({
                "connection": "sqlite::memory:",
                "steps": [
                    {
                        "sql": "select 1",
                        "mode": "query"
                    }
                ]
            }),
        )
        .expect("sql.transaction should be registered");

        assert_eq!(out.get("ok").and_then(|v| v.as_bool()), Some(true));
    }

    #[cfg(feature = "surreal")]
    #[test]
    fn surreal_select_executes_registered_path() {
        let out = dispatch(
            "surreal",
            "select",
            &json!({
                "connection": "missing_surreal_conn",
                "thing_or_table": "doc"
            }),
        )
        .expect("surreal.select should be registered");

        assert_eq!(
            out.get("error")
                .and_then(|v| v.get("code"))
                .and_then(|v| v.as_str()),
            Some("surreal_connection_unresolved")
        );
    }

    #[test]
    #[cfg(feature = "full")]
    fn capability_signature_scope_ops_are_registered() {
        let modules = ["data", "pdf", "image", "plot", "media"];
        let mut missing = Vec::new();

        for spec in op_specs().iter().filter(|spec| modules.contains(&spec.module)) {
            if !is_registered_op(spec.module, spec.op) {
                missing.push(format!("{}.{}", spec.module, spec.op));
            }
        }

        assert!(
            missing.is_empty(),
            "capability ops missing registry coverage: {}",
            missing.join(", ")
        );
    }

    #[test]
    #[cfg(feature = "full")]
    fn data_read_csv_returns_frame_envelope() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/fixtures/sample-users.csv"
        );
        let out = dispatch("data", "read_csv", &json!({ "path": path }))
            .expect("data.read_csv should be registered");

        assert!(out.get("data").and_then(|v| v.get("frame")).is_some());
        assert_eq!(
            out.get("data")
                .and_then(|v| v.get("frame"))
                .and_then(|v| v.get("row_count"))
                .and_then(|v| v.as_u64()),
            Some(3)
        );
        assert!(out.get("meta").is_some());
        assert!(out.get("error").and_then(|v| v.as_null()).is_some());
    }

    #[test]
    fn pure_mappable_ops_match_pure_signature_effect() {
        for spec in op_specs() {
            if is_pure_mappable_op(spec.module, spec.op) {
                assert_eq!(
                    spec.effect,
                    grapheme_signatures::SignatureEffect::Pure,
                    "is_pure_mappable_op allowed non-pure op {}.{}",
                    spec.module,
                    spec.op
                );
            }
        }
        assert!(is_pure_mappable_op("json", "parse"));
        assert!(is_pure_mappable_op("core", "trim"));
        assert!(!is_pure_mappable_op("core", "map"));
        assert!(!is_pure_mappable_op("http", "get"));
        assert!(!is_pure_mappable_op("io", "read_text"));
        assert!(!is_pure_mappable_op("env", "get"));
    }
}
