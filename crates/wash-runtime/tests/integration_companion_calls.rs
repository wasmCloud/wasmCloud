//! Linked calls served by companion stores, driven end to end by a command.

use std::time::Duration;

use anyhow::{Context as _, Result};
use wash_runtime::{
    engine::{
        Engine,
        command::{CommandOptions, CommandOutcome},
    },
    types::{Component, Workload},
};
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;

/// Run `command` linked with `library`, collecting its stdout in `stdout`.
async fn run(library: &str, command: &str, stdout: &MemoryOutputPipe) -> Result<CommandOutcome> {
    let engine = Engine::builder().with_pooling_allocator(false).build()?;
    let components = [("library", library), ("command", command)]
        .into_iter()
        .map(|(name, wat)| {
            Ok(Component {
                name: name.into(),
                bytes: wat::parse_str(wat).context(name)?.into(),
                ..Default::default()
            })
        })
        .collect::<Result<_>>()?;
    let resolved = engine
        .initialize_workload(
            "companion-calls",
            Workload {
                owner: None,
                plugin_secrets: Vec::new(),
                name: "companion-calls".into(),
                namespace: "test".into(),
                annotations: Default::default(),
                service: None,
                volumes: Vec::new(),
                host_interfaces: Vec::new(),
                components,
            },
        )
        .await?
        .resolve(
            None,
            &Default::default(),
            &wash_runtime::host::HostRef::detached(),
            &Default::default(),
        )
        .await?;
    let id = resolved
        .components()
        .read_owned()
        .await
        .iter()
        .find(|(_, component)| component.name() == "command")
        .map(|(id, _)| id.clone())
        .context("missing command")?;
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        resolved.run_command(&id, CommandOptions::new().stdout(stdout.clone())),
    )
    .await
    .context("linked call hung")?;
    resolved.unbind_all_plugins().await?;
    result
}

/// `configure` and `value` are plain synchronous calls, which would each run in
/// a store of their own. `read` carries a stream, and `make` a resource. State
/// has to survive from one call to the next in any mix of them.
#[tokio::test]
async fn mixed_calls_share_one_instance() -> Result<()> {
    const READ: &str = r#"(export "read" (func async (param "input" (stream u8))))"#;
    const MAKE: &str = r#"
        (export "token" (type $token (sub resource)))
        (export "make" (func (result (own $token))))"#;
    let library = r#"(component
        (type $bytes (stream u8))
        (type $token (resource (rep i32)))
        (core func $drop (canon stream.drop-readable $bytes))
        (core func $new (canon resource.new $token))
        (core module $m
            (import "" "drop" (func $drop (param i32)))
            (import "" "new" (func $new (param i32) (result i32)))
            (global $value (mut i32) (i32.const 0))
            (func (export "configure") (param i32) (global.set $value (local.get 0)))
            (func (export "value") (result i32) (global.get $value))
            (func (export "read") (param i32) (call $drop (local.get 0)))
            (func (export "make") (result i32) (call $new (i32.const 1))))
        (core instance $m (instantiate $m (with "" (instance
            (export "drop" (func $drop)) (export "new" (func $new))))))
        (func $configure (param "value" u32) (canon lift (core func $m "configure")))
        (func $value (result u32) (canon lift (core func $m "value")))
        (func $read async (param "input" $bytes) (canon lift (core func $m "read")))
        (func $make (result (own $token)) (canon lift (core func $m "make")))
        (instance $api
            (export "token" (type $token))
            (export "configure" (func $configure))
            (export "value" (func $value))
            (export "read" (func $read))
            (export "make" (func $make)))
        (export "test:companion/api@1.0.0" (instance $api)))"#;
    for (name, imports) in [
        ("stream", READ.to_string()),
        ("resource", MAKE.to_string()),
        ("stream and resource", format!("{READ}{MAKE}")),
    ] {
        let command = format!(
            r#"(component
            (import "test:companion/api@1.0.0" (instance $api
                (export "configure" (func (param "value" u32)))
                (export "value" (func (result u32)))
                {imports}))
            (core func $configure (canon lower (func $api "configure")))
            (core func $value (canon lower (func $api "value")))
            (core module $m
                (import "" "configure" (func $configure (param i32)))
                (import "" "value" (func $value (result i32)))
                (func (export "run") (result i32)
                    (call $configure (i32.const 7))
                    (i32.ne (call $value) (i32.const 7))))
            (core instance $m (instantiate $m (with "" (instance
                (export "configure" (func $configure)) (export "value" (func $value))))))
            (func $run async (result (result)) (canon lift (core func $m "run")))
            (instance $cli (export "run" (func $run)))
            (export "wasi:cli/run@0.3.0" (instance $cli)))"#
        );
        let outcome = run(library, &command, &MemoryOutputPipe::new(64))
            .await
            .context(name)?;
        assert_eq!(outcome.exit_code, 0, "{name}: state was lost between calls");
    }
    Ok(())
}

/// A handle is all that ties a callee of only resource functions to its caller.
/// Its state has to outlast the last one, so the caller waits between handles for
/// long enough that an instance held only by them would have ended.
#[tokio::test]
async fn resource_calls_share_one_instance_after_the_last_handle_drops() -> Result<()> {
    let library = r#"(component
        (type $token (resource (rep i32)))
        (core func $new (canon resource.new $token))
        (core module $m
            (import "" "new" (func $new (param i32) (result i32)))
            (global $made (mut i32) (i32.const 0))
            (func (export "make") (result i32)
                (global.set $made (i32.add (global.get $made) (i32.const 1)))
                (call $new (global.get $made)))
            (func (export "value") (param i32) (result i32) (local.get 0)))
        (core instance $m (instantiate $m (with "" (instance (export "new" (func $new))))))
        (func $make (result (own $token)) (canon lift (core func $m "make")))
        (func $value (param "token" (borrow $token)) (result u32)
            (canon lift (core func $m "value")))
        (instance $api
            (export "token" (type $token))
            (export "make" (func $make))
            (export "value" (func $value)))
        (export "test:companion/api@1.0.0" (instance $api)))"#;
    let command = r#"(component
        (import "test:companion/api@1.0.0" (instance $api
            (export "token" (type $token (sub resource)))
            (export "make" (func (result (own $token))))
            (export "value" (func (param "token" (borrow $token)) (result u32)))))
        (import "wasi:clocks/monotonic-clock@0.3.0" (instance $clock
            (export "wait-for" (func async (param "how-long" u64)))))
        (alias export $api "token" (type $token))
        (core func $make (canon lower (func $api "make")))
        (core func $value (canon lower (func $api "value")))
        (core func $drop (canon resource.drop $token))
        (core func $wait (canon lower (func $clock "wait-for")))
        (core module $m
            (import "" "make" (func $make (result i32)))
            (import "" "value" (func $value (param i32) (result i32)))
            (import "" "drop" (func $drop (param i32)))
            (import "" "wait" (func $wait (param i64)))
            (func $once (result i32)
                (local $token i32) (local $value i32)
                (local.set $token (call $make))
                (local.set $value (call $value (local.get $token)))
                (call $drop (local.get $token))
                (call $wait (i64.const 200000000))
                (local.get $value))
            (func (export "run") (result i32)
                (drop (call $once))
                (drop (call $once))
                (i32.ne (call $once) (i32.const 3))))
        (core instance $m (instantiate $m (with "" (instance
            (export "make" (func $make))
            (export "value" (func $value))
            (export "drop" (func $drop))
            (export "wait" (func $wait))))))
        (func $run async (result (result)) (canon lift (core func $m "run")))
        (instance $cli (export "run" (func $run)))
        (export "wasi:cli/run@0.3.0" (instance $cli)))"#;
    let outcome = run(library, command, &MemoryOutputPipe::new(64)).await?;
    assert_eq!(outcome.exit_code, 0, "state was lost with the last handle");
    Ok(())
}

/// The calls that carry the stream run on that same instance.
#[tokio::test]
async fn plain_and_stream_calls_share_one_instance() -> Result<()> {
    let library = r#"(component
        (type $bytes (stream u8))
        (core func $drop (canon stream.drop-readable $bytes))
        (core module $m
            (import "" "drop" (func $drop (param i32)))
            (global $value (mut i32) (i32.const 0))
            (func (export "configure") (param i32) (global.set $value (local.get 0)))
            (func (export "read") (param i32) (result i32)
                (call $drop (local.get 0))
                (global.get $value)))
        (core instance $m (instantiate $m (with "" (instance (export "drop" (func $drop))))))
        (func $configure (param "value" u32) (canon lift (core func $m "configure")))
        (func $read async (param "input" $bytes) (result u32)
            (canon lift (core func $m "read")))
        (instance $api
            (export "configure" (func $configure))
            (export "read" (func $read)))
        (export "test:companion/api@1.0.0" (instance $api)))"#;
    let command = r#"(component
        (type $bytes (stream u8))
        (import "test:companion/api@1.0.0" (instance $api
            (export "configure" (func (param "value" u32)))
            (export "read" (func async (param "input" (stream u8)) (result u32)))))
        (core func $configure (canon lower (func $api "configure")))
        (core func $read (canon lower (func $api "read")))
        (core func $new (canon stream.new $bytes))
        (core func $drop (canon stream.drop-writable $bytes))
        (core module $m
            (import "" "configure" (func $configure (param i32)))
            (import "" "read" (func $read (param i32) (result i32)))
            (import "" "new" (func $new (result i64)))
            (import "" "drop" (func $drop (param i32)))
            (func (export "run") (result i32)
                (local $ends i64) (local $value i32)
                (call $configure (i32.const 7))
                (local.set $ends (call $new))
                (local.set $value (call $read (i32.wrap_i64 (local.get $ends))))
                (call $drop (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
                (i32.ne (local.get $value) (i32.const 7))))
        (core instance $m (instantiate $m (with "" (instance
            (export "configure" (func $configure))
            (export "read" (func $read))
            (export "new" (func $new))
            (export "drop" (func $drop))))))
        (func $run async (result (result)) (canon lift (core func $m "run")))
        (instance $cli (export "run" (func $run)))
        (export "wasi:cli/run@0.3.0" (instance $cli)))"#;
    let outcome = run(library, command, &MemoryOutputPipe::new(64)).await?;
    assert_eq!(outcome.exit_code, 0, "`read` ran in another instance");
    Ok(())
}

/// An asynchronous call can borrow its caller's WASI 0.2 stream, repeatedly,
/// and the caller can still use the stream afterwards.
#[tokio::test]
async fn an_async_call_borrows_a_native_output_stream() -> Result<()> {
    const STREAMS: &str = r#"
        (import "wasi:io/error@0.2.0" (instance $errors (export "error" (type (sub resource)))))
        (alias export $errors "error" (type $error))
        (import "wasi:io/streams@0.2.0" (instance $streams
            (export "output-stream" (type $output (sub resource)))
            (alias outer 1 $error (type $outer-error))
            (export "error" (type $error (eq $outer-error)))
            (type $failure (variant (case "last-operation-failed" (own $error)) (case "closed")))
            (export "stream-error" (type $stream-error (eq $failure)))
            (export "[method]output-stream.blocking-write-and-flush" (func
                (param "self" (borrow $output)) (param "contents" (list u8))
                (result (result (error $stream-error)))))))
        (alias export $streams "output-stream" (type $output))
        (core module $memory (memory (export "memory") 1) (data (i32.const 0) "ab"))
        (core instance $memory (instantiate $memory))
        (core func $write (canon lower
            (func $streams "[method]output-stream.blocking-write-and-flush")
            (memory (core memory $memory "memory"))))
        (core func $drop (canon resource.drop $output))"#;
    let library = format!(
        r#"(component {STREAMS}
        (core module $m
            (import "" "write" (func $write (param i32 i32 i32 i32)))
            (import "" "drop" (func $drop (param i32)))
            (func (export "emit") (param $out i32)
                (call $write (local.get $out) (i32.const 0) (i32.const 1) (i32.const 16))
                (call $drop (local.get $out))))
        (core instance $m (instantiate $m (with "" (instance
            (export "write" (func $write)) (export "drop" (func $drop))))))
        (func $emit async (param "out" (borrow $output)) (canon lift (core func $m "emit")))
        (instance $api (export "emit" (func $emit)))
        (export "test:companion/api@1.0.0" (instance $api)))"#
    );
    let command = format!(
        r#"(component {STREAMS}
        (import "wasi:cli/stdout@0.2.0" (instance $stdout
            (alias outer 1 $output (type $outer-output))
            (export "output-stream" (type $output (eq $outer-output)))
            (export "get-stdout" (func (result (own $output))))))
        (import "test:companion/api@1.0.0" (instance $api
            (alias outer 1 $output (type $outer-output))
            (export "emit" (func async (param "out" (borrow $outer-output))))))
        (core func $get (canon lower (func $stdout "get-stdout")))
        (core func $emit (canon lower (func $api "emit")))
        (core module $m
            (import "" "get" (func $get (result i32)))
            (import "" "emit" (func $emit (param i32)))
            (import "" "write" (func $write (param i32 i32 i32 i32)))
            (import "" "drop" (func $drop (param i32)))
            (func (export "run") (result i32) (local $out i32)
                (local.set $out (call $get))
                (call $emit (local.get $out))
                (call $write (local.get $out) (i32.const 1) (i32.const 1) (i32.const 16))
                (call $emit (local.get $out))
                (call $drop (local.get $out))
                (i32.const 0)))
        (core instance $m (instantiate $m (with "" (instance
            (export "get" (func $get)) (export "emit" (func $emit))
            (export "write" (func $write)) (export "drop" (func $drop))))))
        (func $run async (result (result)) (canon lift (core func $m "run")))
        (instance $cli (export "run" (func $run)))
        (export "wasi:cli/run@0.3.0" (instance $cli)))"#
    );
    let stdout = MemoryOutputPipe::new(64);
    let outcome = run(&library, &command, &stdout).await?;
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(stdout.contents(), "aba");
    Ok(())
}

/// A caller cannot feed a stream while it waits for a synchronous call, so a
/// callee that waits for the data has to fail rather than hang.
#[tokio::test]
async fn a_sync_call_waiting_for_its_callers_stream_fails() -> Result<()> {
    let library = r#"(component
        (type $bytes (stream u8))
        (core module $memory (memory (export "memory") 1))
        (core instance $memory (instantiate $memory))
        (core func $next (canon stream.read $bytes async
            (memory (core memory $memory "memory"))))
        (core func $set (canon waitable-set.new))
        (core func $join (canon waitable.join))
        (core func $wait (canon waitable-set.wait (memory (core memory $memory "memory"))))
        (core module $m
            (import "" "next" (func $next (param i32 i32 i32) (result i32)))
            (import "" "set" (func $set (result i32)))
            (import "" "join" (func $join (param i32 i32)))
            (import "" "wait" (func $wait (param i32 i32) (result i32)))
            (func (export "consume") (param $input i32) (result i32) (local $waits i32)
                (drop (call $next (local.get $input) (i32.const 0) (i32.const 1)))
                (local.set $waits (call $set))
                (call $join (local.get $input) (local.get $waits))
                (call $wait (local.get $waits) (i32.const 8))))
        (core instance $m (instantiate $m (with "" (instance
            (export "next" (func $next)) (export "set" (func $set))
            (export "join" (func $join)) (export "wait" (func $wait))))))
        (func $consume (param "input" $bytes) (result u32)
            (canon lift (core func $m "consume")))
        (instance $api (export "consume" (func $consume)))
        (export "test:companion/api@1.0.0" (instance $api)))"#;
    let command = r#"(component
        (type $bytes (stream u8))
        (import "test:companion/api@1.0.0" (instance $api
            (export "consume" (func (param "input" (stream u8)) (result u32)))))
        (core module $memory (memory (export "memory") 1))
        (core instance $memory (instantiate $memory))
        (core func $consume (canon lower (func $api "consume")))
        (core func $new (canon stream.new $bytes))
        (core func $write (canon stream.write $bytes async
            (memory (core memory $memory "memory"))))
        (core module $m
            (import "" "consume" (func $consume (param i32) (result i32)))
            (import "" "new" (func $new (result i64)))
            (import "" "write" (func $write (param i32 i32 i32) (result i32)))
            (func (export "run") (result i32) (local $ends i64)
                (local.set $ends (call $new))
                (drop (call $write
                    (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32)))
                    (i32.const 0) (i32.const 1)))
                (drop (call $consume (i32.wrap_i64 (local.get $ends))))
                (i32.const 0)))
        (core instance $m (instantiate $m (with "" (instance
            (export "consume" (func $consume))
            (export "new" (func $new))
            (export "write" (func $write))))))
        (func $run async (result (result)) (canon lift (core func $m "run")))
        (instance $cli (export "run" (func $run)))
        (export "wasi:cli/run@0.3.0" (instance $cli)))"#;
    let Err(error) = run(library, command, &MemoryOutputPipe::new(64)).await else {
        anyhow::bail!("the callee read data its caller could not have sent");
    };
    let message = format!("{error:#}");
    assert!(
        message.contains("cannot block a synchronous task"),
        "{message}"
    );
    Ok(())
}
