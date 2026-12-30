;; A service exporting both revisions of `wasmcloud:messaging/handler`.
;;
;; Each handler fails with its own marker, so a delivery's outcome names the
;; revision that ran. The `@0.3.0` one adds the message's subject.
(component
  (core module $libc
    (memory (export "memory") 1)
    (data (i32.const 0) "v2")
    ;; `err("v2")` as the canonical ABI stores it: discriminant, pointer, length.
    (data (i32.const 16) "\01\00\00\00\00\00\00\00\02\00\00\00")
    ;; The subject is lowered first, at 1024, so this makes it `v3:{subject}`.
    (data (i32.const 1021) "v3:")
    ;; Where the next argument goes. Every argument is bytes, so none needs aligning.
    (global $top (export "top") (mut i32) (i32.const 1024))
    (func (export "realloc") (param i32 i32 i32) (param $size i32) (result i32)
      (global.get $top)
      (global.set $top (i32.add (global.get $top) (local.get $size)))))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $memory))
  (alias core export $libc "realloc" (core func $realloc))

  (type $body (stream u8))
  (type $message-v2 (record
    (field "subject" string) (field "body" (list u8)) (field "reply-to" (option string))))
  (type $message-v3 (record
    (field "subject" string) (field "body" $body) (field "reply-to" (option string))))
  (type $disposition (variant (case "reject") (case "retry") (case "other" string)))

  (core func $return-run (canon task.return (result (result))))
  (core func $return-v3 (canon task.return
    (result (result (error $disposition))) (memory $memory)))
  (core func $drop-body (canon stream.drop-readable $body))
  (core module $m
    (import "host" "return-run" (func $return-run (param i32)))
    (import "host" "return-v3" (func $return-v3 (param i32 i32 i32 i32)))
    (import "host" "drop-body" (func $drop-body (param i32)))
    (import "libc" "top" (global $top (mut i32)))
    (func (export "run") (result i32)
      (call $return-run (i32.const 0))
      (i32.const 0))
    (func (export "v2") (param i32 i32 i32 i32 i32 i32 i32) (result i32) (i32.const 16))
    (func (export "v3") (param $subject i32) (param $len i32) (param $body i32)
        (param i32 i32 i32) (result i32)
      (call $drop-body (local.get $body))
      ;; `err(other("v3:{subject}"))`
      (call $return-v3 (i32.const 1) (i32.const 2)
        (i32.sub (local.get $subject) (i32.const 3)) (i32.add (local.get $len) (i32.const 3)))
      ;; The message is done with, so the next one can reuse its memory.
      (global.set $top (i32.const 1024))
      (i32.const 0))
    (func (export "callback") (param i32 i32 i32) (result i32) unreachable))
  (core instance $m (instantiate $m (with "libc" (instance $libc)) (with "host" (instance
    (export "return-run" (func $return-run)) (export "return-v3" (func $return-v3))
    (export "drop-body" (func $drop-body))))))

  (func $run async (result (result))
    (canon lift (core func $m "run") async (callback (core func $m "callback"))))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.3.0" (instance $cli))

  (func $v2 (param "msg" $message-v2) (result (result (error string)))
    (canon lift (core func $m "v2") (memory $memory) (realloc $realloc)))
  (instance $handler-v2
    (export "broker-message" (type $message-v2))
    (export "handle-message" (func $v2)))
  (export "wasmcloud:messaging/handler@0.2.0" (instance $handler-v2))

  (func $v3 async (param "msg" $message-v3) (result (result (error $disposition)))
    (canon lift (core func $m "v3") async (memory $memory) (realloc $realloc)
      (callback (core func $m "callback"))))
  (instance $handler-v3
    (export "broker-message" (type $message-v3))
    (export "handle-message-error" (type $disposition))
    (export "handle-message" (func $v3)))
  (export "wasmcloud:messaging/handler@0.3.0" (instance $handler-v3)))
