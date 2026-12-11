//! Stateless backend exporting `wasmcloud:bridge/ops`. A fresh instance handles
//! each call (instantiated in its own ephemeral store by the host bridge), so
//! the process-global `BUMPS` counter never survives past a single call —
//! `bump()` always returns 1.

mod bindings;

use std::sync::atomic::{AtomicU64, Ordering};

use bindings::exports::wasmcloud::bridge::ops::{Chunked, Entry, Guest};
use wit_bindgen::{FutureReader, StreamReader, StreamResult};

static BUMPS: AtomicU64 = AtomicU64::new(0);

struct Component;

impl Guest for Component {
    async fn sum_handles(items: FutureReader<Option<StreamReader<FutureReader<u32>>>>) -> u32 {
        let Some(mut stream) = items.await else {
            return 0;
        };
        let mut total = 0;
        loop {
            let (state, values) = stream.read(Vec::with_capacity(8)).await;
            for value in values {
                total += value.await;
            }
            if matches!(state, StreamResult::Dropped) {
                return total;
            }
        }
    }

    async fn inner(resolve: bool) -> StreamReader<FutureReader<u32>> {
        let (mut stream, reader) = bindings::wit_stream::new();
        let (future, item) = bindings::wit_future::new(|| 0);
        wit_bindgen::spawn_local(async move {
            stream.write_all(vec![item]).await;
            drop(stream);
            if !resolve {
                // Keep the writer alive so only dropping its reader can release this callee.
                std::future::pending::<()>().await;
            }
            let _ = future.write(42).await;
        });
        reader
    }

    async fn roundtrip(mut items: StreamReader<Entry>) -> FutureReader<StreamReader<Entry>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        let (future, result) = bindings::wit_future::new(|| bindings::wit_stream::new().1);
        wit_bindgen::spawn_local(async move {
            let _ = future.write(reader).await;
            loop {
                let (state, chunk) = items.read(Vec::with_capacity(1)).await;
                writer.write_all(chunk).await;
                if matches!(state, StreamResult::Dropped) {
                    break;
                }
            }
        });
        result
    }

    async fn add(a: u64, b: u64) -> u64 {
        a + b
    }

    async fn bump() -> u64 {
        BUMPS.fetch_add(1, Ordering::SeqCst) + 1
    }

    async fn block(iterations: u64) -> u64 {
        // Tight CPU spin with no `.await` — monopolizes this instance's store
        // executor for the duration. `black_box` keeps the loop from being
        // optimized away.
        let mut acc: u64 = 0;
        let mut i: u64 = 0;
        while i < iterations {
            acc = std::hint::black_box(acc.wrapping_mul(31).wrapping_add(i));
            i += 1;
        }
        acc
    }

    async fn consume(mut data: StreamReader<u8>) -> u64 {
        let mut total: u64 = 0;
        loop {
            let (result, chunk) = data.read(Vec::with_capacity(4096)).await;
            total += chunk.len() as u64;
            if matches!(result, StreamResult::Dropped) {
                break;
            }
        }
        total
    }

    async fn produce(count: u64) -> StreamReader<u8> {
        let (mut tx, rx) = bindings::wit_stream::new();
        wit_bindgen::spawn_local(async move {
            let chunk = vec![b'x'; 256];
            let mut written: u64 = 0;
            while written < count {
                let n = ((count - written) as usize).min(chunk.len());
                tx.write_all(chunk[..n].to_vec()).await;
                written += n as u64;
            }
            drop(tx);
        });
        rx
    }

    async fn sum(mut data: StreamReader<u32>) -> u64 {
        let mut total: u64 = 0;
        loop {
            let (result, chunk) = data.read(Vec::with_capacity(1024)).await;
            for v in &chunk {
                total += *v as u64;
            }
            if matches!(result, StreamResult::Dropped) {
                break;
            }
        }
        total
    }

    async fn delayed(value: u64) -> FutureReader<u64> {
        let (tx, rx) = bindings::wit_future::new(|| 0u64);
        wit_bindgen::spawn_local(async move {
            let _ = tx.write(value).await;
        });
        rx
    }

    async fn relay(m: Chunked) -> u64 {
        match m {
            Chunked::None => 0,
            Chunked::Data(mut s) => {
                let mut total: u64 = 0;
                loop {
                    let (result, chunk) = s.read(Vec::with_capacity(4096)).await;
                    total += chunk.len() as u64;
                    if matches!(result, StreamResult::Dropped) {
                        break;
                    }
                }
                total
            }
        }
    }
}

mod export {
    #![allow(unsafe_code)]
    use super::{bindings, Component};
    bindings::export!(Component with_types_in bindings);
}
