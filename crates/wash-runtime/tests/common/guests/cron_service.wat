;; A service whose `wasi:cli/run` prints a line to stderr, then calls
;; `wasmcloud:example/cron` every 50 ms, forever.
(component $guest
  (import "wasi:io/poll@0.2.0" (instance $poll
    (export "pollable" (type $pollable (sub resource)))
    (export "[method]pollable.block" (func (param "self" (borrow $pollable))))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clock
    (alias outer $guest $pollable (type $poll))
    (export "pollable" (type $pollable (eq $poll)))
    (export "subscribe-duration" (func (param "when" u64) (result (own $pollable))))))
  (import "wasi:io/error@0.2.0" (instance $error (export "error" (type (sub resource)))))
  (alias export $error "error" (type $error-type))
  (import "wasi:io/streams@0.2.0" (instance $streams
    (alias outer $guest $error-type (type $error))
    (export "output-stream" (type $output-stream (sub resource)))
    (type $stream-error-shape (variant
      (case "last-operation-failed" (own $error)) (case "closed")))
    (export "stream-error" (type $stream-error (eq $stream-error-shape)))
    (export "[method]output-stream.blocking-write-and-flush" (func
      (param "self" (borrow $output-stream)) (param "contents" (list u8))
      (result (result (error $stream-error)))))))
  (alias export $streams "output-stream" (type $output-stream))
  (import "wasi:cli/stderr@0.2.0" (instance $stderr
    (alias outer $guest $output-stream (type $stream))
    (export "output-stream" (type $output-stream (eq $stream)))
    (export "get-stderr" (func (result (own $output-stream))))))
  (import "wasmcloud:example/cron@0.0.1" (instance $cron
    (export "invoke" (func (result (result (error string)))))))
  (core module $libc
    (memory (export "memory") 1)
    ;; At 0, what `invoke` returns. At 16, what a write returns.
    (data (i32.const 32) "cron-service started\n")
    ;; Only reached to pass an error message back, which `invoke` never does.
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) unreachable))
  (core instance $libc (instantiate $libc))
  (core func $subscribe (canon lower (func $clock "subscribe-duration")))
  (core func $block (canon lower (func $poll "[method]pollable.block")))
  (core func $drop-pollable (canon resource.drop $pollable))
  (core func $invoke (canon lower (func $cron "invoke")
    (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
  (core func $get-stderr (canon lower (func $stderr "get-stderr")))
  (core func $write (canon lower
    (func $streams "[method]output-stream.blocking-write-and-flush")
    (memory (core memory $libc "memory"))))
  (core func $drop-stream (canon resource.drop $output-stream))
  (core module $m
    (import "host" "subscribe" (func $subscribe (param i64) (result i32)))
    (import "host" "block" (func $block (param i32)))
    (import "host" "drop-pollable" (func $drop-pollable (param i32)))
    (import "host" "invoke" (func $invoke (param i32)))
    (import "host" "get-stderr" (func $get-stderr (result i32)))
    (import "host" "write" (func $write (param i32 i32 i32 i32)))
    (import "host" "drop-stream" (func $drop-stream (param i32)))
    (func (export "run") (result i32)
      (local $timer i32) (local $stderr i32)
      (local.set $stderr (call $get-stderr))
      (call $write (local.get $stderr) (i32.const 32) (i32.const 21) (i32.const 16))
      (call $drop-stream (local.get $stderr))
      (loop $tick
        (local.set $timer (call $subscribe (i64.const 50000000)))
        (call $block (local.get $timer))
        (call $drop-pollable (local.get $timer))
        (call $invoke (i32.const 0))
        (br $tick))
      unreachable))
  (core instance $m (instantiate $m (with "host" (instance
    (export "subscribe" (func $subscribe)) (export "block" (func $block))
    (export "drop-pollable" (func $drop-pollable)) (export "invoke" (func $invoke))
    (export "get-stderr" (func $get-stderr)) (export "write" (func $write))
    (export "drop-stream" (func $drop-stream))))))
  (func $run (result (result)) (canon lift (core func $m "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))
