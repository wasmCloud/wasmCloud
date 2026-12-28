;; Exports `wasmcloud:ephemeral-test/compute`, which `ephemeral-caller-p3` imports.
(component
  (core func $return (canon task.return (result u32)))
  (core module $m
    (import "host" "return" (func $return (param i32)))
    ;; Per instance: zero in every new instance, and kept for as long as it lives.
    (global $calls (mut i32) (i32.const 0))
    ;; `run(n)` answers `2n + 1`. `run(0)` never yields, so only the epoch
    ;; deadline compiled into the loop's back-edge can end it.
    (func (export "run") (param $n i32) (result i32)
      (if (i32.eqz (local.get $n)) (then (loop $spin (br $spin))))
      (call $return (i32.add (i32.mul (local.get $n) (i32.const 2)) (i32.const 1)))
      (i32.const 0))
    ;; How many times `calls` has been called on this instance.
    (func (export "calls") (result i32)
      (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
      (call $return (global.get $calls))
      (i32.const 0))
    (func (export "callback") (param i32 i32 i32) (result i32) unreachable))
  (core instance $m (instantiate $m (with "host" (instance (export "return" (func $return))))))
  (func $run async (param "n" u32) (result u32)
    (canon lift (core func $m "run") async (callback (core func $m "callback"))))
  (func $calls async (result u32)
    (canon lift (core func $m "calls") async (callback (core func $m "callback"))))
  (instance $compute (export "run" (func $run)) (export "calls" (func $calls)))
  (export "wasmcloud:ephemeral-test/compute@0.1.0" (instance $compute)))
