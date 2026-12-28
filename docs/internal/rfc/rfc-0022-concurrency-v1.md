# RFC-0022: Concurrency Model — Lightweight Tasks, Channels, Joinable Handles & Runtime ABI Requirements v1

- **Status:** Draft (design only — no implementation in this RFC)
- **Authors:** language + runtime + compiler
- **Created:** 2026-12-27
- **Depends on:** RFC-0006 (Runtime-in-Wasm), RFC-0007 (GraphemeUI — `state`, `mutation`, `task`, `StoreSession`), RFC-0008 (Core Data Types), RFC-0009 (Ownership, Borrowing & Native Layout), RFC-0015 (Unboxed LLVM Backend), RFC-0016 (Deterministic ARC), RFC-0018 (First-Class Data — adapter/capability layer only)
- **Related (in-flight, not modified or decided here):** RFC-0020 (Runtime Hosted in Grapheme & Direct Machine-Code Target, PR #123 — this RFC defines the concurrency ABI constraints that should be settled before RFC-0020's §9.5 runtime ABI and Stage 1 ABI freeze are locked)

> **Syntax status:** Grapheme syntax decisions belong to Tom. Tom has approved the core concurrency surface documented in §5.1 and §11.1 (`parallel`, `race`, `parallel for ... limit N`, `spawn`, `join`, `cancel`, `Channel<T>(capacity: N)`, `for item in ch`, standalone `task` alongside `task ... on Store`, with **no `await`/`async` keywords**). Remaining surface spellings (channel send/recv/close, handle type name, `select`) and semantic options remain open for Tom in §11.2–§11.3.

---

## Summary

Define Grapheme's v1 concurrency model before the native runtime ABI (RFC-0020) is frozen. Implementation is out of scope: no compiler, runtime, or CLI code changes land with this RFC.

Tom's agreed direction synthesizes Go's lightweight tasks/channels with C#-style typed task handles and declarative structured forms — without `async`/`await` function coloring — while preserving Grapheme's deterministic ARC memory model (RFC-0016), ownership/borrowing rules (RFC-0009), and governed `state` / `mutation` / `PolicyGuard` architecture:

1. **Lightweight tasks (Go):** Cheap execution units multiplexed by the runtime across OS threads (M:N scheduling), not 1:1 OS threads.
2. **Structured concurrency first:** `parallel { ... }`, `race { ... }`, and `parallel for ... limit N { ... }` express the common fan-out, fallback, and bounded-map cases directly without manual handle plumbing.
3. **Channels (Go):** Typed `Channel<T>(capacity: N)` message-passing channels for inter-task communication and backpressure, drained with `for item in ch`.
4. **Joinable handles (`spawn` / `join` / `cancel`):** Starting independent work via `spawn` returns a typed handle in the current task scope that can be cancelled (`cancel h`) or synchronized for its result or declared `throws` error (`join h` / `join h?`), with **no `await` keyword**.
5. **No shared mutable memory:** Ordinary values remain private to one task. Crossing a task boundary hands ownership over completely by move or copy so the sender retains zero shared references — keeping value ARC refcounts **non-atomic**.
6. **Shared state through `state` and `mutation`:** Anything multiple tasks need to mutate goes through Grapheme's existing `state` / `mutation` / `StoreSession` path (and external RFC-0018 `DataDriver` / capability adapters for persistent data), never through raw locks over arbitrary user values.
7. **No function coloring:** Functions are not split into `async` and non-`async` worlds. Blocking concurrency or I/O operations suspend the running lightweight task transparently without viral signature annotations.

---

## 1. Goals and Non-Goals

### 1.1 Goals

1. Inventory how `task`, `state`, `mutation`, `StoreSession`, `PolicyGuard`, and capabilities actually execute today in `crates/grapheme-runtime`, and what the C99, LLVM, Wasm/AOT, and `capabilities/isa/` backends support.
2. Define the semantic concurrency model: lightweight task lifecycle, cooperative safepoint scheduling, value isolation across boundaries, structured forms (`parallel`, `race`, `parallel for`), channels, joinable handles (`spawn`/`join`/`cancel`), cancellation, and concurrent access to `state` under `PolicyGuard`.
3. State the exact **runtime ABI requirements** that RFC-0020's §9.5 / Stage 1 ABI freeze needs to accommodate (non-atomic value refcounts with transitive detach, per-task error channel replacing OS-thread-local storage, thread-safe/sharded telemetry, and host scheduler primitives).
4. Map the model honestly onto all five targets: Rust VM (`grapheme-runtime`), unboxed LLVM native, C99 boxed native, Wasm (`grapheme-wasm` / Stage B AOT), and the future ISA backend (`capabilities/isa/`).
5. Propose a staged implementation plan starting with a cheap, deterministic single-threaded cooperative slice (`M = 1`).
6. Record Tom's approved core syntax direction (§11.1) and keep remaining syntax and semantic trade-offs explicitly open for Tom (§11.2–§11.3).

### 1.2 Non-Goals

1. Implementing any compiler, runtime, stdlib, or CLI code in this RFC.
2. Editing RFC-0020 or deciding any of RFC-0020's §9 open questions (target ISA, object format, linker, host cut, ABI choice, or CLI flags).
3. Locking undecided syntax items beyond what Tom has explicitly approved in §11.1 (channel send/recv/close spelling, handle type name, and `select` remain open in §11.2).
4. Adding raw shared-memory primitives (`Mutex<T>`, `RwLock<T>`, `Atomic*`, lock-free shared pointers) to user-facing Grapheme core.
5. Moving RFC-0018 data (`database`, relational `query`/`mutation`, `grapheme-data/1`) out of the adapter / capability layer.
6. Pulling UI concerns (`grapheme-ui`, views, `rndr`) into Grapheme core or `grapheme-sdk`.
7. Introducing first-class closures / lambdas as a prerequisite for v1 concurrency (closures do not exist in Grapheme today; v1 must work without them while staying forward-compatible if closures are added later).

---

## 2. Code-Verified Inventory (Current Tree)

Every fact below was verified directly against the current repository (`main`).

### 2.1 `crates/grapheme-runtime` (VM, `StoreSession`, `PolicyGuard`, Capabilities)

- **Strictly synchronous today.** `crates/grapheme-runtime/Cargo.toml` has zero `tokio`, `futures`, or `async` dependencies. (Workspace-wide, `tokio` appears only in `grapheme-lsp` and optional `grapheme-stdlib` features `web`/`sql`/`surreal`, which drive local `tokio::runtime::Runtime` instances via `block_on` inside synchronous calls.)
- **`RuntimeEngine` (`crates/grapheme-runtime/src/runtime.rs`) is not `Sync`.** Its interior state uses single-threaded `Cell`/`RefCell`: `fuel_on: Cell<bool>`, `fuel: RefCell<FuelMeter>`, `data: RefCell<DataSession>`, `data_schemas: RefCell<Vec<MirDatabase>>`. Execution operates on `AgentState` (`state.rs`), running `execute_function` (`@retry`) -> `execute_function_once` (`@loop`, `@timeout`, `max_steps`, `FuelMeter`) by iterating `for block in &function.blocks { for inst in &block.instructions { ... } }`.
  - **Important execution gap:** `RuntimeEngine` does not branch on `MirBlock::terminator` (`Goto`/`Branch`/`Switch`/`Return`/`Unwind`) and treats RFC-0009 ownership instructions (`SlotInit`, `Copy`, `Move`, `Borrow`, `AggregateBorrow`, `ReleaseBorrow`, `Drop`) as no-ops (`runtime.rs:1209-1217`).
- **`StoreSession` (`crates/grapheme-runtime/src/store_session.rs`) is `Send` but not `Sync`.** Mutable session state lives in `RefCell`/`Cell`: `artifact`, `stores: RefCell<BTreeMap<String, StoreInstance>>`, `log: RefCell<VecDeque<StoreRevision>>` (capped at `REVISION_LOG_LIMIT = 1024`), `bindings`, `rendered`, `notifying: Cell<bool>`, `generation: Cell<u64>`, `bind_generation: Cell<u64>`, `inflight: RefCell<Option<String>>`, `snapshot_stamp`, `program_strings: RefCell<Arc<StringInterner>>`.
  - `StoreInstance` holds `fields: StoreFields` where `StoreFields` (`store_value.rs`) wraps `Arc<BTreeMap<String, StoreValue>>` (using `Arc::make_mut` on write) and `StoreValue` holds `Arc`-backed strings, bytes, lists, maps, sets, and records.
  - Note: `crates/grapheme-runtime/src/cow.rs` (`CowString`, `CowBytes`, `CowList`, `CowRecord`, `CowValue` using `Arc::strong_count` / `Arc::make_mut` and thread-local `COW_METRICS`) is **not** used by `RuntimeEngine` or `StoreSession` today — it is used only in `cow_allocations.rs` and `grapheme-sdk` ownership/test-block evaluation.
- **How `state`, `mutation`, and `task` execute in `StoreSession`:**
  - `apply` and `transition` lower to `core.set_fields` (`crates/grapheme-compiler/src/stores.rs`).
  - Before any `mutation` or `task`, `StoreSession::invoke_calling` checks `ensure_not_notifying()` and `check_from_states()` against current lifecycle fields.
  - **Two execution lanes:**
    1. *Typed fast path (`store_exec::execute`)* when `can_execute_typed` returns `true` (straight-line store ops: no external capabilities, no `@loop`/`@retry`/`@timeout`, no `using`, no Data IR). Checks `CapabilityPolicy::is_allowed`; does not invoke `PolicyGuard` because no external capabilities can reach this lane.
    2. *JSON `RuntimeEngine` path* for anything calling external capabilities, loops, retries, timeouts, `using`, or Data IR. Clones `ArtifactEnvelope`, populates `initial_state_current` and `initial_state_lane`, and runs a fresh `RuntimeEngine`.
  - **`mutation`:** Runs atomically against the latest committed `StoreFields`. Writes are buffered (`WriteRecorder` in JSON mode or `ExecOutput` in typed mode). On success, `commit_fields` enforces read-only (`Const`/`Derive`) and `state_machine` lifecycle transition rules, computes `diff` and `history_diff` (omitting `Transient` fields), increments `revision`, and appends a `StoreRevision`. Empty diffs do not bump revision; failed mutations commit nothing.
  - **`task` (`invoke_task` / `invoke_task_typed`):** Executes **synchronously on the calling thread**. `TaskHost` wraps `inner: &mut dyn CapabilityHost` alongside `TaskCommitSink` and `txns: Vec<TxnFrame>`:
    - Top-level `apply`/`transition` (`txns.is_empty()`) validates writes, commits a `StoreRevision` immediately, publishes to `StoreSession`, and fires `CommitObserver` synchronously (`notifying = true` blocks re-entrancy). Earlier commits persist if a later step fails.
    - Calling a `mutation` from a `task` pushes a `TxnFrame` in `enter_call`, buffers `core.set_fields` writes, and commits them as one atomic revision in `leave_call` (or discards on failure).
    - External capability calls check `CapabilityPolicy` and `PolicyGuard::check` first (refusals record a `"failed"` `EffectReceipt`), then call `inner.call(call)` and record an `"acknowledged"` or `"failed"` `EffectReceipt` for non-pure ops (`Network | Io | Secrets | State`).
    - **Existing fencing stub:** `invoke_task` captures `generation = self.generation.get()` and sets `inflight = Some(task)`. If `StoreSession::reload()` increments `generation`, `is_fenced()` cancels further `TaskHost` calls (`status: Some("cancelled")`). However, `EffectCause.generation` is always `None` (`store_session.rs:146-147, 2456` explicitly notes: *"`generation` is unset in this slice: concurrency fencing is not implemented yet."*).
- **`PolicyGuard`, `CapabilityHost`, `DataDriver`, and existing threading:**
  - `PolicyGuard` (`policy.rs`) is a plain `Clone` value struct (no internal locks). It fails closed for `sql`, `surreal`, `env`, `io`, `fs`, `net.listen`, `compiler.compile`, `exec.native`, `db.read`, `db.write` (currently empty allowlists still permit `http`, `tcp`, `smtp`, `secrets`).
  - `CapabilityHost` (`host.rs`) takes `&mut self` and has **no `Send`/`Sync` supertrait**. Consequently, `ApiRouter::serve` (`api_router.rs:378-394`) wraps `(StoreSession, Box<dyn CapabilityHost + Send>)` in a single `Arc<Mutex<...>>` while `net_http_serve` (`host_primitives.rs`) spawns an OS thread per HTTP connection and SSE stream — serializing all requests and holding the session mutex across blocking external capability I/O!
  - `DataDriver` (`data.rs`, RFC-0018) is already `Send + Sync`; `DataSession` wraps `Arc<Mutex<MemoryDataStore>>`.
  - `WasixBackend` (`wasix_backend.rs`) is already `Send + Sync` (internal `Mutex`es + `EpochWatchdog` polling thread every 5 ms).

### 2.2 Compiler, MIR, Ownership, Errors, Pipes, and Closures

- **`task` declaration:** Currently required to be declared `on <Store>` (`crates/grapheme-compiler/src/stores.rs:68-73`), allowing external capability calls + `apply`/`transition` + calls to same-store `query`/`mutation` and declared `database` ops.
- **`throws` / `fail` / `?`:** Checked in `crates/grapheme-compiler/src/statements.rs` via `Ty { success: Type, errors: BTreeSet<String> }` with built-in errors `CapabilityError` and `Timeout`. `?` is explicitly rejected on `T?` optionals (`error[question_mark]`) and enforces declared `throws` coverage (`error[undeclared_error]`). Lowers in `mir_lower.rs` to LIFO `ReleaseBorrow`/`Drop` cleanup + `MirTerminator::Unwind`.
- **Ownership & borrowing (RFC-0009):** `move`, `ref`, `ref struct`, `mut` params, and `on <param>` are parsed, checked by `ownership.rs` (binding state machine + NLL `BorrowGraph`) and `statements.rs` (`check_ref_quarantine`), lowered to `MirInst::{SlotInit, Copy, Move, Borrow, AggregateBorrow, ReleaseBorrow, Drop}`, and independently verified by `mir_verify.rs`.
- **Expression-level `|>`:** Desugared before HIR (`crates/grapheme-compiler/src/pipe_desugar.rs` and `PipeDesugarer` in `compiler/parser.gr`) by inserting LHS as the callee's first parameter (including method/associated calls) and threading trailing `?` (`lhs |> Fn()?`).
- **No closures / lambdas / function types:** Neither `grapheme.pest` / `crates/grapheme-compiler` nor `compiler/*.gr` has closures, lambdas, or first-class function types today.
- **No concurrency MIR instructions:** `MirInst` (`crates/grapheme-artifact/src/mir.rs`) has no spawn, join, channel, scope, or cancel instructions today.

### 2.3 Native Backends (C99 Boxed & LLVM Unboxed)

| Aspect | C99 Boxed (`compiler/codegen.gr`, `runtime/grapheme_rt.c`) | LLVM Unboxed (`compiler/llvm.gr`, `runtime/grapheme_llvm_rt.c`) |
| --- | --- | --- |
| `query` / `mutation` / `task` | All three lowered identically to `gr_fn_<Name>` | All three lowered identically to `define internal ... @gr_fn_<Name>` |
| `state` / `state_machine` | Lexed in `token.gr`, **not parsed** in `parser.gr` | Lexed in `token.gr`, **not parsed** in `parser.gr` |
| `Bytes` | **Not supported** (no `GR_BYTES` tag or runtime ops) | **Supported** (`GrLlList` of `u8`, `@gr_rt_bytes_*`, ARC-managed) |
| Value memory & ARC | 16-byte tagged `GrVal`; 4 MiB global bump slab (`static gr_slab_cur`, `gr_slab_rem`, plain non-atomic); `gr_dec_rc` decrements down to 1 for COW only and **never frees** | RFC-0016 real `malloc`/`realloc`/`free`; non-atomic `uint64_t rc` in `GrLlStr`, `GrLlList`, `GrLlMap`, `GrLlBoxHdr` (`hdr->rc += 1`, `rc == 1` in-place `realloc`, 32-bit magic + `GR_MAGIC_FREED` poison); generated `@gr_arc_ret_<T>` / `@gr_arc_drop_<T>` |
| `move` / `ref` / `ref struct` | `move` and `ref` are pass-throughs (`StripRef`) | `move` on locals is zero-retain + zero-on-move (`store zeroinitializer`); `mut`/`ref Self` pass `ptr`; `ref struct` lowers as `%struct.<Name>` |
| `throws` / `fail` / `?` | **Inline** `GrObj` with `"error:"` prefix inside `GrVal` (no TLS error channel) | **OS-thread-local** (`GR_RT_THREAD_LOCAL`) channel: `gr_rt_err_pending_flag`, `gr_rt_err_type_buf[128]`, `gr_rt_err_msg_buf[512]`, `gr_rt_err_payload`, `gr_rt_err_drop_fn` (`gr_rt_fail`, `gr_rt_err_*`) |
| Allocation telemetry | None | Plain non-atomic process globals: `gr_rt_stat_live_allocs`, `gr_rt_stat_live_bytes`, `gr_rt_stat_total_frees` |
| Traps / unhandled errors | `exit(1)` / `exit(2)` | `exit(1)` (`gr_rt_panic`, `gr_rt_err_panic_unhandled`) / `exit(2)` (`gr_rt_trap_max_loop`) |
| `\|>` | Desugared via `DesugarModulesPipesReport` before check/codegen | Desugared via `DesugarModulesPipesReport` before check/codegen |

### 2.4 Wasm & Stage B AOT

- **`crates/grapheme-wasm` (RFC-0006):** Single-threaded `wasm32-wasip1` binary (`_start` stdin/stdout JSON). Runs `RuntimeEngine` with `WasmStdlibHost` (Wasm-profile stdlib `core`/`json`/`csv`/`yaml`/`html` only; no `StoreSession` wiring; no threads).
- **`crates/grapheme-aot-container` (RFC-0005 Stage B):** Single-threaded `wasm32-wasip1` slim MIR walker (`walk_program`, no `StoreSession`, ownership instructions are no-ops, no `MirTerminator` branching). External capability calls return `HOST_CALL_REQUIRED`, and the host (`crates/grapheme-runtime/src/stage_b.rs`) fulfills calls and **replays from step 0** up to `MAX_HOST_ROUNDS = 64` (in-process or via Wasmtime `WasixBackend` WASI Preview 1).

### 2.5 `capabilities/isa/`

- Declarative `syntax isa` capability (`syntax.gr`, `entry.gr` verifier `ISA001`–`ISA015`) with targets `x86_64` (`abi sysv`, `abi linux`) and `aarch64` (`abi aapcs64`, `abi linux`), table-driven encoders (`x86.gr`, `aarch64.gr`), two-pass assembler (`asm.gr`), and static Linux ELF64 `ET_EXEC` emitter (`format/elf64.gr`).
- Can assemble hand-built `ir.gr::Program` demos into working Linux x86_64 and aarch64 binaries today.
- **Lowering Grapheme AST/MIR to ISA (Milestone 3) has not started.** Current ISA specs cover 64-bit integer GPRs, branches, calls, and syscalls; they do not yet encode atomic RMW/fence instructions, FP/SIMD callee-saved registers, or `ET_REL` relocatable objects.

---

## 3. Task Model

### 3.1 Separating Two Concepts: Top-Level `task` Declarations vs. Concurrent Runtime Tasks

Grapheme uses `task` as its top-level declaration kind for effectful workflows. Today `crates/grapheme-compiler/src/stores.rs:68-73` requires `on <Store>` (`task ApproveClaim(...) on Billing { ... }`), while `compiler/parser.gr` already parses `task` without `on <Store>`. Under this RFC, `on <Store>` becomes **optional** on `task` declarations so standalone effectful/concurrent tasks (`task Main`, `task ResolvePatient(id: String) -> Patient`) unify cleanly with store-bound tasks (`task ApproveClaim(...) on Billing`):

| Concept | Role | Authority |
| --- | --- | --- |
| **`task Name(...)` (standalone)** | Effectful / concurrent workflow declaration without a bound store | May call external capabilities (under `PolicyGuard`), call `database` ops, and orchestrate concurrent work (`parallel`, `race`, `parallel for`, `spawn`, channels) |
| **`task Name(...) on Store` (RFC-0007)** | Effectful workflow declaration bound to a `state` store | Everything above, plus committing `apply`/`transition` revisions to `Store` |
| **Concurrent runtime task (this RFC)** | Lightweight runtime-scheduled execution unit (goroutine / fiber) | Inherits the authority of whatever operation is launched on it and of its parent's policy scope |

Any Grapheme operation can run concurrently without changing its function signature:
- Launching a `query` runs pure computation (or a read-only snapshot query on `state` / `database`) concurrently with zero external capability grants.
- Launching a standalone `task` or `task ... on Store` runs the effectful workflow on a lightweight runtime task so network/DB/file I/O suspends that task instead of blocking an OS worker thread or holding `StoreSession`'s lock.
- Launching a `mutation ... on Store` executes that store mutation against the store's serialized writer gate and returns its result/error through the handle.

### 3.2 No Function Coloring

Functions are **never** split into `async` and non-`async` variants, and Grapheme uses **no `async` or `await` keywords**.

- A regular helper `query`, `task`, or stdlib function can call channel send/recv, `join` a handle, run `parallel`/`race`, or invoke blocking host I/O at arbitrary call depth.
- Because lightweight tasks own their own execution stack (native) or explicit frame stack (VM/Wasm), suspension is a runtime operation invisible to function types and calling conventions.
- **Store atomicity boundary (critical invariant):** A `mutation ... on Store` MUST remain **short, atomic, and non-suspending** (it cannot block on channels, `join` external handles, or invoke external capabilities). Allowing suspension mid-`mutation` would either hold per-store locks indefinitely (deadlock risk) or break single-revision atomicity. Orchestration across I/O or concurrent tasks belongs in `task` or ordinary non-`mutation` code, which invokes atomic `mutation`s to commit state transitions.
- **Pure `query` + `proof` interaction:** Determinism of `proof`-verified pure `query` functions must remain intact. Whether fork-join parallelism over pure sub-queries is allowed inside `query` in v1 (disallowing channels and non-deterministic races inside `proof` queries) or restricted to non-`proof` / `task` contexts first is tracked as an open decision in §11.3.

### 3.3 Task Lifecycle

```text
  [Created] ──(enqueue)──► [Runnable] ◄──(wake / unpark)── [Parked]
                               │                              ▲
                           (dispatch)                 (join / chan / I/O /
                               ▼                       safepoint yield)
                           [Running] ─────────────────────────┘
                               │
                     (return / fail / cancel / trap)
                               ▼
                         [Completing]  (LIFO ARC drops, scope child drain,
                               │        detach return value or error payload)
                               ▼
                         [Completed]   (result/error published into Handle)
                               │
                        (handle consumed / dropped)
                               ▼
                         [Reclaimed]   (stack & GrTaskCtx freed / pooled)
```

Invariants:
1. A task never transitions to `Completed` until **all local ARC values are dropped** (RFC-0016 LIFO cleanup) and **all structured child tasks have completed and been reclaimed**.
2. Transition from `Running` -> `Completing` -> `Completed` hands off the return value (or error payload) via the isolation barrier (§4) *before* waking any waiter on `join`.

### 3.4 Scheduling: M:N Cooperative + Safepoint Preemption

Pure OS-thread 1:1 scheduling is too heavy for Go-style fan-out (tens of thousands of concurrent tasks). Conversely, OS-signal asynchronous preemption at arbitrary machine instructions is unsafe with non-atomic ARC updates (`hdr->rc += 1` / magic checks) and foreign C FFI frames.

Grapheme therefore uses **M:N scheduling with cooperative suspension + compiler-inserted safepoint preemption** (matching Go's modern cooperative preemption model, without needing GC stack maps):

1. **Explicit suspension points:** Joining a handle (`join`), blocking channel send/receive (`for item in ch`), `select`, timers, blocking host/capability I/O, structured scope exit, and explicit yield.
2. **Safepoint preemption:** The compiler inserts a cheap poll check at loop back-edges (alongside existing `@max` and `FuelMeter` checks) and optionally function prologues: load `current_task->preempt_flag`; if non-zero, call `gr_rt_safepoint()`.
   - A lightweight monitor thread (analogous to `WasixBackend`'s `EpochWatchdog` in `wasix_backend.rs`) sets `preempt_flag` on any task running continuously past a time slice (e.g. 10 ms) or fuel quantum.
   - Because safepoints occur only at well-defined expression/statement boundaries — never mid-ARC-update or mid-C-call — stack state, ARC ownership, and error slots are always clean.
3. **M:N work-stealing architecture (G–M–P):**
   - **G (Task / `GrTask`):** Lightweight task control block, stack, per-task error channel, cancellation state, and policy handle.
   - **M (Worker OS Thread):** OS thread executing runnable tasks.
   - **P (Scheduler Slot):** Local run queue (FIFO/LIFO slot + ring buffer) and per-P allocation telemetry shard. Idle P's steal work from peers or the global queue. When an M enters a blocking foreign C/OS syscall that cannot use the async I/O poller, it hands off its P to another M so runnable tasks never stall.
   - **Stage 1 degenerate case (`M = 1, P = 1`):** Single-threaded cooperative scheduling uses the exact same `GrTask` lifecycle and park/unpark state machine with zero locks and deterministic execution order.

---

## 4. Value Transfer & Non-Atomic ARC Isolation

This section is the linchpin that lets Grapheme combine **multi-threaded M:N tasks** with **RFC-0016 non-atomic `uint64_t rc`** (`hdr->rc += 1`, `rc == 1` in-place COW growth).

### 4.1 The Subtle Trap in RFC-0009 `move`

RFC-0009 §1.2 explicitly establishes:
> *"`move` does **not** guarantee `RC == 1`. If an earlier copy (`let snapshot = a`) still shares the underlying storage, `RC` remains whatever it was (`>= 2`) and COW still applies on mutation."*

Therefore, statically checking `move a` is **not sufficient** by itself to hand a pointer to another OS thread:
- `a` may have `rc == 2` because an earlier `let snapshot = a` is still live in the sender task.
- Or `a` may be a uniquely owned `List<String>` (`list->rc == 1`), while element `a[0]` is a `String` with `rc == 2` shared with a local variable in the sender task.

If both the sender task (on OS thread M1) and the receiver task (on OS thread M2) hold pointers to the same ARC header, non-atomic `hdr->rc += 1` / `hdr->rc -= 1` produces a data race, corrupting refcounts and breaking RFC-0016 determinism.

### 4.2 Admissibility: What May Cross a Task Boundary

Every task boundary — **spawn arguments**, **channel send/receive**, **handle return value**, and **propagated `throws` error payload** — enforces static admissibility at compile time:

| Category | Examples | Allowed Across Task Boundary? | Mechanism |
| --- | --- | --- | --- |
| **Trivial scalars** | `Int`, `Float`, `f32`, `u8..u64`, `i8..i64`, `usize`, `isize`, `Bool`, `Char`, `None`, `Void`, `Id<T>`, unit `enum` | **Yes** | Bitwise copy; zero heap refs |
| **Owned ARC & composite values** | `String`, `Bytes`, `[T]`, `Map<K, V>`, `Set<K>`, regular `struct`, `enum`, `error`, tuples, `T?` (whose fields are transitively sendable) | **Yes** | Full ownership handoff via **Move-or-Copy + Transitive Detach** (§4.3) |
| **Concurrency primitives** | Channel endpoints, joinable handles, cancellation tokens | **Yes** | Synchronized runtime control blocks (atomic RC / internal lock, distinct from value ARC) |
| **Store / session handles** | Opaque reference to a `state` store / `StoreSession` | **Yes** | Synchronized store proxy routed through `state` / `mutation` (§7) |
| **Scoped borrows** | `ref T`, `ref struct`, `mut` parameter references | **No** (compile error `error[ref_escape]`) | Quarantined to task call stack (RFC-0009 Principle 4 & §3.2) |
| **Thread-affine / non-sendable host resources** | Future pinned FFI / UI handles | **No** (compile error `error[not_sendable]`) | Pinned to owning host/thread |

**No closures today:** Because Grapheme has no closures yet, v1 tasks spawn either a **named operation with explicit arguments** or a **compiler-outlined block** whose captured outer bindings are statically gathered and passed through the exact same admissibility and handoff rules (`ref`/`ref struct`/`mut` captures rejected with `error[ref_escape]`). If closures are added later, escaping task closures follow the same rule.

### 4.3 Runtime Isolation Guarantee: Transitive Detach on Handoff

To guarantee **zero shared ARC references** between sender and receiver while keeping `rc` non-atomic, every owned ARC value crossing a task boundary passes through a **Detach** step executed **on the sender's thread before the synchronization release barrier**:

```text
detach(val):
  1. If val is a scalar or null/empty handle: no-op.
  2. If val is a leaf ARC object (GrLlStr, Bytes, POD GrLlList where elem_retain == NULL,
     POD GrLlMap where key/val_retain == NULL):
     - If hdr->rc == RC_IMMORTAL (future static .rodata literal): no-op (never mutated).
     - If hdr->rc == 1: O(1) ZERO-COPY HANDOFF! (Sender already moved its sole handle.)
     - If hdr->rc > 1: clone into a fresh rc == 1 object, decrement old hdr->rc -= 1
       on the sender's thread, return the fresh clone.
  3. If val is a container/box/composite with ARC children (List<String>, Map<K, V>,
     struct/enum/error with ARC fields, GrLlBoxHdr):
     - Ensure container/box itself has rc == 1 (clone container + decrement old rc if rc > 1).
     - Recursively detach every child slot in place via generated `@gr_arc_detach_<T>`
       (so unique sub-objects stay zero-copy, and only shared sub-objects with rc > 1
       are cloned and released on the sender's thread).
```

**Why this is mathematically data-race-free with non-atomic `rc`:**
1. **Sender-only mutations before handoff:** Every check of `hdr->rc` and every decrement of shared `hdr->rc` (`rc > 1`) executes strictly on the sender task while the sender owns its references, **before** the atomic release-barrier (`Release` store / channel lock unlock / spawn enqueue).
2. **Disjoint ownership after handoff:** Every reachable ARC object inside the handed-off graph has `rc == 1` (or `RC_IMMORTAL` read-only) and zero pointers reachable from the sender or any other task.
3. **Receiver-only mutations after handoff:** After the receiver crosses the matching acquire-barrier (`Acquire` load / channel lock acquire / task start), only the receiver task can read or mutate `rc` on those objects.
4. **Zero-copy fast path with `move`:**
   - Passing `move buf` for a uniquely owned `String`, `Bytes`, or `[Int]` (10 MB byte buffer, 1M ints) hits case 2 with `hdr->rc == 1` — **$O(1)$ pointer handoff with zero bytes copied!**
   - Passing a non-moved binding `send(buf)` retains `buf` (`rc` becomes `2`) and detaches into a fresh `rc == 1` copy, leaving the sender's `buf` intact and completely isolated.
   - When a task finishes and returns a local value (or propagates an unhandled `throws` error box), `EmitDropScopesFrom(0)` runs **before** detach/publish, so local bindings have already dropped their references and the return/error payload is almost always already `rc == 1` (zero-copy!).
5. **Compile-time elision & future optimization:**
   - If the compiler proves a value is freshly constructed or has no aliases, it can elide the detach walk completely.
   - A 1-bit `UNIQUE_TREE` flag can optionally live in the existing `uint32_t _pad` field of `GrLlList` / `GrLlBoxHdr` (and alignment padding in `GrLlMap`) later to make even nested-container uniqueness checks $O(1)$, without changing object sizes.

---

## 5. Structured Forms, Channels, and Joinable Handles

### 5.1 Normative Surface Example (Agreed with Tom)

Grapheme's concurrency surface favors declarative structured blocks (`parallel`, `race`, `parallel for ... limit N`) for the common cases and explicit `spawn` / `join` / `cancel` + `Channel<T>` when fine-grained task lifetime or streaming is needed — with **no `async`/`await` keywords**. All arms and spawn targets are ordinary Grapheme expressions (so `|>` and `?` compose naturally everywhere):

```gr
task ResolvePatient(id: String) -> Patient throws RegistryError {
    // First-success fallback: losing arms are cancelled and drained on win;
    // if one arm throws while another is still running, race keeps waiting.
    return race {
        PrimaryRegistry.Find(id)?
        SecondaryRegistry.Find(id)?
    }
}

task SynchronizePatient(id: String) -> Receipt throws SyncError {
    // Concurrent, independently typed operations -> anonymous record (or `parallel Context { ... }`).
    let context = parallel {
        patient: ResolvePatient(id)?
        medications: Pharmacy.GetMedications(id)?
        claims: Billing.GetClaims(id)?
    }

    // Sequential dependency.
    let reconciled = Reconcile(
        context.patient,
        context.medications,
        context.claims
    )

    // Starts independently within the current task scope.
    // Passing `reconciled` without `move` detaches an isolated copy for Audit.Record
    // while SynchronizePatient keeps its own binding for Pharmacy.Submit.
    let audit = spawn Audit.Record(reconciled)

    // Suspends the lightweight task during I/O without blocking an OS worker thread.
    let receipt = Pharmacy.Submit(reconciled)?

    // Explicit synchronization (`join` consumes `audit`; tighter than `?`).
    join audit?

    return receipt
}

task SynchronizeBatch(ids: [String]) -> [Receipt] throws SyncError {
    // Order-preserving bounded concurrent map.
    return parallel for id in ids limit 16 {
        SynchronizePatient(id)?
    }
}

task WatchEvents(events: Channel<Event>) {
    // Drains until `events` is closed or this task is cancelled.
    for event in events {
        ProcessEvent(event)
    }
}

task Main() throws SyncError {
    let events = Channel<Event>(capacity: 256)

    let listener = spawn WatchEvents(events)

    let patients = Registry.PendingPatients()?
    let receipts = SynchronizeBatch(patients)?

    Archive.Save(receipts)?

    // `cancel` borrows `listener`; `join` waits for clean unwind and consumes it.
    cancel listener
    join listener
}
```

### 5.2 Structured Concurrency Expressions (`parallel`, `race`, `parallel for`)

Each structured form opens an implicit lexical task scope (§6.1), transfers captured inputs by move/detach (§4.3), and guarantees all child tasks finish unwinding and drop their ARC memory before the expression returns:

- **`parallel { field: expr, ... }` and `parallel StructName { field: expr, ... }`:**
  - Runs every labeled arm concurrently inside an implicit structured scope.
  - Produces a compiler-synthesized local anonymous record type (e.g. `context.patient`, `context.medications`, `context.claims`) — or constructs the named nominal `struct` directly when `StructName` is given (`parallel Context { ... }`).
  - **Fail-fast cancellation:** If any arm fails (`throws` / `?`), all sibling arms are immediately signalled for cancellation and drained before propagating the error.
- **`race { expr, ... }`:**
  - Runs all arms concurrently; all arms must unify to a common result type `T`.
  - **First-success fallback:** The first arm to succeed wins; all other arms are immediately cancelled and drained before `race` returns `T`. If an arm fails with a declared `throws` error while one or more sibling arms are still running, `race` keeps waiting for a surviving arm to succeed and propagates an error only if *all* arms fail.
- **`parallel for item in iterable [limit N] { expr }`:**
  - Bounded concurrent map over `iterable`, returning `[T]` in the **original input order** (never scrambled by completion order).
  - Optional `limit N` enforces a semaphore/concurrency bound so large inputs cannot spawn unbounded tasks.
  - **Fail-fast cancellation:** If any iteration fails (`throws` / `?`), remaining unstarted items are skipped and all in-flight iterations are cancelled and drained before propagating the error.

### 5.3 Channels (`Channel<T>`)

Channels provide typed Go-style message passing between tasks with explicit backpressure:

- **Construction & buffering:**
  - **Unbuffered (`Channel<T>()` / `capacity: 0`):** Synchronous rendezvous — sender parks until a receiver arrives, transferring the detached value directly.
  - **Bounded buffered (`Channel<T>(capacity: N)` where `N > 0`):** Fixed-capacity ring buffer — sender proceeds without parking while `len < N` and parks when full; receiver parks when empty.
  - **No unbounded channels by default:** Unbounded queues violate RFC-0016's bounded-memory design goal; backpressure is explicit.
- **Iteration & closing:**
  - `for item in ch { ... }` drains items in FIFO order and exits cleanly when `ch` is closed and drained — or when the receiving task is cooperatively cancelled (`cancel listener` wakes a blocked `for event in events` loop immediately!).
  - Closing a channel marks it closed and wakes all parked receivers and senders. Receiving from a closed, empty channel returns `None` (using Grapheme's native `T?` optional rather than Go's `(zero, ok)` pair).
  - **Sending on a closed channel:** Recommended v1 behavior is a typed built-in error (`throws ChannelClosed`) rather than a hard process panic, matching Grapheme's fail-closed `throws` / `?` model (open decision in §11.3).
  - **Closing an already-closed channel:** Recommended idempotent no-op so cleanup paths stay simple under cancellation.
- **Channel control block & endpoints:**
  - Runtime `GrChannel` is a synchronized control block (mutex + wait queues + ring buffer + atomic handle refcount — completely separate from value ARC).
  - Send/recv/close spelling (methods vs operators) and whether optional split `Sender<T>` / `Receiver<T>` views are exposed alongside `Channel<T>` remain open for Tom in §11.2.
- **Multiplexing (`select`):**
  - Blocking wait across multiple channel operations (sends, receives), timeouts, and cancellation — picking one ready arm fairly (pseudo-random tie-breaking when multiple arms are ready, like Go). Planned for Stage 3 once core channels stabilize; syntax open in §11.2.

### 5.4 Joinable Handles (`spawn`, `join`, `cancel`)

Starting concurrent work with `spawn <expr>` launches a lightweight task attached to the **current enclosing task scope** and returns a typed handle (carrying both result type `T` and the target's declared `throws` error set `E1 | E2`):

- **Ownership of handle operations (`cancel` borrows, `join` consumes):**
  - `cancel h` signals cooperative cancellation to the task behind `h` **without consuming `h`** (borrows `ref Handle<T>`), enabling the standard shutdown idiom `cancel listener; join listener`.
  - `join h` suspends until the task completes, **consumes `h`**, and transfers `T` directly into the caller with zero extra copy (single-consumer move semantics). Re-joining a consumed handle is statically rejected by RFC-0009 `error[use_after_move]`.
- **Typed `throws` propagation and `?` precedence:**
  - If `Audit.Record(r)` declares `throws AuditError`, then `join audit` has expression type `Void | AuditError` (the exact `Ty { success, errors }` representation already in `crates/grapheme-compiler/src/statements.rs`).
  - **Precedence rule:** Prefix `join` binds **tighter than postfix `?`**, so `join audit?` parses unambiguously as `(join audit)?` — propagating `AuditError` through the enclosing operation's `throws` clause (`error[undeclared_error]`), and `match join audit { ... }` catches individual error variants identically to a direct call.
  - Joining a cancelled task after `cancel h` completes cleanly when the task catches/exits on cancellation (as in `for event in events`) or surfaces the built-in `Cancelled` error if the task unwound with `Cancelled` (parallel to existing built-in `Timeout` and `CapabilityError`).
- **Fatal traps / panics in child tasks:**
  - Typed `throws` errors propagate normally via `join`.
  - Unrecoverable traps (`gr_rt_panic`, `@max` loop bound, fuel exhaustion, OOM):
    - In governed `RuntimeEngine` / `StoreSession` hosts: MUST NOT call `exit(1)` and kill the host process; instead, trap the child task cleanly, cancel siblings in its structured scope, and surface a `RuntimeError` to the parent/session.
    - In standalone native binaries: fail-fast trap (or escalate to parent scope cancellation + exit).

---

## 6. Cancellation and Structured Concurrency

### 6.1 Structured Concurrency by Default

Child tasks are **tied to their enclosing scope** by default — no silent fire-and-forget orphan tasks that outlive their parent, touch freed session state, or leak ARC memory:

1. Every `spawn` attaches to the enclosing lexical block/function task scope; `parallel`, `race`, and `parallel for` each create their own tight implicit structured scope.
2. When a task scope exits — normally, via early `return`, via `fail` / `?`, or because the parent itself was cancelled:
   - Any unjoined child tasks still running in that scope are **automatically signalled for cancellation**.
   - The scope **waits until every child has unwound, dropped its ARC memory, and reached `Completed`** before control leaves the scope.
3. **Zero-leak preservation:** Because no child task can escape `Main` or a `StoreSession` unjoined, RFC-0016's strict invariant (`gr_rt_live_allocs() == 0` and `gr_rt_live_bytes() == 0` at exit) holds for concurrent programs as well as sequential ones!
4. **Long-lived application tasks (`StoreSession`):** Tasks launched by UI actions or HTTP routes attach to the **`StoreSession`'s supervisor scope**. Calling `StoreSession::reload()` or dropping the `StoreSession` cancels all in-flight tasks for that session and drains them cleanly.
5. **Explicit detached tasks:** Whether v1 forbids detached tasks entirely (structured + session-scoped only) or provides an explicit opt-in detached spawn is an open decision for Tom (§11.3).

### 6.2 Cooperative Cancellation Mechanics

Tasks are **never** killed asynchronously mid-instruction (which would leak ARC heap blocks, corrupt allocator locks, or leave `StoreSession` / I/O half-mutated). Cancellation is strictly **cooperative**:

- **Hierarchical cancellation token:** Each `GrTask` carries an atomic cancellation state (`Running | CancelRequested | Cancelled`) linked to its parent scope's token. Cancelling a parent (or calling `cancel h`) sets `CancelRequested` across its descendant tree and wakes any parked descendant immediately.
- **Cancellation checkpoints:**
  1. **Concurrency operations:** `join`, channel send/recv, `for item in ch`, `select`, and sleep/timers check cancellation on entry and wake immediately when cancelled while parked.
  2. **Blocking capabilities & host I/O:** Capability adapters (`http`, `sql`, `net`, `DataDriver`, Wasmtime `EpochWatchdog`) receive the task's cancellation token/handle so in-flight network/DB calls abort promptly instead of hanging until timeout.
  3. **Safepoint polls (optional / configurable, §11.3):** Loop back-edge safepoints can check cancellation (or user code can poll explicitly) so CPU-bound loops respond promptly to cancellation.
- **Deterministic unwinding:**
  - Observing cancellation at a checkpoint raises the built-in `Cancelled` error through the **exact same per-task error channel** used by `fail` / `?` (while `for item in ch` treats cancellation as clean loop termination unless inside a throwing sub-call).
  - Existing LIFO scope-exit drop code (`EmitDropScopesFrom(0)` in `compiler/llvm.gr`, `MirTerminator::Unwind` in `mir_lower.rs`) runs automatically, releasing every local ARC value deterministically.
  - Inside a `StoreSession` `task`: any open `TxnFrame` (nested `mutation`) is discarded without committing; earlier committed top-level `apply` revisions remain (matching RFC-0007); any subsequent `apply` or capability call is fenced and rejected (`status: "cancelled"`).

---

## 7. Shared State, `StoreSession`, `PolicyGuard`, and Capabilities

### 7.1 Shared Mutable State = `state` + `mutation` (and External Data Adapters)

Ordinary structs, lists, and maps are strictly task-private. Whenever multiple concurrent tasks need to read or update shared mutable application state, they go through:

1. **`state` stores + `mutation` / `apply` / `transition`** for in-memory reactive/application state (`StoreSession`), or
2. **`database` + relational `query` / `mutation`** via RFC-0018 `DataDriver` / `grapheme.capability/v1` adapters for persistent state (kept strictly at the adapter/capability layer).

### 7.2 Concurrent `StoreSession` Execution Model

Today's `StoreSession` (`store_session.rs`) uses `RefCell`/`Cell` (not `Sync`), and `ApiRouter::serve` (`api_router.rs`) serializes all HTTP traffic behind a single `Arc<Mutex<(StoreSession, CapabilityHost)>>` — holding that lock across slow external I/O. Under this RFC:

- **Per-store state isolation:** Each `StoreInstance` (`fields: StoreFields`, `revision: u64`, revision log) is guarded by its own per-store synchronization gate (per-store `RwLock`/mutex or store actor), while `session.generation` becomes `AtomicU64`. Unrelated stores never contend with each other.
- **Snapshot reads (non-blocking):** `StoreFields` is already an immutable `Arc<BTreeMap<String, StoreValue>>` snapshot. Concurrent `query on Store` calls and `$field` reads inside `task`s clone the `Arc` (or detach on native) in $O(1)$ without blocking writers or seeing torn partial state.
- **Serialized atomic mutations:** Every `mutation on Store` (and every `apply`/`transition` commit inside a `task`) acquires the target store's write gate briefly, validates `from_states` and `state_machine` lifecycle edges against the **latest committed revision** (not a stale snapshot from before an HTTP call), computes `diff`/`history_diff`, increments `revision`, and publishes the new `StoreFields` snapshot.
  - Because `mutation` cannot suspend or call external capabilities (§3.2), the write gate is held for microseconds only.
  - Conflicting concurrent lifecycle transitions (e.g., two tasks racing `Pending -> Approved`) are resolved deterministically at commit time: the first commits, and the second fails its `from_states` / lifecycle check cleanly.
- **Lock-free external I/O in `task`s:** A `task on Store` executes external capability calls **without holding the store write gate**. Other tasks, queries, and HTTP requests proceed concurrently while I/O is in flight.
- **Real concurrency fencing (`EffectCause.generation` + `task_id`):**
  - Completes the stub noted at `store_session.rs:146-147`. Each concurrent `task` receives a unique `task_id` and captures `session_generation` at start.
  - `EffectReceipt` stamps both `task_id` and `generation` in `EffectCause`.
  - If `StoreSession::reload()` bumps `generation` (or a concurrency policy such as "cancel previous" cancels an older instance of the same task), `TaskHost` cancels/fences the stale task before it executes further capabilities or commits stale writes.
- **Observer notification without deadlocks:** `CommitObserver` callbacks run **outside** the store write gate (preserving revision order via an observer queue or post-unlock dispatch) so observers that query state or launch follow-up tasks never deadlock or hit `notifying` re-entrancy errors.

### 7.3 `PolicyGuard`, Capabilities, and Fuel

- **Immutable shared `PolicyGuard`:** `PolicyGuard` (`policy.rs`) is already plain value data. Wrapping it in `Arc<PolicyGuard>` allows zero-lock concurrent policy checks across all tasks.
- **Monotonic inheritance & attenuation:** Every child task inherits its parent's `CapabilityPolicy` and `PolicyGuard`. A child can **never** acquire grants its parent lacks; future scoped spawning can narrow (attenuate) grants for untrusted sub-tasks. Pure `query` tasks receive empty external capability grants.
- **Thread-safe `CapabilityHost` boundary:**
  - Today `CapabilityHost::call(&mut self, ...)` requires `&mut self` with no `Send`/`Sync` bound (`host.rs`).
  - For concurrent execution, `grapheme-runtime` will introduce a thread-safe host contract (`ConcurrentCapabilityHost: Send + Sync` taking `&self` + a cancellation handle, or equivalent evolution) alongside a **compatibility mutex/actor adapter** for existing `&mut dyn CapabilityHost` embedders so existing SDK callers keep working without forced breaking changes.
- **RFC-0018 `DataDriver`:** Already `Send + Sync` (`data.rs`). Concurrent tasks running `query on DB` / `mutation on DB` enforce `PolicyGuard::check_db_read`/`check_db_write` and dispatch directly to the thread-safe `DataDriver` (`InMemoryDataDriver`, `sqlx` pool in `grapheme-stdlib`, or mounted `grapheme.capability/v1` adapter).
- **Per-task fuel & `@timeout`:** Replace single-threaded `RefCell<FuelMeter>` on `RuntimeEngine` with per-task fuel budgets (drawn in chunks from an atomic shared ceiling when a global cap is configured) so concurrent tasks cannot starve or race on fuel accounting.

---

## 8. ABI Requirements for RFC-0020 (Pre-Freeze Input)

> **Boundary note:** This section specifies what **concurrency requires** from the native runtime ABI so RFC-0020's Stage 1 ABI freeze does not bake in concurrency-hostile assumptions. It **does not edit RFC-0020** and **does not decide** any open question in RFC-0020 §9 (including §9.5 ABI choice, §9.1 ISA, §9.2 object format, §9.6 host cut, or §9.7 syntax).

### 8.1 Keep Value Refcounts Non-Atomic + Add Detach Hooks

1. **Non-atomic value ARC stays intact:** `GrLlStr`, `GrLlList`, `GrLlMap`, `GrLlBoxHdr` (and any Grapheme-hosted equivalent under RFC-0020) MUST keep plain non-atomic `uint64_t rc` (`hdr->rc += 1`, `rc == 1` in-place `realloc`). Ordinary single-task string/collection/AST code pays **zero** atomic RMW cost.
2. **Detach hook ABI:** Alongside the existing `GrLlElemFn` retain/drop hooks (`@gr_arc_ret_<T>`, `@gr_arc_drop_<T>` in `compiler/llvm.gr`), the runtime ABI reserves a per-type detach hook (`typedef void (*GrLlDetachFn)(void *elem_ptr);` -> `@gr_arc_detach_<T>`) and container detach helpers (`gr_rt_str_detach`, `gr_rt_list_detach`, `gr_rt_map_detach`, `gr_rt_box_detach`). Every value transferred across a task boundary runs detach on the sender's thread prior to handoff (§4.3).
3. **Reserve immortal literal sentinel (`RC_IMMORTAL`):** Reserve `UINT64_MAX` as a read-only static literal sentinel in `rc` so future static `.rodata` strings/constants emitted by LLVM or a direct ISA backend can be retained, released, and sent across tasks with zero writes to `hdr->rc` and zero copies.
4. **Separate ABI class for synchronized runtime objects:** `GrTask`, `GrChannel`, `GrHandle`, `GrCancelToken`, and `GrStore` are opaque runtime-owned handles with explicit atomic refcounts and synchronization — they never share object headers or magic numbers with non-atomic value ARC objects.

### 8.2 Replace OS-Thread-Local Error Channel & Global Telemetry with Per-Task / Per-Worker State

Audit of `runtime/grapheme_llvm_rt.c` reveals three global/TLS assumptions that MUST be addressed before freezing the Stage 1 ABI:

| Current symbol / mechanism (`runtime/grapheme_llvm_rt.c`) | Current storage | Why it breaks M:N tasks | Required ABI shape |
| --- | --- | --- | --- |
| `gr_rt_err_pending_flag`, `gr_rt_err_type_buf[128]`, `gr_rt_err_msg_buf[512]`, `gr_rt_err_payload`, `gr_rt_err_drop_fn` (`:60-64`) | `GR_RT_THREAD_LOCAL` (OS thread TLS) | Multiplexed tasks on one OS thread clobber each other's pending error; a task migrating from OS thread M1 to M2 loses its TLS error slot | Store `GrErrSlot` **inside `GrTaskCtx`** (per-task control block). `gr_rt_fail` / `gr_rt_err_*` access `gr_rt_current_task()->err`. Existing `@gr_rt_fail` / `@gr_rt_err_*` call signatures remain backwards-compatible! |
| `gr_rt_stat_live_allocs`, `gr_rt_stat_live_bytes`, `gr_rt_stat_total_frees` (`:154-156`) | Plain non-atomic `static int64_t` globals | Data race under concurrent `malloc`/`free` across worker threads; corrupts RFC-0016 `live_allocs == 0` checks | Per-worker (per-P) `int64_t` shards summed on read by `gr_rt_live_allocs()` / `gr_rt_live_bytes()` / `gr_rt_total_frees()`, OR relaxed atomic counters (per-P shards avoid hot-path cache-line bouncing). |
| `gr_rt_panic`, `gr_rt_trap_max_loop`, `gr_rt_err_panic_unhandled` (`:30-38, 132-136`) | Direct `exit(1)` / `exit(2)` | Kills the entire host process (breaking embedded hosts and structured task isolation) | Route through a per-task/runtime trap hook on `GrTaskCtx` (defaulting to process `exit` in standalone CLI binaries; failing/unwinding the task cleanly in managed/embedded runtimes). |

**Accessing `GrTaskCtx`:**
- **Baseline (zero calling-convention churn):** Maintain a single OS-TLS pointer `GR_RT_THREAD_LOCAL GrTaskCtx *gr_tls_current_task` updated atomically on every `gr_host_ctx_switch` (with a static fallback `gr_main_task_ctx` for single-threaded binaries that never start the scheduler!). All existing `@gr_rt_fail` / `@gr_rt_err_*` / `@gr_rt_safepoint` symbols keep their exact C signatures, and `@gr_fn_*` calling conventions in `compiler/llvm.gr` do not need a hidden context parameter in Stage 1.
- **Optional future optimization (for direct ISA / LLVM):** Pinning `GrTaskCtx*` in a dedicated callee-saved register (or TLS base offset) can accelerate safepoint polls (`load [ctx + PREEMPT_OFF]; test; jnz slow_path`) without changing the semantic contract.
- **Note on C99 boxed runtime (`runtime/grapheme_rt.c:18-19`):** Its only mutable globals are `static gr_slab_cur` and `static gr_slab_rem` (errors are already inline `GrVal`s). If C99 ever runs multi-threaded tasks, slab allocation must move to per-worker slabs or real heap allocation (§9.1).

### 8.3 Host Primitives Needed by the Scheduler (Extending RFC-0020 §5.4)

RFC-0020 §5.4 inventories 9 host primitives for a single-threaded value runtime (process entry, raw memory, byte buffers, panic/abort, stdout/stderr, CLI file I/O, env, linker symbols, capability/data adapters). Concurrency adds **6 minimal host primitives** to that host shim — small enough to stay in a thin C/assembly host shim while allowing the scheduler, channels, and handles themselves to be written in C, Rust, or Grapheme:

| # | Host Primitive | Responsibility | Notes / Portability |
| --- | --- | --- | --- |
| **1** | **Guarded task stacks** | Allocate/free virtual stack memory with a non-accessible guard page (`mmap`+`mprotect` on Unix, `VirtualAlloc`+`PAGE_GUARD` on Windows); return stack top aligned to 16 bytes | Virtually-reserved guarded stacks (e.g. 64–256 KiB reserve, OS lazy commit) avoid Go-style stack copying, so **no GC stack maps are needed** and C FFI pointers on the stack remain valid. |
| **2** | **Context switch** | `gr_host_ctx_init(ctx, stack_top, entry, arg)` and `gr_host_ctx_switch(from, to)` saving/restoring **callee-saved registers only** | ~30 lines of assembly per ISA: SysV AMD64 (`rbx, rbp, r12-r15, rsp, rip`, MXCSR/x87 CW), Windows x64 (`+ rdi, rsi, xmm6-xmm15`), AAPCS64 (`x19-x30, sp, d8-d15`). |
| **3** | **OS threads, parking & atomics** | Spawn/join worker OS threads (`pthread_create` / `_beginthreadex`), OS thread park/unpark (`futex` / `ulock` / `WaitOnAddress` / `pthread_cond`), atomic RMW + acquire/release fences, and one OS TLS slot (`gr_tls_current_task`) | Used *only* by the scheduler, channels, handles, cancellation tokens, and store gates — never by ordinary value ARC. |
| **4** | **Non-blocking I/O poller & monotonic clock** | Event readiness poller (`epoll` / `io_uring` on Linux, `kqueue` on macOS/BSD, IOCP on Windows) + monotonic timer (`clock_gettime` / `QueryPerformanceCounter`) | Parks lightweight tasks on socket/pipe/timer readiness instead of blocking worker OS threads; blocking libc calls (e.g. DNS, synchronous file I/O) offload to a bounded blocking-call thread pool. |
| **5** | **Thread-safe raw allocator** | Concurrent `malloc` / `realloc` / `free` across worker OS threads | Standard platform `malloc` / jemalloc / mimalloc already satisfies this; C99's global bump slab does not. |
| **6** | **Safepoint watchdog timer** | Single background timer thread (or OS timer) setting `task->preempt_flag = 1` on tasks exceeding their slice | Cooperative preemption with **zero OS signals** (`SIGURG`/`SIGALRM` avoided completely). Mirrors `WasixBackend::EpochWatchdog`. |

**Stage 1 (`M = 1`) subset:** A single-threaded cooperative runtime needs **only (1) stacks, (2) context switch, and monotonic clock/poller** — zero OS worker threads, zero futexes, and zero atomic contention!

---

## 9. Backend Coverage

| Backend | Concurrency Execution Mechanism | Value Handoff | Shared `state` & Policy | Target Stage |
| --- | --- | --- | --- | --- |
| **Rust VM (`grapheme-runtime`)** | Explicit frame-stack / CFG MIR green-task scheduler (upgrades `RuntimeEngine` to interpret `MirTerminator` CFGs) | `StoreValue` / `CowValue` enforce identical isolation semantics (`detach` / unique check on transfer) | Per-store synchronized `StoreSession` + `Arc<PolicyGuard>` + concurrent `CapabilityHost` + `EffectCause` fencing | **Stage 1 (`M=1`) -> Stage 2 (`StoreSession`) -> Stage 3 (`M>1`)** |
| **Unboxed LLVM (`compiler/llvm.gr`, `grapheme_llvm_rt.c`)** | Stackful lightweight tasks (`gr_host_ctx_switch` + guarded stacks) in **new** runtime files; loop safepoints | Non-atomic `uint64_t rc` + generated `@gr_arc_detach_<T>` (`DrainArcHookQueue`) | Closed value programs by default; governed `state`/capabilities via host ABI if mounted later | **Stage 1 (`M=1`) -> Stage 3 (`M>1`)** |
| **C99 Boxed (`compiler/codegen.gr`, `grapheme_rt.c`)** | Optional Stage 1 single-threaded cooperative shim only (non-freeing 4 MiB global bump slab is unsuitable for long-lived multi-threaded servers) | Inline `GrVal` errors; bump slab prevents reclamation | No `state` support in C99 backend today | **Stage 1 optional / scoped out of M:N (§11.3)** |
| **Wasm (`grapheme-wasm`, Stage B AOT)** | Single-threaded cooperative scheduler (`M = 1`) on `wasm32-wasip1` — **no `wasm-threads` or Wasm stack-switching required** | Same MIR-level isolation semantics | Single-threaded cooperative `StoreSession` / resumable host-call yield replacing Stage B step-0 replay | **Stage 4** |
| **Future ISA Backend (`capabilities/isa/`, RFC-0020)** | Same stackful ABI as LLVM (`GrTaskCtx`, `gr_host_ctx_switch`, `gr_rt_detach_*`, loop safepoints) | Same non-atomic `uint64_t rc` + detach hooks | Follows RFC-0020 §8 (capabilities via host boundary) | **Stage 4 (after Grapheme-to-ISA Milestone 3 lowering)** |

### 9.1 Notes per Backend

- **VM (`grapheme-runtime`):** Requires completing CFG MIR execution (`MirTerminator::{Goto, Branch, Switch, Return, Unwind}`) in `RuntimeEngine` so tasks can suspend and resume cleanly across explicit call frames without holding Rust OS-thread stack frames hostage. Because `StoreSession`, `PolicyGuard`, `DataDriver`, and `test` blocks all live here, the VM is the canonical semantic oracle for differential tests.
- **LLVM (`compiler/llvm.gr`):** Preserves RFC-0015 / RFC-0016's byte-for-byte fixed-point bootstrap (`stage1.ll == stage2.ll == stage3.ll`) by placing the concurrency runtime in **new files** (e.g. `runtime/grapheme_conc_rt.c` + ISA context-switch assembly) and keeping `compiler/llvm.gr`'s existing single-threaded bootstrap modules unaffected until opted in. Because tasks are stackful, LLVM needs **no coroutine splitting pass** (`llvm.coro.*`) and supports zero-coloring suspension across arbitrary call depth.
- **C99 (`compiler/codegen.gr`):** Its job is the tiny, portable C99 compiler bootstrap (`stage1.c == stage2.c == stage3.c`). Multi-threaded M:N concurrency on a non-freeing global bump allocator would leak unbounded memory and require rewriting `grapheme_rt.c`. Recommended scope: keep C99 single-threaded (with optional Stage 1 cooperative support if desired for differential tests) and focus full M:N native concurrency on the LLVM + future ISA/Grapheme-hosted unboxed ABI (§11.3).
- **Wasm (`grapheme-wasm`, `grapheme-aot-container`):** Because Grapheme's concurrency semantics have no shared mutable memory and `M = 1` cooperative scheduling is a first-class mode of the model, WASI Preview 1 (`wasm32-wasip1`) can run concurrent Grapheme programs deterministically with zero OS threads. Note that Stage B's current `MAX_HOST_ROUNDS = 64` step-0 replay (`stage_b.rs`) cannot represent interleaved non-idempotent concurrent host calls cleanly; Stage 4 should replace replay with a resumable host-yield envelope (or WASI Preview 2 `wasi:io/poll` when adopted).
- **Future ISA Backend (`capabilities/isa/`):** Because guarded virtual stacks require no GC stack maps and the concurrency runtime exposes a clean C ABI (`GrTaskCtx`, `gr_rt_*`, `gr_host_ctx_switch`), the future ISA backend gains full concurrency simply by targeting the frozen RFC-0020 ABI plus emitting a 3-instruction safepoint poll at loop back-edges (already encodable in `x86.gr` and `aarch64.gr`). Self-hosting `gr_host_ctx_switch` or the scheduler itself in `capabilities/isa/` later would additionally need FP/SIMD callee-saved save/restore and atomic RMW/fence encodings added to `targets/x86_64.gr` and `targets/aarch64.gr`.

---

## 10. Staged Rollout Plan

No code changes are authorized until Tom resolves the remaining open decisions in §11.2–§11.3. Each stage is a small, independently testable slice that preserves existing bootstraps and RFC-0016 zero-leak gates.

### Stage 0 — Design Alignment & ABI Freeze Input (Docs Only — This RFC)
- Tom resolves the remaining open decisions in §11.2–§11.3.
- Feed §8 ABI requirements into RFC-0020's Stage 1 ABI freeze note (without editing RFC-0020 in this PR).

### Stage 1 — Single-Threaded Cooperative Core (`M = 1`, Deterministic)
The cheapest, highest-signal first implementation slice: zero OS thread contention, 100% deterministic scheduling for tests, and full validation of ownership/ARC/error semantics.
- **1a. Runtime ABI preparation (new files / additive shims):**
  - Introduce `GrTaskCtx` holding the pending error slot (`GrErrSlot`) with `gr_tls_current_task` defaulting to a static main context so existing `gr_rt_err_*` signatures stay identical.
  - Convert `gr_rt_stat_*` telemetry counters to shardable/atomic counters without regressing RFC-0016 zero-leak gates (`live_allocs=0 live_bytes=0`).
  - Add `gr_rt_{str,list,map,box}_detach` and generated `@gr_arc_detach_<T>` hooks; test transitive uniqueness with shared sub-objects (`rc > 1`) vs. unique zero-copy moves (`rc == 1`).
- **1b. Compiler & MIR support:**
  - Allow standalone `task Name(...)` (making `on <Store>` optional in `stores.rs` to match `compiler/parser.gr`).
  - Parse `parallel { ... }` / `parallel StructName { ... }`, `race { ... }`, `parallel for ... [limit N] { ... }`, `spawn`, `join` (tighter than `?`), `cancel`, `Channel<T>(capacity: N)`, and `for item in ch` (plus the channel ops chosen in §11.2).
  - Enforce static `Sendable` / `ref_escape` checks (reusing RFC-0009's `BorrowGraph`), `cancel`-borrow / `join`-move ownership rules, and handle `throws` propagation through `?` and `match`.
  - Lower to explicit concurrency MIR instructions (`Spawn`, `Join`, `Cancel`, `ScopeEnter`, `ScopeExit`, `ChanNew`, `ChanSend`, `ChanRecv`, `ChanClose` — with `parallel`, `race`, and `parallel for` lowering onto scoped spawn/join/cancel primitives) verified by `mir_verify`.
- **1c. Cooperative `M = 1` runtime (VM + native LLVM):**
  - Implement deterministic FIFO cooperative scheduler, bounded/unbuffered channels, single-consumer handles, structured scopes (`parallel`, `race` first-success fallback, bounded `parallel for`), and cooperative cancellation on both the Rust VM (CFG MIR frame stack) and a new native concurrency shim (`runtime/grapheme_conc_rt.c` + context switch).
  - Differential test suite: VM vs. native LLVM producing identical outputs, identical error propagation, and exact `live_allocs == 0` on normal completion, error unwind, and cancellation!

### Stage 2 — Concurrent `StoreSession`, Fencing & Thread-Safe Capabilities
- Refactor `StoreSession` from `RefCell`/`Cell` to per-store synchronized state (`RwLock`/actor) with $O(1)$ `StoreFields` snapshot reads, serialized atomic mutations, and post-unlock observer delivery.
- Wire `EffectCause.generation` and `task_id` fencing in `TaskHost` (completing `store_session.rs:146-147`).
- Add `ConcurrentCapabilityHost: Send + Sync` (with a serialized adapter for legacy `&mut dyn CapabilityHost` embedders) and remove the global `StoreSession` mutex from `ApiRouter::serve`.
- Verify concurrent `query`/`mutation on DB` via RFC-0018 `DataDriver` under `Arc<PolicyGuard>` (keeping data strictly at the adapter/capability layer).

### Stage 3 — Multi-Threaded M:N Scheduler (`M > 1`), Async I/O & Safepoint Preemption
- Add M:N work-stealing worker pool (`G`–`M`–`P`), `gr_host_ctx_switch` for x86_64 and aarch64, guarded virtual stacks, OS I/O poller (`epoll`/`kqueue`/IOCP) + timers, blocking-syscall helper pool, loop safepoint polls, and sysmon watchdog preemption.
- Add channel multiplexing (`select`, per §11.2).
- Run ThreadSanitizer (TSan) + AddressSanitizer (ASan) + RFC-0016 zero-leak stress suites under heavy multi-threaded fan-out and cancellation.

### Stage 4 — Wasm Cooperative Concurrency & Future ISA Backend Pairing
- Enable the Stage 1 single-threaded cooperative scheduler inside `grapheme-wasm` (`wasm32-wasip1`, no `wasm-threads`) and replace Stage B step-0 host replay with a resumable host-yield envelope.
- Pair the future direct ISA backend (RFC-0020 Stage 4+) with the frozen `GrTaskCtx` / `gr_rt_*` / `gr_host_ctx_switch` ABI.

---

## 11. Syntax Decisions & Remaining Open Decisions for Tom

### 11.1 Agreed Core Syntax Direction (Approved by Tom)

Tom has approved the following core concurrency surface (no `async` or `await` keywords):

| Surface | Approved Form | Semantics & Interactions (`task`, `\|>`, `?`) |
| --- | --- | --- |
| **Standalone & store `task`** | `task Name(...) -> T` and `task Name(...) on Store` | `on <Store>` becomes optional in `stores.rs` (matching `compiler/parser.gr`); zero function coloring. |
| **Heterogeneous fan-out** | `parallel { a: expr, b: expr }` and `parallel StructName { ... }` | Runs labeled ordinary expressions (supporting `\|>` and `?`) concurrently in an implicit structured scope; returns a local anonymous record type (or nominal `StructName`). Fail-fast cancels and drains siblings on error. |
| **First-success race** | `race { expr1, expr2, ... }` | Runs ordinary expressions concurrently; arms unify to `T`. **First-success fallback:** keeps waiting if an arm throws while another arm survives (fails only if all arms fail); winning arm cancels and drains losers. |
| **Bounded concurrent map** | `parallel for x in xs [limit N] { expr }` | Preserves input order in `[T]`; optional `limit N` bounds concurrency; fail-fast cancels and drains in-flight iterations on error. |
| **Explicit handle launch** | `let h = spawn expr` | Launches ordinary expression in the current enclosing task scope; non-moved inputs detach/copy cleanly, `move x` takes the $O(1)$ zero-copy fast path when unique. |
| **Synchronize handle** | `join h` / `let v = join h?` | Consumes `h` (single-consumer move; double-`join` is `error[use_after_move]`). Prefix `join` binds **tighter than `?`** so `join h?` parses as `(join h)?`. |
| **Cancel handle** | `cancel h` | Signals cooperative cancellation without consuming `h` (borrows `ref Handle<T>`), pairing cleanly with `join h`. |
| **Channels & draining** | `Channel<T>(capacity: N)` and `for item in ch { ... }` | Bounded buffered (`capacity: N`) or unbuffered; `for item in ch` drains until close or cooperative cancellation. |

### 11.2 Remaining Open Syntax Decisions for Tom

The following secondary surface spellings remain open:

1. **Handle type name (when written explicitly in signatures):**
   - **Option A:** `Handle<T>` (or `Handle<T> throws E` / `Handle<T, E>`). Neutral, zero collision with top-level `task`.
   - **Option B:** `TaskHandle<T>` / `Job<T>`.
   - *(Note: `Task<T>` is avoided because `task` is Grapheme's top-level declaration keyword.)*
2. **Channel send / receive / close operations (`|>` and `?` interactions):**

   | Option | Send | Receive | Close | `\|>` & `?` interaction |
   | --- | --- | --- | --- | --- |
   | **A. Methods (Recommended)** | `ch.send(move msg)?` | `let msg = ch.recv()` (`T?`) | `ch.close()` | Composes cleanly with `\|>` (`move msg \|> ch.send()?`, `ch.recv() \|> Handle()`) and `?` (for `throws ChannelClosed`). Zero new operator tokens. |
   | **B. Go arrows (`<-`)** | `ch <- move msg` | `let msg = <-ch` | `ch.close()` | Iconic Go feel, but visually close to `->` (`-> ReturnType`, `relation a.x -> b.y`), needs parens with `?` (`(ch <- msg)?`), and does not compose with `\|>`. |
   | **C. Keywords** | `send move msg to ch` | `recv ch` | `close ch` | Mirrors `spawn`/`join`/`cancel` keyword style, though more verbose inside `\|>` chains. |

3. **Channel endpoint views:**
   - **Option A:** Unified `Channel<T>` only (Go-like MPMC, explicit close).
   - **Option B:** `Channel<T>` by default plus optional directional `.sender()` / `.receiver()` views (`Sender<T>` / `Receiver<T>`) for auto-close when the last sender drops.
4. **Inline block `spawn` & pipe-`join` convenience:**
   - Whether `spawn { ... }` (inline block without naming a helper `task`) and `h |> join?` (pipe form alongside prefix `join h?`) are supported in v1.
5. **Multiplexing (`select`, Stage 3):**
   - **Option A:** Dedicated `select { ... }` block (for racing channel sends/receives + timeouts).
   - **Option B:** Library/combinator API first before adding `select` grammar.

### 11.3 Remaining Semantic Open Decisions for Tom

1. **Send on closed channel:**
   - **A (Recommended):** Typed error (`throws ChannelClosed`), composable with `?` / `match`.
   - **B:** Runtime trap / panic (Go-like), keeping `send` non-throwing.
2. **Detached tasks in v1:**
   - **A (Recommended):** Structured scopes + `StoreSession`-owned tasks only in v1 (zero leaked orphans).
   - **B:** Also allow an explicit detached spawn (bound to process root).
3. **Concurrency inside `query` / `proof`:**
   - **A:** Allow pure `parallel` / `parallel for` inside non-`proof` `query` (still zero external effects); disallow inside `proof` queries until determinism rules are formalized.
   - **B:** Restrict concurrency to `task` first; keep all `query` declarations single-threaded in v1.
4. **Cancellation in tight CPU loops:**
   - **A (Recommended):** Safepoint polls preempt for fairness AND check cancellation (raising `Cancelled` cleanly at loop back-edges).
   - **B:** Safepoint polls only yield for fairness; cancellation is observed only at blocking ops (`join`, channels, host I/O) and explicit `is_cancelled()` checks.
5. **C99 boxed backend concurrency scope:**
   - **A (Recommended):** Keep C99 boxed backend focused on the portable single-threaded compiler bootstrap (optional Stage 1 cooperative parity only); full M:N native concurrency targets the unboxed LLVM ABI (and future RFC-0020 Grapheme-hosted / ISA targets).
   - **B:** Replace C99's global bump slab to also support full M:N concurrency on `grapheme_rt.c`.
6. **RFC-0020 §9 decisions (untouched here):** All open questions in RFC-0020 §9.1–§9.10 remain Tom's to decide independently; this RFC supplies §8 as pre-freeze ABI input only.

---

## 12. Risks and Mitigations

1. **Hidden shared references breaking non-atomic ARC:** A bug in `@gr_arc_detach_<T>` (missing a nested struct/enum/map field) would let two worker threads mutate the same `hdr->rc` concurrently.
   - *Mitigation:* Generate `@gr_arc_detach_<T>` from the exact same type traversal (`DrainArcHookQueue`) as `@gr_arc_ret_<T>` / `@gr_arc_drop_<T>`; verify with TSan + debug-mode owner-task-ID tagging in ARC headers during CI stress tests!
2. **Accidental deep-copy performance cliffs:** Sending a large container without `move` (or after an accidental extra local binding) silently triggers a deep clone during detach.
   - *Mitigation:* Document `move` as the $O(1)$ zero-copy idiom; add an optional lint (`lint[send_implicit_copy]`) and runtime telemetry counter for detached clones.
3. **Deadlocks in `StoreSession` observers or nested store mutations:** A `CommitObserver` or `mutation` trying to re-enter the same store lock could deadlock.
   - *Mitigation:* Keep `mutation` strictly non-suspending (§3.2); dispatch `CommitObserver` strictly outside the store write gate (§7.2).
4. **Blocking C FFI / capability calls starving M:N worker threads:** A synchronous libc or SQL call running on a worker M blocks that OS thread.
   - *Mitigation:* Route native I/O through the host non-blocking poller and offload inherently blocking calls (DNS, sync FS, legacy `&mut CapabilityHost`) to a bounded blocking-call pool with P-handoff.
5. **Bootstrap fixed-point breakage (`stage1.ll == stage2.ll == stage3.ll`):** Modifying `compiler/llvm.gr` or `runtime/grapheme_llvm_rt.c` prematurely could disturb the self-hosted compiler fixed point.
   - *Mitigation:* Follow RFC-0020's rule — land the concurrency runtime in **new files** first and gate concurrency lowering behind explicit AST/MIR nodes so existing compiler modules emit byte-for-byte identical IR.
6. **Stage B Wasm replay incompatibility:** Replaying from step 0 (`MAX_HOST_ROUNDS = 64`) breaks non-idempotent interleaved concurrent host calls.
   - *Mitigation:* Keep Wasm Stage 4 explicitly scoped to a resumable host-yield envelope rather than pretending step-0 replay works for concurrent effects.
7. **Scope creep into UI or RFC-0018 data:** Pressure to bake UI event loops or SQL pooling into core concurrency primitives.
   - *Mitigation:* Keep UI (`grapheme-ui` / `rndr`) out of Grapheme core and `grapheme-sdk`, and keep RFC-0018 `database` execution strictly behind `DataDriver` / `grapheme.capability/v1`.

---

## 13. Acceptance Criteria (for This Design RFC)

1. Lives at `docs/internal/rfc/rfc-0022-concurrency-v1.md` (next free RFC number).
2. Docs-only change: zero compiler, runtime, or CLI code edits; RFC-0020 is untouched and its §9 open questions remain undecided.
3. Code-verified inventory covers `task`, `state`, `mutation`, `StoreSession`, `PolicyGuard`, `CapabilityHost`, C99 (`grapheme_rt.c`), LLVM (`grapheme_llvm_rt.c`), Wasm/Stage B, and `capabilities/isa/`.
4. Covers task lifecycle, M:N cooperative/safepoint scheduling, standalone & store-bound `task` declarations, zero-coloring, transitive value isolation preserving non-atomic ARC, structured forms (`parallel`, `race`, `parallel for`), channels, joinable handles (`spawn`/`join`/`cancel`), cancellation, and shared `state` under `PolicyGuard`.
5. Specifies concrete ABI requirements for RFC-0020 (non-atomic refcounts + detach hooks, per-task `GrTaskCtx` error channel, sharded/atomic telemetry, and the 6 host scheduler primitives).
6. Maps the model onto all five backends (VM, LLVM, C99, Wasm, future ISA) and provides a staged rollout plan starting with single-threaded cooperative `M = 1`.
7. Records Tom's approved core syntax (§5.1, §11.1) and keeps remaining undecided surface spellings and semantic trade-offs explicitly open for Tom (§11.2–§11.3).
8. Keeps RFC-0018 data at the adapter/capability layer and keeps UI out of Grapheme core and `grapheme-sdk`.

---

## 14. Decision

Core syntax direction in §11.1 is approved by Tom; remaining secondary syntax and semantic decisions in §11.2–§11.3 and RFC-0020 §9 alignment remain pending before RFC-0020's Stage 1 ABI freeze. Until accepted, no concurrency syntax, MIR instructions, or runtime ABI changes land in code.
