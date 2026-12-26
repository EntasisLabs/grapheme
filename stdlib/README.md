# Grapheme standard library (v1)

This directory is the first-party Grapheme library: pure `.gr` modules that
programs import with the reserved `std::` prefix. It sits beside the language
built-ins, the Rust crate `crates/grapheme-stdlib`, and host capability modules.
It does not replace any of those surfaces.

RFC-0019 records the locked v1 decisions. Stage 6 ships the pure core library,
differential ports of hex/Base64, URL, and JSON, typed host wrappers for HTTP,
IO, and SQL, and pure CSV / YAML / HTML transforms.

## v1 rules

1. **Pure Grapheme modules, plus typed host facades.** Stage 2 and Stage 3
   files use language built-ins only. Stage 4 `std::http`, `std::io`, and
   `std::sql` are typed facades that still call the existing host
   capabilities. Clocks, entropy, files, sockets, TLS, databases, secrets,
   and process execution stay host capabilities.
2. **`std::` import prefix.** Programs name library modules with the reserved
   specifier `std::`, for example `"std::strings"`. The prefix is distinct from
   `@/` and cannot be shadowed by a user directory or file.
3. **ASCII whitespace and case.** Unicode case-folding and Unicode
   whitespace wait for a later decision. `Trim` / `TrimStart` / `TrimEnd`
   strip only `' '`, `'\t'`, `'\n'`, and `'\r'`. They are not built on
   `Char.is_whitespace`, because that built-in does not yet match across the
   Rust runtime and the C99/LLVM runtimes. `Lower` / `Upper` convert ASCII
   letters and leave every other character unchanged. JSON and encode
   scanners skip the same four ASCII whitespace bytes. Stage 3 decode
   helpers validate and rebuild full UTF-8.
4. **No prelude.** Every library use is an explicit `import`. Nothing is
   injected into a program automatically.
5. **Every top-level definition is importable.** There is no `export` keyword
   in v1. Named imports (`import { StartsWith } from "std::strings"`) and
   namespace imports (`import strings from "std::strings"`) use the existing
   file-import forms.
6. **`crates/grapheme-stdlib` and `grapheme/core` stay unchanged.** Pipeline
   programs keep `import core from "grapheme/core"` and `core.*` ops. The
   Grapheme library is a separate typed API.
7. **`compiler/*.gr` dogfoods selected pure `std::` modules.** The bootstrap
   compiler imports `std::strings`, `std::lists`, and `std::maps`. Those
   embedded library sources are part of the 3-stage C99/LLVM fixed point.
   Stage 0, Stage 1, Stage 2, and Stage 3 compile the same prepared bytes,
   loaded from the embedded library rather than a user project tree.
   Overlapping helper names such as `IsEmpty` and `Len` stay safe because
   the bootstrap driver mangles imported stdlib names into the flat
   self-hosted namespace.

## Import examples

```gr
import { StartsWith, Split, Join } from "std::strings"
import { First, Take, Unique } from "std::lists"
import { GetOr, Merge, Entry } from "std::maps"
import { HexEncode, Base64Decode } from "std::encode"
import { Encode, Parse as ParseUrl } from "std::url"
import { Parse, Stringify, JsonValue } from "std::json"
import { Get, Post } from "std::http"
import { ReadText, WriteText, Exists } from "std::io"
import { Query, Exec } from "std::sql"
import { ToList, StringifyMaps } from "std::csv"
import { Parse as ParseYaml, Stringify as StringifyYaml, YamlValue } from "std::yaml"
import { Escape, Unescape, Select, ToMd } from "std::html"

import strings from "std::strings"
import lists from "std::lists"
import maps from "std::maps"
import encode from "std::encode"
import url from "std::url"
import json from "std::json"
import http from "std::http"
import io from "std::io"
import sql from "std::sql"
import csv from "std::csv"
import yaml from "std::yaml"
import html from "std::html"
// strings.StartsWith(...)  or  strings::StartsWith(...)
// lists.First(...)         or  lists::First(...)
// maps.GetOr(...)          or  maps::GetOr(...)
// encode.HexEncode(...)    or  encode::HexEncode(...)
// url.Encode(...)          or  url::Encode(...)
// json.Parse(...)          or  json::Parse(...)
// http.Get(...)            or  http::Get(...)
// io.ReadText(...)         or  io::ReadText(...)
// sql.Query(...)           or  sql::Query(...)
// csv.ToList(...)          or  csv::ToList(...)
// yaml.Parse(...)          or  yaml::Parse(...)
// html.Escape(...)         or  html::Escape(...)

import core from "grapheme/core"
```

Named generic imports work: `First(items: [10, 20])` and `First<Int>(items: [])`.
Namespace generic helpers should use inferred calls or `ns::Name(...)`.
`ns.Name<T>(...)` does not parse yet.

Capability imports such as `"grapheme/core"` and `"grapheme/http"` keep their
current meaning. Specifiers such as `"grapheme/std/strings.gr"` and
`"grapheme/strings"` are not library imports.

## Shipping

Library sources ship with the compiler and are embedded in the CLI and Wasm
binaries, so a released toolchain can resolve `"std::strings"` without a git
checkout on disk. There is no separate library version in v1.

Repo-root `stdlib/` stays the canonical source of truth. `crates/grapheme-compiler/stdlib/`
holds a byte-identical packaging copy so the published `grapheme-compiler`
crate can embed the modules without reading files outside the crate
directory.

Interpreter, SDK, `grapheme-wasm`, and native LLVM emit (`compile --emit=llvm`,
`build --emit=llvm|native`) all load these modules from the embedded sources.
Native emit flattens imported modules into one namespace and mangles imported
top-level names, so a program can import `std::strings`, `std::lists`,
`std::maps`, `std::encode`, `std::url`, `std::json`, `std::http`, `std::io`,
`std::sql`, `std::csv`, `std::yaml`, and `std::html` together even though
several modules export overlapping helper names.
Generic helpers monomorphize on the interpreter, Wasm, and native LLVM paths.
Native LLVM compares lists with `==` and lowers `throws` / `?`. Native LLVM
emits `Char.from_int` / `char.from_int` and `Char.to_int`. Stage 3 and
Stage 6 helpers still scan with `len_bytes` / `byte_at` / `slice_bytes` /
`next_char_offset` and report errors through result structs so the same
API works on every backend. Decoded payloads are validated as UTF-8 and
rebuilt with `char.from_int` on the interpreter, Wasm, and native LLVM
paths. JSON `Parse` copies unescaped UTF-8 from the source string and
decodes `\uXXXX` escapes, including surrogate pairs. `HexDecode`,
`Base64Decode`, `Decode`, `DecodePlus`, `Parse`, and `Stringify` all run on
native LLVM.

## What stays in `crates/grapheme-stdlib`

The Rust crate remains the interpreter and Wasm implementation of the
JSON-envelope host ops. Stage 3 reimplements only the pure ports below.
These crate ops stay in `crates/grapheme-stdlib`:

- `encode.sha256` and `encode.hmac_sha256`
- `json.parse` / `json.stringify` pipeline ops
- `url.*` pipeline ops
- `csv`, `yaml`, and `html` pipeline ops
- `regex`, `time`, `io`, `env`, and every host capability (`http`, `sql`, …)

Stage 4 wrappers call those same host ops. They do not reimplement HTTP, IO,
or SQL, and they do not replace `grapheme/http`, `grapheme/io`, or
`grapheme/sql`.

A Grapheme `Parse` does not silently replace `json.parse`. Stage 6 Grapheme
`ToList` / `StringifyMaps` / YAML `Parse` / HTML `ToMd` likewise do not
replace the crate pipeline ops.

## Stage 2 modules

### `"std::strings"`

Character indexes follow `String.len` / `slice_chars`. `Slice` uses
`slice_chars` clamping: out-of-range and inverted bounds become a shorter
string or `""`.

| Query | Signature | Behavior |
| --- | --- | --- |
| `IsEmpty` | `(s: String) -> Bool` | True when `s` has length 0. |
| `Len` | `(s: String) -> Int` | Character length. |
| `StartsWith` | `(s: String, prefix: String) -> Bool` | Empty prefix matches every string. |
| `EndsWith` | `(s: String, suffix: String) -> Bool` | Empty suffix matches every string. |
| `Contains` | `(s: String, needle: String) -> Bool` | Empty needle matches every string. |
| `Slice` | `(s: String, start: Int, end: Int) -> String` | Character slice with `slice_chars` clamping. |
| `IsAsciiWhitespace` | `(ch: Char) -> Bool` | True for `' '`, `'\t'`, `'\n'`, `'\r'` only. |
| `TrimStart` / `TrimEnd` / `Trim` | `(s: String) -> String` | Strip ASCII whitespace from the start, end, or both. |
| `Lower` / `Upper` | `(s: String) -> String` | ASCII case conversion. Non-ASCII characters stay unchanged. |
| `Split` | `(s: String, sep: String) -> [String]` | Split on `sep`, keeping empty parts. Empty `sep` splits into one-character strings; empty `s` with empty `sep` returns `[]`. Empty `s` with non-empty `sep` returns `[""]`. |
| `Join` | `(items: [String], sep: String) -> String` | Join with `sep`. Empty list returns `""`. |
| `Lines` | `(s: String) -> [String]` | Split on `\n`, stripping a preceding `\r`. A trailing newline does not produce a final empty line. Empty `s` returns `[]`. A lone `\r` is not a line break. |
| `Replace` | `(s: String, from: String, to: String) -> String` | Replace every non-overlapping occurrence of `from`. Empty `from` returns `s` unchanged. |
| `PadStart` / `PadEnd` | `(s: String, width: Int, fill: String) -> String` | Pad to `width` characters. Empty `fill` uses `" "`. If `s` is already at least `width`, return `s`. Multi-character `fill` cycles. |

### `"std::lists"`

| Query | Signature | Behavior |
| --- | --- | --- |
| `IsEmpty` | `<T>(items: [T]) -> Bool` | True when the list is empty. |
| `Len` | `<T>(items: [T]) -> Int` | Length. |
| `First` / `Last` | `<T>(items: [T]) -> T?` | First or last element, or `None` when empty. |
| `Take` / `Skip` | `<T>(items: [T], n: Int) -> [T]` | Prefix or suffix. Negative `n` is treated as 0. `n` past the end takes all or skips all. |
| `Reverse` | `<T>(items: [T]) -> [T]` | Reversed copy. |
| `Concat` | `<T>(left: [T], right: [T]) -> [T]` | `left` followed by `right`. |
| `Slice` | `<T>(items: [T], start: Int, end: Int) -> [T]` | Half-open slice. Indexes clamp to `[0, len]`. Inverted bounds return `[]`. |
| `Contains` | `<T: Eq>(items: [T], target: T) -> Bool` | True when `target` occurs. |
| `IndexOf` | `<T: Eq>(items: [T], target: T) -> Int?` | First index of `target`, or `None`. |
| `Unique` | `<T: Eq>(items: [T]) -> [T]` | First occurrence of each value, original order. |
| `ClampIndex` | `(i: Int, n: Int) -> Int` | Clamp `i` into `[0, n]`. |

### `"std::maps"`

`Entry<K, V>` is a struct with `key: K` and `value: V`.

| Query | Signature | Behavior |
| --- | --- | --- |
| `IsEmpty` | `<K: Key, V>(m: Map<K, V>) -> Bool` | True when the map is empty. |
| `Len` | `<K: Key, V>(m: Map<K, V>) -> Int` | Entry count. |
| `Has` | `<K: Key, V>(m: Map<K, V>, key: K) -> Bool` | True when `key` is present. |
| `GetOr` | `<K: Key, V>(m: Map<K, V>, key: K, fallback: V) -> V` | Value for `key`, or `fallback`. |
| `Keys` / `Values` | `<K: Key, V>(m: Map<K, V>) -> [K]` / `[V]` | Deterministic map order. |
| `Entries` | `<K: Key, V>(m: Map<K, V>) -> [Entry<K, V>]` | Key/value pairs in deterministic map order. |
| `Merge` | `<K: Key, V>(base: Map<K, V>, overlay: Map<K, V>) -> Map<K, V>` | Copy `base`, then write every `overlay` key. Overlay values win on duplicate keys. |

## Stage 3 modules

Malformed encode, URL, and JSON input returns a result struct with
`ok: false` and an `error` message. Stage 3 helpers use these result
structs on every path so the API stays consistent across the interpreter,
Wasm, C99, and native LLVM backends.

### `"std::encode"`

Hex output is lowercase. Base64 decode accepts the standard and URL-safe
alphabets, optional padding, and the four ASCII whitespace bytes.

| Query | Signature | Behavior |
| --- | --- | --- |
| `HexEncode` | `(s: String) -> String` | Hex-encode the UTF-8 bytes of `s`. |
| `HexEncodeBytes` | `(bs: [Int]) -> String` | Hex-encode a byte list. |
| `HexDecodeBytes` | `(s: String) -> EncodeBytesResult` | Decode hex, allowing a leading `0x` or `0X` after ASCII trim. |
| `HexDecode` | `(s: String) -> EncodeTextResult` | Decode hex to UTF-8 text. Invalid UTF-8 fails closed; use `HexDecodeBytes` for the raw payload. |
| `Base64Encode` | `(s: String) -> String` | Standard alphabet with padding. |
| `Base64EncodeUrl` | `(s: String, pad: Bool) -> String` | URL-safe alphabet. |
| `Base64DecodeBytes` | `(s: String) -> EncodeBytesResult` | Decode Base64 to bytes. Padding is stripped the same way as `crates/grapheme-stdlib`. |
| `Base64Decode` | `(s: String) -> EncodeTextResult` | Decode Base64 to UTF-8 text. Invalid UTF-8 fails closed; use `Base64DecodeBytes` for the raw payload. |

`sha256` and `hmac_sha256` stay in `crates/grapheme-stdlib`.

### `"std::url"`

`QueryParam` is a struct with `key: String` and `values: [String]`.
`ParsedUrl` carries `url`, optional `scheme` / `host` / `port` / `query` /
`fragment`, `path`, and `params`.

| Query | Signature | Behavior |
| --- | --- | --- |
| `Encode` | `(s: String) -> String` | RFC 3986 component encoding. Unreserved bytes stay literal. |
| `EncodeUri` | `(s: String) -> String` | Encode while preserving URI reserved bytes. |
| `Decode` | `(s: String) -> UrlTextResult` | Percent-decode to UTF-8, including multi-byte percent sequences. Invalid UTF-8 fails closed. `+` stays `+`. |
| `DecodePlus` | `(s: String) -> UrlTextResult` | Percent-decode to UTF-8 and treat `+` as space. |
| `QueryParse` | `(query: String) -> QueryParseResult` | Parse a query string, with or without a leading `?`. Repeated keys keep every value. |
| `QueryStringify` | `(params: [QueryParam]) -> String` | Deterministic query string with sorted keys. Duplicate keys merge every value. |
| `QueryStringifyMap` | `(params: Map<String, String>) -> String` | Same, from a string map. |
| `Parse` | `(url: String) -> UrlParseResult` | Split scheme, host, port, path, query, and fragment. |
| `Build` | `(base: String, path: String, params: [QueryParam], fragment: String) -> UrlTextResult` | Join path, query, and fragment onto `base`. |

### `"std::json"`

`JsonValue` is a payload enum: `Null`, `Bool(Bool)`, `Int(Int)`,
`Float(Float)`, `Text(String)`, `Array([JsonValue])`, and
`Object(Map<String, JsonValue>)`. The text variant is named `Text` because
`String` is already a type name.

| Query | Signature | Behavior |
| --- | --- | --- |
| `Parse` | `(text: String) -> JsonParseResult` | Parse one JSON value. ASCII whitespace is skipped. Strings accept `\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`, and `\uXXXX`, including surrogate pairs. Unescaped UTF-8 is copied from the source. Nesting deeper than 16 and non-finite numbers fail closed. |
| `Stringify` | `(value: JsonValue) -> String` | Compact JSON. Object keys follow deterministic map order. Non-finite floats emit `null`. |
| `StringifyPretty` | `(value: JsonValue) -> String` | Two-space indented JSON. |

## Stage 4 modules

`std::http`, `std::io`, and `std::sql` are typed facades for the interpreter,
CLI, and host-Wasm paths. Each wrapper emits the existing host capability
call, so `PolicyGuard` allowlists and fail-closed denials apply identically
to a direct `grapheme/http`, `grapheme/io`, or `grapheme/sql` call.

Native LLVM/C99 remains capability-limited. Those backends do not execute
HTTP, SQL, or host IO. Pure `std::strings`, `std::lists`, `std::maps`,
`std::encode`, `std::url`, `std::json`, `std::csv`, `std::yaml`, and
`std::html` stay native-portable. Native capability support waits for
RFC-0020.

Malformed host envelopes surface as result structs with `ok: false` and an
`error` message. Policy denials and missing capabilities fail closed as
`CapabilityError` / runtime fatal failures, the same as direct host calls.

### `"std::http"`

Wraps `http.get` / `post` / `put` / `patch` / `delete` / `head` / `request`.
`HttpResponse` carries `ok`, `status`, `status_line`, `method`, `url`,
`headers`, `body`, `json`, and `error`.

| Query | Signature | Behavior |
| --- | --- | --- |
| `Get` | `(url: String, headers: Map<String, String> = Map {}, timeout_ms: Int = 15000) -> HttpResponse` | HTTP GET. |
| `Head` | same as `Get` | HTTP HEAD. |
| `Post` / `Put` / `Patch` | `(url: String, body: Any, headers: Map<String, String> = Map {}, timeout_ms: Int = 15000) -> HttpResponse` | HTTP POST, PUT, or PATCH. |
| `Delete` | `(url: String, body: Any = None, headers: Map<String, String> = Map {}, timeout_ms: Int = 15000) -> HttpResponse` | HTTP DELETE. |
| `Request` | `(method: String, url: String, body: Any = None, headers: Map<String, String> = Map {}, timeout_ms: Int = 15000) -> HttpResponse` | HTTP request with an explicit method. |

### `"std::io"`

Wraps `io.read_text` / `write_text` / `append_text` / `list_dir` / `exists` /
`stat` / `mkdir` / `remove`. Empty `PolicyGuard` filesystem roots deny these
calls.

| Query | Signature | Behavior |
| --- | --- | --- |
| `ReadText` | `(path: String) -> IoTextResult` | Read a UTF-8 file. |
| `WriteText` / `AppendText` | `(path: String, text: String, create_dirs: Bool = false) -> IoWriteResult` | Write or append UTF-8 text. |
| `ListDir` | `(path: String = ".", recursive: Bool = false) -> IoListResult` | List directory entries. |
| `Exists` | `(path: String) -> IoExistsResult` | Existence plus file/dir flags. |
| `Stat` | `(path: String) -> IoStatResult` | Metadata, including optional `modified_ms`. |
| `Mkdir` | `(path: String, recursive: Bool = true) -> IoPathResult` | Create a directory. |
| `Remove` | `(path: String, recursive: Bool = false) -> IoRemoveResult` | Remove a file or directory. |

### `"std::sql"`

Wraps `sql.query` / `execute` / `health` / `transaction`. Empty
`allowed_sql_connections` denies these calls. `Query` and `Exec` take
`statement` so the imported `sql` module name stays unambiguous.

| Query | Signature | Behavior |
| --- | --- | --- |
| `Query` | `(connection: String, statement: String, params: [Any] = []) -> SqlQueryResult` | Run a read query and return typed rows metadata plus `[Any]` rows. |
| `Exec` | `(connection: String, statement: String, params: [Any] = []) -> SqlExecResult` | Run a mutation and return `rows_affected`. |
| `Health` | `(connection: String) -> SqlHealthResult` | Check a connection. |
| `Transaction` | `(connection: String, steps: [SqlStep]) -> SqlTransactionResult` | Run `sql.transaction`. `SqlStep` has `mode`, `sql`, and `params`. |

## Stage 6 modules

Malformed CSV, YAML, and HTML input returns a result struct with `ok: false`
and an `error` message. Stage 6 helpers use these result structs on every
path so the API stays consistent across the interpreter, Wasm, C99, and
native LLVM backends. Nesting deeper than 16 fails closed.

### `"std::csv"`

RFC 4180 parse and stringify. `ToList` matches `csv.to_list`: comma
delimiter, first record is headers, every cell is a string, CRLF and LF are
accepted, quoted fields may contain commas, quotes (`""`), and newlines, and
a record whose field count differs from the header fails closed. Blank lines
are skipped.

| Query | Signature | Behavior |
| --- | --- | --- |
| `Parse` | `(text: String) -> CsvParseResult` | Parse comma-delimited CSV into `headers` and `records`. |
| `ParseWith` | `(text: String, delimiter: String) -> CsvParseResult` | Same, with a single ASCII delimiter other than quote or newline. |
| `ToList` | `(text: String) -> CsvListResult` | Parse into `[Map<String, String>]` using the header row. |
| `StringifyRecords` | `(records: [[String]], delimiter: String) -> CsvTextResult` | Write records with RFC 4180 quoting. |
| `StringifyMaps` | `(rows: [Map<String, String>], headers: [String], delimiter: String, include_headers: Bool) -> CsvStringifyResult` | Write map rows. Empty `headers` collects keys in first-seen order. |
| `StringifyRows` | `(records: [[String]], headers: [String], delimiter: String, include_headers: Bool) -> CsvStringifyResult` | Write array rows, optionally with a header record. |

### `"std::yaml"`

`YamlValue` is a payload enum: `Null`, `Bool(Bool)`, `Int(Int)`,
`Float(Float)`, `Text(String)`, `Array([YamlValue])`, and
`Object(Map<String, YamlValue>)`.

Supported subset:

- Block mappings and sequences nested by space indentation
- Flow mappings `{...}` and sequences `[...]`
- Scalars: `null` / `Null` / `NULL` / `~`; `true`/`false` and capitalized
  forms; decimal integers and floats; hex integers `0x` / `0X`
- Double-quoted strings with `\\`, `\"`, `\n`, `\r`, `\t`, and `\uXXXX`
- Single-quoted strings with `''` as a literal quote
- Unquoted strings, UTF-8, comments, optional leading `---`

Intentional boundaries: anchors, aliases, tags, block scalars `|` / `>`,
multi-document streams, merge keys, complex keys, and tab indentation fail
closed. `yes` / `no` / `on` stay strings, matching YAML 1.2.

| Query | Signature | Behavior |
| --- | --- | --- |
| `Parse` | `(text: String) -> YamlParseResult` | Parse one YAML document in the subset above. Empty input is `null`. |
| `ToJson` | `(text: String) -> YamlParseResult` | Same as `Parse`; the value model is JSON-compatible. |
| `Stringify` | `(value: YamlValue) -> YamlTextResult` | Block YAML. Object keys are sorted. Strings that would parse as another scalar type are quoted. |
| `ToJsonText` | `(value: YamlValue) -> String` | Compact JSON for the parsed value. |

### `"std::html"`

| Query | Signature | Behavior |
| --- | --- | --- |
| `Escape` | `(s: String) -> String` | Escape `&`, `<`, `>`, `"`, and `'`. |
| `Unescape` | `(s: String) -> HtmlTextResult` | Decode named entities and decimal / hex numeric entities with `char.from_int`. Unknown entities stay literal. Invalid numeric scalars fail closed. |
| `StripTags` | `(html: String) -> HtmlTextResult` | Drop tags and comments, skip `script` / `style` content, decode entities. |
| `ExtractText` | `(html: String) -> HtmlTextResult` | `StripTags` with ASCII whitespace collapsed. |
| `CleanText` | `(text: String, max_chars: Int) -> HtmlCleanResult` | Same line filter as `html.clean_text`. Negative `max_chars` keeps the full text. |
| `Select` | `(html: String, selector: String, attr: String, limit: Int) -> HtmlSelectResult` | Practical selector subset: tag, `#id`, `.class`, `tag.class`, `[attr]`, `[attr=value]`, and descendant combinators. Negative `limit` keeps every match. Empty `attr` uses element text as `values`. |
| `ToMd` | `(html: String) -> HtmlTextResult` | Practical HTML-to-Markdown subset: headings, paragraphs, lists, emphasis, links, images, code, and entities. |
