(component
  (core module $heap
    (memory (export "mem") 1)
    ;; Each synchronous lift converts one string. Wasmtime copies the result
    ;; before the next lift, so the same scratch range serves every message.
    ;; The first eight bytes hold the pointer and length returned by read.
    (func (export "realloc") (param $old i32) (param i32 i32) (param $len i32) (result i32)
      (local $pages i32)
      (if (local.get $old) (then unreachable))
      (if (i32.gt_u (local.get $len) (i32.const -9)) (then unreachable))
      (local.set $pages (i32.add (i32.const 1)
        (i32.shr_u (i32.add (local.get $len) (i32.const 7)) (i32.const 16))))
      (if (i32.gt_u (local.get $pages) (memory.size))
        (then
          (if (i32.eq (memory.grow (i32.sub (local.get $pages) (memory.size))) (i32.const -1))
            (then unreachable))))
      i32.const 8))
  (core instance $heap (instantiate $heap))
  (alias core export $heap "mem" (core memory $mem))
  (alias core export $heap "realloc" (core func $alloc))
  (core func $new (canon error-context.new (memory $mem)))
  (core func $debug (canon error-context.debug-message (memory $mem) (realloc $alloc)))
  (core func $drop (canon error-context.drop))
  (core module $api
    (import "" "debug" (func $debug (param i32 i32)))
    (import "" "drop" (func $drop (param i32)))
    (func (export "read") (param i32) (result i32)
      local.get 0 i32.const 0 call $debug local.get 0 call $drop i32.const 0))
  (core instance $api (instantiate $api (with "" (instance
      (export "debug" (func $debug)) (export "drop" (func $drop))))))
  (func (export "make") (param "text" string) (result error-context)
    (canon lift (core func $new) (memory $mem) (realloc $alloc)))
  (func (export "read") (param "error" error-context) (result string)
    (canon lift (core func $api "read") (memory $mem))))
