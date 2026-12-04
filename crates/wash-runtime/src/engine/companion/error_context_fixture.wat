(component
  (core module $heap
    (memory (export "mem") 1)
    (global $next (mut i32) (i32.const 128))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      global.get $next local.tee $p local.get 3 i32.add
      i32.const 15 i32.add i32.const -16 i32.and global.set $next local.get $p))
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
