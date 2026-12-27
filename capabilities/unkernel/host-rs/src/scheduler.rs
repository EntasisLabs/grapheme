//! WebAssembly Stack Switching (WasmFX) task scheduler shim for `unkernel.wasm`.
//!
//! `unkernel.wasm` expects each Linux task to run on its own WebAssembly stack:
//! - Boot starts at `_start()`.
//! - `__switch_to` calls `unkernel.wasm_switch_to(prev, next, is_new, prev_dead) -> prev`.
//! - New tasks start on a fresh stack at `ret_from_fork(prev, next)`.
//! - `proc_exit(code)` terminates the kernel cleanly.
//!
//! Instead of JavaScript / V8 JSPI, this tiny ~70-line WAT module uses Wasmtime 48's
//! native `stack-switching` proposal (`cont.new`, `suspend`, `resume`) inside one
//! `wasmtime::Store` — zero JS, zero V8, zero kernel recompilation.

pub const SCHEDULER_WAT: &str = r#"
(module
  ;; Function & continuation types matching unkernel.wasm's lowered 32-bit ABI.
  (type $f_start (func))
  (type $c_start (cont $f_start))

  (type $f_fork (func (param i64 i64)))
  (type $c_fork (cont $f_fork))

  (type $f_resumed (func (param i64)))
  (type $c_resumed (cont $f_resumed))

  (type $f_exit_unused (func))
  (type $c_exit_unused (cont $f_exit_unused))

  ;; Host slot allocator mapping Linux `task_struct *` (i64) <-> table index (i32).
  (import "sched_host" "alloc_slot" (func $alloc_slot (param i64) (result i32)))
  (import "sched_host" "take_slot" (func $take_slot (param i64) (result i32)))
  (import "sched_host" "drop_slot" (func $drop_slot (param i64) (result i32)))
  (import "sched_host" "on_exit" (func $on_exit (param i32)))

  ;; Control tags:
  ;;   $switch: (prev, next, is_new, prev_dead) -> resumed_prev
  ;;   $exit:   (exit_code) -> !
  (tag $switch (param i64 i64 i32 i32) (result i64))
  (tag $exit (param i32))

  ;; Continuation table storing parked Linux task stacks.
  (table $conts 4096 (ref null $c_resumed))

  ;; Entrypoint table populated by Rust after instantiating unkernel.wasm:
  ;;   slot 0 = unkernel._start () -> ()
  ;;   slot 1 = unkernel.ret_from_fork (i64, i64) -> ()
  (table $entries 2 (ref null func))
  (export "entries" (table $entries))

  ;; Exported to unkernel.wasm as `unkernel.wasm_switch_to`.
  (func (export "wasm_switch_to") (param $prev i64) (param $next i64) (param $is_new i32) (param $prev_dead i32) (result i64)
    local.get $prev
    local.get $next
    local.get $is_new
    local.get $prev_dead
    suspend $switch)

  ;; Exported to unkernel.wasm as `wasi_snapshot_preview1.proc_exit`.
  (func (export "proc_exit") (param $code i32)
    local.get $code
    suspend $exit)

  (func $trampoline_start
    (call_indirect $entries (type $f_start) (i32.const 0)))

  (func $trampoline_fork (param $prev i64) (param $next i64)
    (call_indirect $entries (type $f_fork) (local.get $prev) (local.get $next) (i32.const 1)))

  (elem declare func $trampoline_start $trampoline_fork)

  ;; Main scheduler loop. Returns the kernel's exit code (0 = poweroff, 253 = panic, -1 = fatal).
  (func (export "run") (result i32)
    (local $mode i32)           ;; 0 = _start, 1 = ret_from_fork, 2 = resume parked
    (local $prev i64)
    (local $next i64)
    (local $is_new i32)
    (local $prev_dead i32)
    (local $resume_arg i64)
    (local $slot i32)
    (local $parked (ref null $c_resumed))
    (local $cur_start (ref null $c_start))
    (local $cur_fork (ref null $c_fork))
    (local $cur_resumed (ref null $c_resumed))
    (local $exit_code i32)
    (local $unused_exit_cont (ref null $c_exit_unused))

    (local.set $mode (i32.const 0))
    (local.set $cur_start (cont.new $c_start (ref.func $trampoline_start)))

    (block $done (result i32)
      (loop $step
        (block $on_exit (result i32 (ref $c_exit_unused))
          (block $on_switch (result i64 i64 i32 i32 (ref $c_resumed))
            ;; Dispatch according to $mode.
            (if (i32.eqz (local.get $mode))
              (then
                (resume $c_start (on $switch $on_switch) (on $exit $on_exit)
                  (local.get $cur_start))
                ;; _start should never return normally
                (br $done (i32.const -1))
              )
              (else
                (if (i32.eq (local.get $mode) (i32.const 1))
                  (then
                    (resume $c_fork (on $switch $on_switch) (on $exit $on_exit)
                      (local.get $prev)
                      (local.get $next)
                      (local.get $cur_fork))
                    ;; ret_from_fork should never return normally
                    (br $done (i32.const -2))
                  )
                  (else
                    (resume $c_resumed (on $switch $on_switch) (on $exit $on_exit)
                      (local.get $resume_arg)
                      (local.get $cur_resumed))
                    ;; a resumed task should never return normally
                    (br $done (i32.const -3))
                  )
                )
              )
            )
            unreachable
          ) ;; end $on_switch: stack has (prev, next, is_new, prev_dead, parked_cont)
          (local.set $parked)
          (local.set $prev_dead)
          (local.set $is_new)
          (local.set $next)
          (local.set $prev)

          ;; Park prev unless prev_dead != 0.
          (if (i32.eqz (local.get $prev_dead))
            (then
              (local.set $slot (call $alloc_slot (local.get $prev)))
              (if (i32.lt_s (local.get $slot) (i32.const 0))
                (then
                  (br $done (i32.const -6))
                )
              )
              (table.set $conts (local.get $slot) (local.get $parked))
            )
          )
          (local.set $parked (ref.null $c_resumed))

          ;; Prepare next task stack.
          (if (local.get $is_new)
            (then
              ;; Drop any stale continuation for `next` (e.g. after park/reuse).
              (local.set $slot (call $drop_slot (local.get $next)))
              (if (i32.ge_s (local.get $slot) (i32.const 0))
                (then
                  (table.set $conts (local.get $slot) (ref.null $c_resumed))
                )
              )
              (local.set $cur_fork (cont.new $c_fork (ref.func $trampoline_fork)))
              (local.set $mode (i32.const 1))
            )
            (else
              (local.set $slot (call $take_slot (local.get $next)))
              (if (i32.lt_s (local.get $slot) (i32.const 0))
                (then
                  (br $done (i32.const -4))
                )
              )
              (local.set $cur_resumed (table.get $conts (local.get $slot)))
              (table.set $conts (local.get $slot) (ref.null $c_resumed))
              (local.set $resume_arg (local.get $prev))
              (local.set $mode (i32.const 2))
            )
          )
          (br $step)
        ) ;; end $on_exit: stack has (exit_code, unused_cont)
        (local.set $unused_exit_cont)
        (local.set $exit_code)
        (call $on_exit (local.get $exit_code))
        (br $done (local.get $exit_code))
      )
      (i32.const -5)
    )
  )
)
"#;

pub fn compile_scheduler_wasm() -> Result<Vec<u8>, String> {
    wat::parse_str(SCHEDULER_WAT).map_err(|e| format!("parse scheduler WAT: {e}"))
}
