(component
  @TYPES@
  (import "route" (func $route @SIGNATURE@))
  (import "begin" (func $begin (result u32)))
  (import "stop" (func $stop (param "id" u32)))
  (import "end" (func $end (param "id" u32) (result bool)))
  @HEAP@
  @DROPS@
  (core func $route (canon lower (func $route) async (memory $memory) (realloc $realloc)))
  (core func $begin (canon lower (func $begin)))
  (core func $stop (canon lower (func $stop)))
  (core func $end (canon lower (func $end)))
  (core func $cancelled (canon task.cancel))
  (core func $returned (canon task.return @RESULT@ (memory $memory)))
  (core func $set (canon context.set i32 0))
  (core func $get (canon context.get i32 0))
  (core func $create (canon waitable-set.new))
  (core func $join (canon waitable.join))
  (core func $dispose (canon waitable-set.drop))
  (core func $drop-task (canon subtask.drop))
  (core module $body
    (import "heap" "memory" (memory 1))
    (import "heap" "alloc" (func $alloc (param i32) (result i32)))
    (import "heap" "free" (func $free (param i32)))
    @DROP_IMPORTS@
    (import "" "route" (func $route @LOWER_PARAMS@ (result i32)))
    (import "" "returned" (func $returned @RETURN_PARAMS@))
    (import "" "begin" (func $begin (result i32)))
    (import "" "stop" (func $stop (param i32)))
    (import "" "end" (func $end (param i32) (result i32)))
    (import "" "cancelled" (func $cancelled))
    (import "" "set" (func $set (param i32)))
    (import "" "get" (func $get (result i32)))
    (import "" "create" (func $create (result i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "dispose" (func $dispose (param i32)))
    (import "" "drop-task" (func $drop-task (param i32)))
    @CLEANUP@
    ;; The raw host call has returned and released every lifted borrow. Only now
    ;; may the outer guest task acknowledge cancellation or return the WIT value.
    (func $finish (param $frame i32) (result i32)
      (local $p i32) (local $r i32) @RETURN_LOCALS@
      (local.set $p (i32.load offset=4 (local.get $frame)))
      (local.set $r (i32.add (local.get $frame) (i32.const @RET_OFFSET@)))
      @CLEAR_ARGS@
      (if (call $end (i32.load (local.get $frame)))
        (then (call $cancelled))
        (else @LOAD_RESULT@ (call $returned @RETURN_VALUES@)))
      @CLEAR_RESULT@
      (call $free (local.get $frame))
      i32.const 0)
    (func (export "call") @LIFT_PARAMS@ (result i32)
      (local $frame i32) (local $handle i32) (local $set i32) (local $p i32)
      ;; Each in-flight task owns its ticket, argument storage, subtask and waitable set.
      (local.set $frame (call $alloc (i32.const @SIZE@)))
      @SAVE_ARGS@
      (i32.store offset=4 (local.get $frame) (local.get $p))
      (i32.store (local.get $frame) (call $begin))
      (local.set $handle (i32.shr_u (call $route @LOWER_VALUES@) (i32.const 4)))
      (if (i32.eqz (local.get $handle)) (then (return (call $finish (local.get $frame)))))
      (i32.store offset=8 (local.get $frame) (local.get $handle))
      (i32.store offset=12 (local.get $frame) (local.tee $set (call $create)))
      (call $join (local.get $handle) (local.get $set))
      (call $set (local.get $frame))
      (i32.or (i32.shl (local.get $set) (i32.const 4)) (i32.const 2)))
    (func (export "callback") (param $event i32) (param $task i32) (param i32) (result i32)
      (local $frame i32) (local $set i32)
      (local.set $frame (call $get))
      (local.set $set (i32.load offset=12 (local.get $frame)))
      ;; A CANCELLED event signals the host, then waits for the subtask to finish.
      ;; Returning WAIT (2) keeps this task and its borrow scope live.
      (if (i32.eq (local.get $event) (i32.const 6))
        (then
          (call $stop (i32.load (local.get $frame)))
          (return (i32.or (i32.shl (local.get $set) (i32.const 4)) (i32.const 2)))))
      (call $join (local.get $task) (i32.const 0))
      (call $drop-task (local.get $task))
      (call $dispose (local.get $set))
      (call $finish (local.get $frame))))
  (core instance $b (instantiate $body (with "heap" (instance $heap)) (with "" (instance
    @DROP_EXPORTS@
    (export "route" (func $route)) (export "begin" (func $begin)) (export "stop" (func $stop))
    (export "end" (func $end)) (export "cancelled" (func $cancelled)) (export "returned" (func $returned))
    (export "set" (func $set)) (export "get" (func $get)) (export "create" (func $create))
    (export "join" (func $join)) (export "dispose" (func $dispose)) (export "drop-task" (func $drop-task))))))
  (func (export "call") @SIGNATURE@
    (canon lift (core func $b "call") async (callback (core func $b "callback")) (memory $memory) (realloc $realloc))))
