;; Exports `wasmcloud:broker-test/slow`, which `broker-client-p3` imports.
;;
;; `wait` returns after `ms` milliseconds, holding the `held` stream unread until then.
;; Calls can overlap on one instance, so each keeps its state in its task's one context slot:
;; the stream's handle in the low 16 bits and its waitable set's in the high 16.
(component
  (import "wasi:clocks/monotonic-clock@0.3.0" (instance $clock
    (export "wait-for" (func async (param "how-long" u64)))))
  (type $bytes (stream u8))
  (core func $wait-for (canon lower (func $clock "wait-for") async))
  (core func $return (canon task.return))
  (core func $drop-held (canon stream.drop-readable $bytes))
  (core func $drop-subtask (canon subtask.drop))
  (core func $new-set (canon waitable-set.new))
  (core func $drop-set (canon waitable-set.drop))
  (core func $join (canon waitable.join))
  (core func $set-state (canon context.set i32 0))
  (core func $get-state (canon context.get i32 0))
  (core module $m
    (import "host" "wait-for" (func $wait-for (param i64) (result i32)))
    (import "host" "return" (func $return))
    (import "host" "drop-held" (func $drop-held (param i32)))
    (import "host" "drop-subtask" (func $drop-subtask (param i32)))
    (import "host" "new-set" (func $new-set (result i32)))
    (import "host" "drop-set" (func $drop-set (param i32)))
    (import "host" "join" (func $join (param i32 i32)))
    (import "host" "set-state" (func $set-state (param i32)))
    (import "host" "get-state" (func $get-state (result i32)))
    (func $held (result i32) (i32.and (call $get-state) (i32.const 0xffff)))
    (func $set (result i32) (i32.shr_u (call $get-state) (i32.const 16)))
    ;; Drop the stream, return, and tell the host the task has exited (0).
    (func $finish (result i32)
      (call $drop-held (call $held))
      (call $return)
      (i32.const 0))
    ;; Tell the host to call back when something in the set is ready (2 = WAIT).
    (func $wait (result i32)
      (i32.or (i32.const 2) (i32.shl (call $set) (i32.const 4))))
    (func (export "wait") (param $ms i32) (param $held i32) (result i32)
      (local $status i32)
      (call $set-state (local.get $held))
      ;; The low four bits are the call's state (2 = returned), the rest its subtask.
      (local.set $status (call $wait-for
        (i64.mul (i64.extend_i32_u (local.get $ms)) (i64.const 1000000))))
      (if (i32.eq (i32.and (local.get $status) (i32.const 15)) (i32.const 2))
        (then (return (call $finish))))
      (call $set-state (i32.or
        (local.get $held) (i32.shl (call $new-set) (i32.const 16))))
      (call $join (i32.shr_u (local.get $status) (i32.const 4)) (call $set))
      (call $wait))
    (func (export "callback") (param $event i32) (param $subtask i32) (param $state i32) (result i32)
      (if (i32.ne (local.get $state) (i32.const 2)) (then (return (call $wait))))
      (call $drop-subtask (local.get $subtask))
      (call $drop-set (call $set))
      (call $finish)))
  (core instance $m (instantiate $m (with "host" (instance
    (export "wait-for" (func $wait-for)) (export "return" (func $return))
    (export "drop-held" (func $drop-held)) (export "drop-subtask" (func $drop-subtask))
    (export "new-set" (func $new-set)) (export "drop-set" (func $drop-set))
    (export "join" (func $join))
    (export "set-state" (func $set-state)) (export "get-state" (func $get-state))))))
  (func $wait async (param "ms" u32) (param "held" $bytes)
    (canon lift (core func $m "wait") async (callback (core func $m "callback"))))
  (instance $slow (export "wait" (func $wait)))
  (export "wasmcloud:broker-test/slow@0.1.0" (instance $slow)))
