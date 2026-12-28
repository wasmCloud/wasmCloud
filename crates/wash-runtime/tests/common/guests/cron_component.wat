;; Exports `wasmcloud:example/cron`, whose `invoke` prints a line to stderr.
(component $guest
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
  (core module $libc
    (memory (export "memory") 1)
    ;; At 0, the zeros `invoke` returns as `ok`. At 16, what a write returns.
    (data (i32.const 32) "Hello from the cron-component!\n"))
  (core instance $libc (instantiate $libc))
  (core func $get-stderr (canon lower (func $stderr "get-stderr")))
  (core func $write (canon lower
    (func $streams "[method]output-stream.blocking-write-and-flush")
    (memory (core memory $libc "memory"))))
  (core func $drop-stream (canon resource.drop $output-stream))
  (core module $m
    (import "host" "get-stderr" (func $get-stderr (result i32)))
    (import "host" "write" (func $write (param i32 i32 i32 i32)))
    (import "host" "drop-stream" (func $drop-stream (param i32)))
    (func (export "invoke") (result i32)
      (local $stderr i32)
      (local.set $stderr (call $get-stderr))
      (call $write (local.get $stderr) (i32.const 32) (i32.const 31) (i32.const 16))
      (call $drop-stream (local.get $stderr))
      (i32.const 0)))
  (core instance $m (instantiate $m (with "host" (instance
    (export "get-stderr" (func $get-stderr)) (export "write" (func $write))
    (export "drop-stream" (func $drop-stream))))))
  (func $invoke (result (result (error string)))
    (canon lift (core func $m "invoke") (memory (core memory $libc "memory"))))
  (instance $cron (export "invoke" (func $invoke)))
  (export "wasmcloud:example/cron@0.0.1" (instance $cron)))
