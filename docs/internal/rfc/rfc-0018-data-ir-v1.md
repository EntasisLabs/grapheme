# RFC-0018: First-Class Data — Databases, Typed Queries, Mutations, and Data IR v1

- **Status:** Accepted (v1 Design Locked)
- **Authors:** language + runtime
- **Created:** 2026-12-24
- **Depends on:** RFC-0007 (GraphemeUI — State Stores, Views and Tasks), RFC-0008 (Core Data Types), RFC-0010 (Generics)

## Summary

Add first-class relational data declarations (`database`, `Id<T>`, `Table<T>`) and declarative `query` / `mutation` bodies bound `on <Database>` to Grapheme core, following the same architectural boundary as GraphemeUI (RFC-0007):

- **Core stays driver-free.** `grapheme-compiler` parses, type-checks, and lowers schemas and relational operations (including multi-table `join` / `left join`) into a portable, parameterized **Data IR (`grapheme-data/1`)** stored in `MirProgram`. Core never embeds SQL strings or ties the language to a single database engine.
- **Built-in defaults, pluggable adapters.** `grapheme-runtime` defines a `DataDriver` contract. Core ships a deterministic **in-memory driver** (for `test` blocks, headless sessions, and `grapheme-wasm`), `grapheme-stdlib` ships the default **`sqlx` SQL adapter** (Postgres/SQLite out of the box), and external `grapheme.capability/v1` `db` adapters (e.g. MSSQL, SurrealDB, custom stores) can mount cleanly against the same `grapheme-data/1` IR under `PolicyGuard`.

| Surface | UI (RFC-0007) | Data (RFC-0018) |
| --- | --- | --- |
| **Schema / Container** | `state Name { … }` | `database Name { … }` |
| **Declarative Body** | `view Name on Store { … }` | `query Name(…) on DB -> … { from … }` / `mutation Name(…) on DB -> … { update … }` |
| **Portable IR** | View IR (`grapheme-ui/2`) | Data IR (`grapheme-data/1`) |
| **Headless Core Runtime** | `StoreSession` | `DataSession` + in-memory driver |
| **External Adapter** | `grapheme-ui` / `serve` (`grapheme.capability/v1`) | Default `sqlx` adapter (`grapheme-stdlib`) + external `grapheme.capability/v1` `db` adapters (e.g. MSSQL) |

## 1. Normative Example

```gr
enum ClaimStatus {
    Pending,
    Approved,
    Denied,
}

struct Patient {
    id: Id<Patient>
    name: String
}

struct Claim {
    id: Id<Claim>
    patient: Id<Patient>
    status: ClaimStatus
    revision: Int
}

database Billing {
    patients: Table<Patient> key id
    claims: Table<Claim> key id

    relation claims.patient -> patients.id
}

query Pending($patientId: Id<Patient>) on Billing -> [Claim] {
    from claim in claims
    where claim.patient == $patientId
       && claim.status == Pending
    order by claim.id
    take 100
    select claim
}

struct PendingSummary {
    claimId: Id<Claim>
    patientName: String
}

query PendingWithPatient() on Billing -> [PendingSummary] {
    from claim in claims
    join patient in patients on claim.patient == patient.id
    where claim.status == Pending
    order by claim.id
    take 100
    select PendingSummary {
        claimId: claim.id,
        patientName: patient.name
    }
}

mutation Approve($id: Id<Claim>, $expected: Int) on Billing -> Claim? {
    update claims
    where id == $id && revision == $expected
    set {
        status: Approved
        revision: revision + 1
    }
    returning one
}
```

## 2. Built-in Data Types

### 2.1 `Id<T>`

- `Id<T>` is a built-in nominal, phantom-typed identifier parameterized by a declared `struct` `T`.
- `Id<Patient>` and `Id<Claim>` are distinct types; comparing or assigning across different `T` is a compile-time `type_mismatch`.
- `Id<T>` is **keyable** (usable as a table `key`, `Map` key, `Set` element, and in `==`, `!=`, `<`, `<=`, `>`, `>=` / `order by`).
- Wire representation is an opaque scalar (`String` or `Int`, determined by the backend/driver; in-memory defaults to `String`), never implicitly coerced to or from `String` or `Int`.

### 2.2 `Table<T>`

- `Table<T>` is valid only as a field type inside a `database` declaration.
- `T` must resolve to a declared non-`ref` `struct` whose fields are persistable value types (scalars, `Id<U>`, unit `enum`, `T?`, `Bytes`, `Json`).
- Each table declares a primary key with `key <field>`. `<field>` must exist on `T`, must not be optional (`T?`), and must be keyable.

## 3. `database` Declarations

```pest
database_table    = { ident ~ ":" ~ kw_table ~ "<" ~ qualified_ident ~ ">" ~ kw_key ~ ident }
database_relation = { kw_relation ~ ident ~ "." ~ ident ~ "->" ~ ident ~ "." ~ ident }
database_item     = _{ database_relation | database_table }
database_def      = { kw_database ~ ident ~ "{" ~ (database_item ~ ","?)* ~ "}" }
```

### Static Rules

1. A `database` name must not collide with any `struct`, `enum`, `state`, or other `database` in scope.
2. Table names within a `database` must be unique.
3. For `relation <a>.<col_a> -> <b>.<col_b>`:
   - Both `a` and `b` must be tables declared in the same `database`.
   - `col_a` must exist on `a`'s row struct and `col_b` must exist on `b`'s row struct.
   - `col_b` must be `b`'s primary key (or a future `unique` column).
   - The non-optional type of `col_a` must equal the type of `col_b` (so `Id<Patient>? -> Id<Patient>` is allowed for nullable foreign keys, while `Id<Claim> -> Id<Patient>` is rejected).
4. Reserved for later revisions (not in v1): composite keys `key (a, b)`, `unique`, `index`, and `on delete cascade|restrict`.

## 4. Relational `query` and `mutation` Bodies

A `query` or `mutation` whose `on <Target>` names a declared `database` enters the relational binding pass (`databases.rs`), parallel to how `on <Store>` enters `stores.rs`.

### 4.1 Naming and Shadowing Rule

- **Parameters always use `$name`** inside relational bodies (`$patientId`, `$id`, `$expected`), matching existing `state` store conventions and eliminating ambiguity when a parameter shares a name with a column (`id == $id`).
- **Bare identifiers** resolve in order:
  1. Row alias (`claim.patient`, `claim.status`) or, in single-table mutations (`update claims`), the target table's columns (`id`, `revision`, `status`).
  2. Unit enum variants contextually expected by the comparison or assignment target (`claim.status == Pending`, `status: Approved`).
  3. Top-level `const` bindings.
- Referencing an unknown column, an undeclared `$param`, or using a bare param name without `$` is a compile-time error.

### 4.2 `query ... on Database`

```
from <alias> in <table>
[(join | left join) <alias> in <table> on <bool_expr>]*
[where <bool_expr>]
[order by <expr> [asc | desc] (, <expr> [asc | desc])*]
[skip <int_expr>]
[take <int_expr>]
select <expr>
```

- **Read-only:** A `query on DB` cannot mutate tables or invoke effectful capabilities.
- **`join` / `left join`:**
  - Each `join` binds a distinct row `<alias>` into scope for subsequent `on`, `where`, `order by`, and `select` clauses.
  - `on <bool_expr>` must type-check to `Bool` and may reference the newly bound alias plus any previously bound alias and `$param`s.
  - For `left join`, fields accessed through the right-hand alias are lifted to optional (`T?`) in `where`, `order by`, and `select` (normalized via `Type::optional` so `T?` stays `T?`), ensuring null-safety at compile time.
  - Duplicate aliases within the same query are a compile-time error.
- **`where`:** Must type-check to `Bool`. Supports `==`, `!=`, `<`, `<=`, `>`, `>=`, `&&`, `||`, `!`, `??`, `None` checks, and pure scalar arithmetic.
- **`order by`:** Each expression must be a keyable/orderable column expression. Defaults to `asc`.
- **`take` / `skip`:** Must type-check to `Int` (literal or `$param`).
- **`select`:**
  - `select <alias>` returns `[RowStruct]` (or `[RowStruct?]` if `<alias>` came from a `left join`).
  - `select <alias>.<field>` returns `[FieldType]`.
  - `select StructName { k: expr, ... }` projects into a typed struct list.
  - Return type must match the declared `-> <Ret>` signature (`[Claim]`, `[PendingSummary]`, etc.). Single-row convenience (`select one <alias>` -> `Claim?`) can be added in v1.1.

### 4.3 `mutation ... on Database`

Three write forms:

1. **Insert**
   ```gr
   insert <table> { field: expr, ... }
   [returning one | none]
   ```
   All non-optional fields of the row struct must be supplied (unless generated by key policy in a future revision).

2. **Update**
   ```gr
   update <table>
   where <bool_expr>
   set { field: expr, ... }
   [returning one | many | count | none]
   ```
   - `where` is **required in v1** to prevent accidental full-table updates; write `where true` when a full-table update is intentional (may be relaxed in v1.1).
   - Every key in `set` must be a field on the table's row struct, and its expression must match that field's type.
   - Primary key columns cannot be modified in `set`.
   - Expressions in `set` may read the current row's columns (`revision: revision + 1`).

3. **Delete**
   ```gr
   delete <table>
   where <bool_expr>
   [returning one | many | count | none]
   ```
   - `where` is **required in v1** (`where true` for intentional full-table deletes; may be relaxed in v1.1).

#### `returning` and Return Type Contract

| Clause | Required Signature Return Type | Runtime Behavior |
| --- | --- | --- |
| `returning one` | `Row?` (for `update`/`delete`), `Row` (for `insert`) | Returns the affected row, or `None` if 0 rows matched; **traps at runtime** if >1 row matched on `update`/`delete` (revisitable in later revisions) |
| `returning many` | `[Row]` | Returns all affected rows |
| `returning count` | `Int` | Returns number of affected rows |
| `returning none` (or omitted) | `None` (or omitted `->`) | Discards rows |

## 5. Static Verification and Capability Policy

- Each `query on DB` records scoped read capabilities (`db.read:<DB>.<table>`) for every table referenced in `from` and `join` clauses in `MirProgram.capabilities`.
- Each `mutation on DB` records scoped write capabilities (`db.write:<DB>.<table>`, plus `db.read:<DB>.<table>` if it reads via `where`/`returning`).
- `PolicyGuard` fails closed unless the project's `grapheme.toml` or runtime policy explicitly grants the required `db.read` / `db.write` scope (supporting wildcards like `db.read:Billing.*`).
- Mutations execute atomically per operation (single-statement transaction). Multi-statement transactions (`transaction on Billing { ... }`) are deferred to v1.1.

## 6. Data IR (`grapheme-data/1`)

Added to `crates/grapheme-artifact/src/mir.rs` alongside `stores` and `views`:

```rust
pub const DATA_IR_VERSION: &str = "grapheme-data/1";

pub struct MirDatabase {
    pub name: String,
    pub tables: Vec<MirTable>,
    pub relations: Vec<MirRelation>,
}

pub struct MirTable {
    pub name: String,
    pub row_type: String,
    pub key_field: String,
    pub columns: Vec<MirColumn>,
}

pub struct MirRelation {
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
}

pub struct MirJoin {
    pub kind: MirJoinKind, // Inner | Left
    pub table: String,
    pub alias: String,
    pub on: MirDataExpr,
}
```

Relational `query` / `mutation` functions lower to a structured `MirInst::DataQuery(MirQueryPlan)` or `MirInst::DataMutation(MirMutationPlan)` containing:

- `database: String`
- `table: String` and `alias: Option<String>`
- `joins: Vec<MirJoin>` (on `MirQueryPlan`)
- Typed expression trees (`MirDataExpr`) for `on`, `where`, `order_by`, `set`, `values`, `select`, `take`, `skip` with explicit `{ "$param": "id" }` and `{ "$col": { "alias": "claim", "field": "patient" } }` nodes
- `returning: MirReturning` (`One | Many | Count | None`)

`grapheme compile <file.gr> --emit data-ir` outputs `{ "$ir": "grapheme-data/1", "databases": [...], "plans": [...] }` (parallel to `--emit view-ir`).

## 7. Runtime Execution and Drivers

### 7.1 `DataDriver` Trait (`grapheme-runtime`)

```rust
pub trait DataDriver: Send + Sync {
    fn execute_query(
        &self,
        db: &MirDatabase,
        plan: &MirQueryPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError>;

    fn execute_mutation(
        &self,
        db: &MirDatabase,
        plan: &MirMutationPlan,
        params: &BTreeMap<String, JsonValue>,
    ) -> Result<JsonValue, RuntimeError>;
}
```

### 7.2 Built-in In-Memory Driver

- Lives in `grapheme-runtime` with zero external dependencies (works in `grapheme-wasm`, headless CLI, and `test` blocks).
- Enforces primary key uniqueness and `relation` foreign-key integrity on `insert` / `update` / `delete`.
- Evaluates `from`, `join` / `left join`, `where`, `order by`, `skip`, `take`, `set`, and `returning` (including the `returning one` >1 row trap) deterministically.

### 7.3 Default `sqlx` Adapter + Pluggable External Adapters

- **Default adapter (`grapheme-stdlib`):** Ships over the existing `sqlx` dependency (`crates/grapheme-stdlib/src/sql.rs`), compiling `MirQueryPlan` / `MirMutationPlan` (including `INNER JOIN` / `LEFT JOIN`) to parameterized SQL for Postgres (`$1, $2, ...`) and SQLite (`?1, ?2, ...`) out of the box.
- **External adapters (`grapheme.capability/v1` + `DataDriver`):** Any third-party or domain backend (e.g. MSSQL, MySQL, SurrealDB, DuckDB, custom RPC store) can implement `DataDriver` in Rust or mount as an external `grapheme.capability/v1` capability receiving `grapheme-data/1` plans + bound parameters.
- **Parameter safety:** Adapters never interpolate `$param` values into SQL text; all parameters travel as typed bind slots.

### 7.4 Composing with UI (`state` + `task`)

- A UI `task` (`task ApproveClaim on BillingState`) can invoke `Approve(id: $selected, expected: $rev)` on `Billing` and `apply` the returned `Claim?` into the UI store, keeping persistent database state and reactive UI state cleanly separated.

## 8. Phased Rollout

1. **Phase 1 — Compiler & Data IR (`grapheme-compiler`, `grapheme-artifact`, `grapheme-cli`):**
   - Built-in `Id<T>` and `Table<T>` types in `types.rs`.
   - `database_def` and relational `query` (including `join` / `left join`) / `mutation` (mandatory `where` on `update`/`delete`) grammar in `grapheme.pest` + AST/parser.
   - `databases.rs` HIR lowering and typechecking pass (including `left join` optionality lifting and `returning` return-type checks).
   - `MirDatabase`, `MirJoin`, `MirQueryPlan`, `MirMutationPlan` in `grapheme-artifact` + `--emit data-ir`.
2. **Phase 2 — In-Memory Driver & `test` Integration (`grapheme-runtime`, `grapheme-sdk`):**
   - `DataDriver` trait + deterministic in-memory driver with PK/FK enforcement, `join` / `left join`, and `returning one` >1 row runtime trap.
   - Execute `query`/`mutation on DB` in `RuntimeEngine` and `StoreSession` tasks.
   - `test` block table seeding (`given`) and assertions.
3. **Phase 3 — `sqlx` Adapter, External Adapter Hook, Policy, and LSP (`grapheme-stdlib`, `grapheme-runtime`, `grapheme-lsp`):**
   - Default `sqlx` parameterized SQL compiler (Postgres + SQLite) + `grapheme.capability/v1` external `DataDriver` mount hook (for MSSQL, etc.).
   - `PolicyGuard` `db.read` / `db.write` allowlist enforcement.
   - `grapheme-lsp` semantic tokens, hover, and completions for `database` tables/columns.

## 9. Locked v1 Decisions

1. **Joins in v1:** `join` and `left join` with `on <cond>` are part of v1 from day 1 so the IR, typechecker (`left join` optionality lifting), and drivers handle multi-table queries natively.
2. **Unfiltered `update`/`delete`:** `where` is mandatory in v1 (`where true` for intentional full-table writes); v1.1 may relax this.
3. **`returning one` cardinality:** Runtime trap if >1 row matches on `update`/`delete` (open to revisit later).
4. **SQL adapter packaging:** Default Postgres/SQLite adapter ships in `grapheme-stdlib` over `sqlx`, while `DataDriver` / `grapheme.capability/v1` allows external adapters (e.g. MSSQL) to plug into `grapheme-data/1`.
