;; Handles each message by sending its body as a request to the subject `gate`,
;; and returns once that is answered. Serves as a component or as a service.
(component
  (type $body (stream u8))
  (import "wasmcloud:messaging/types@0.3.0" (instance $types
    (type $body (stream u8))
    (type $message (record
      (field "subject" string) (field "body" $body) (field "reply-to" (option string))))
    (export "broker-message" (type $broker-message (eq $message)))
    (type $failure (variant
      (case "subject-invalid") (case "access-denied") (case "timeout")
      (case "broker-unavailable") (case "message-too-large") (case "quota-exceeded")
      (case "other" string)))
    (export "error" (type $error (eq $failure)))))
  (alias export $types "broker-message" (type $message))
  (alias export $types "error" (type $error))
  (import "wasmcloud:messaging/consumer@0.3.0" (instance $consumer
    (alias outer 1 $message (type $outer-message))
    (alias outer 1 $error (type $outer-error))
    (export "broker-message" (type $broker-message (eq $outer-message)))
    (export "error" (type $failure (eq $outer-error)))
    (type $body (stream u8))
    (export "request" (func async
      (param "subject" string) (param "body" $body) (param "timeout-ms" (option u32))
      (result (result $broker-message (error $failure)))))))

  (core module $libc
    (memory (export "memory") 1)
    (data (i32.const 0) "gate")
    ;; Nothing reads a string it is given, so each can land in one place.
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) (i32.const 1024)))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $memory))
  (alias core export $libc "realloc" (core func $realloc))

  ;; Lowered without `async`, so the call blocks the handler until the answer.
  (core func $request (canon lower (func $consumer "request")
    (memory $memory) (realloc $realloc)))
  (core func $drop-body (canon stream.drop-readable $body))

  (type $disposition (variant (case "reject") (case "retry") (case "other" string)))
  (core func $return-run (canon task.return (result (result))))
  (core func $return (canon task.return
    (result (result (error $disposition))) (memory $memory)))

  (core module $m
    (import "host" "request" (func $request (param i32 i32 i32 i32 i32 i32)))
    (import "host" "drop-body" (func $drop-body (param i32)))
    (import "host" "return-run" (func $return-run (param i32)))
    (import "host" "return" (func $return (param i32 i32 i32 i32)))
    (import "libc" "memory" (memory 1))
    (func (export "run") (result i32)
      (call $return-run (i32.const 0))
      (i32.const 0))
    (func (export "handle") (param i32 i32) (param $body i32) (param i32 i32 i32) (result i32)
      ;; request("gate", body, some(60_000)), with its result stored at 64
      (call $request (i32.const 0) (i32.const 4) (local.get $body)
        (i32.const 1) (i32.const 60000) (i32.const 64))
      ;; `ok(message)`, whose body handle follows the discriminant and subject
      (if (i32.eqz (i32.load8_u (i32.const 64)))
        (then (call $drop-body (i32.load (i32.const 76)))))
      (call $return (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0))
      (i32.const 0))
    (func (export "callback") (param i32 i32 i32) (result i32) unreachable))
  (core instance $m (instantiate $m
    (with "libc" (instance $libc))
    (with "host" (instance
      (export "request" (func $request)) (export "drop-body" (func $drop-body))
      (export "return-run" (func $return-run)) (export "return" (func $return))))))

  (func $run async (result (result))
    (canon lift (core func $m "run") async (callback (core func $m "callback"))))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.3.0" (instance $cli))

  (func $handle async (param "msg" $message) (result (result (error $disposition)))
    (canon lift (core func $m "handle") async (memory $memory) (realloc $realloc)
      (callback (core func $m "callback"))))
  (instance $handler
    (export "broker-message" (type $message))
    (export "handle-message-error" (type $disposition))
    (export "handle-message" (func $handle)))
  (export "wasmcloud:messaging/handler@0.3.0" (instance $handler)))
