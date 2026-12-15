//! Serving a published port: accepting real connections, holding each one
//! until the guest's virtual listener is ready, and splicing it in.

use core::net::SocketAddr;
use core::time::Duration;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Context as _, Result, bail};
use bytes::{BufMut as _, BytesMut};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;
use tracing::{debug, trace, warn};

use crate::host::quota::GuestConnectionQuota;
use crate::sockets::loopback;

use super::{NetworkHandle, PortOwner};

/// How much the splice will buffer per connection, per direction.
///
/// The virtual transport takes one semaphore permit per chunk regardless of
/// chunk size, so bounding memory means bounding both: at most
/// `MAX_INFLIGHT_CHUNKS` chunks of at most `CHUNK_SIZE` bytes are outstanding
/// toward the guest before the splice stops reading from the real socket and
/// lets TCP push back on the external peer.
const CHUNK_SIZE: usize = 64 * 1024;
const MAX_INFLIGHT_CHUNKS: usize = loopback::HOST_SIDE_INFLIGHT_CHUNKS;

/// How often the readiness window re-checks for the guest's virtual listener.
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[allow(clippy::too_many_arguments)]
pub(super) async fn accept_loop(
    listener: TcpListener,
    target: SocketAddr,
    network: NetworkHandle,
    permits: Arc<Semaphore>,
    quota: Option<GuestConnectionQuota>,
    readiness_timeout: Duration,
    idle_timeout: Duration,
    owner: PortOwner,
    name: Arc<str>,
) {
    // Dropping the accept loop cancels all connections, including peers
    // still waiting for the guest to start.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            result = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(err)) = result {
                    warn!(%err, "published connection task failed");
                }
                continue;
            }
            accepted = listener.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(err) => {
                // A per-connection accept error (EMFILE, a peer that reset
                // between SYN and accept) must not take the listener down.
                warn!(%err, "published port failed to accept; continuing");
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };

        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            debug!(
                %peer,
                "published port at its connection cap; resetting"
            );
            drop(stream);
            continue;
        };

        // The per-port permit bounds this one port; the quota bounds the owner
        // across every port it exposes and every connection it makes, and rolls
        // up into the host-wide ceiling. Refused rather than awaited, so a
        // saturated owner resets promptly instead of holding the peer open.
        let inbound = match quota.as_ref() {
            Some(quota) => match quota.try_acquire_inbound_socket() {
                Some(slot) => Some(slot),
                None => {
                    debug!(
                        %owner,
                        port = %name,
                        %peer,
                        "owner is at its inbound connection quota; resetting"
                    );
                    drop(stream);
                    continue;
                }
            },
            None => None,
        };

        let network = network.clone();
        let owner = owner.clone();
        let name = Arc::clone(&name);
        connections.spawn(async move {
            let _permit = permit;
            let _inbound = inbound;
            if let Err(err) = serve_one(
                stream,
                peer,
                target,
                network,
                readiness_timeout,
                idle_timeout,
            )
            .await
            {
                debug!(%owner, port = %name, %peer, %err, "published connection ended");
            }
        });
    }
}

/// Hand one accepted connection to the guest and pump it until either side
/// closes.
async fn serve_one(
    stream: TcpStream,
    peer: SocketAddr,
    target: SocketAddr,
    network: NetworkHandle,
    readiness_timeout: Duration,
    idle_timeout: Duration,
) -> Result<()> {
    // Nagle interacts badly with the request/response traffic that dominates
    // here, and the guest cannot set this itself — it never sees the real
    // socket.
    if let Err(err) = stream.set_nodelay(true) {
        trace!(%err, "failed to set TCP_NODELAY on published connection");
    }

    let admission = wait_for_listener(&network, target, readiness_timeout).await?;

    // `pair(peer, target)` puts `target` on the accepted half's local address —
    // which `loopback::TcpSocket::accept` requires to match the listener — and
    // `peer` on its remote address, so the guest sees the real client.
    let (host_side, guest_side) = loopback::TcpConn::pair(peer, target);
    admission.send(guest_side);

    splice(stream, host_side, idle_timeout).await
}

/// When a splice last moved a byte in either direction.
///
/// Both directions record into it and the idle watchdog reads it, so a
/// connection that is busy one way only is not idle.
struct LastActivity {
    start: Instant,
    elapsed_ms: AtomicU64,
}

impl LastActivity {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        let elapsed = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.elapsed_ms.store(elapsed, Ordering::Relaxed);
    }

    fn at(&self) -> Instant {
        self.start + Duration::from_millis(self.elapsed_ms.load(Ordering::Relaxed))
    }

    /// Resolve once `timeout` passes with no activity and `busy` reports no
    /// work outstanding. Never resolves for a zero `timeout`.
    ///
    /// While `busy`, it checks again every `busy_poll` and restarts the clock
    /// only once the work clears, so the timeout runs from when the guest
    /// caught up rather than from an earlier check.
    async fn idle_for(&self, timeout: Duration, busy: impl Fn() -> bool) {
        if timeout.is_zero() {
            return core::future::pending().await;
        }
        let busy_poll = (timeout / 10).clamp(Duration::from_millis(1), Duration::from_secs(1));
        loop {
            let deadline = self.at() + timeout;
            if deadline > Instant::now() {
                tokio::time::sleep_until(deadline).await;
            } else if busy() {
                while busy() {
                    tokio::time::sleep(busy_poll).await;
                }
                self.touch();
            } else {
                return;
            }
        }
    }
}

/// Marks the inbound loop as holding a permit for a read it has not yet handed
/// to the guest, until dropped. A guard rather than a store before each exit,
/// so a failed read clears it too.
struct ReaderHolds<'a>(&'a AtomicBool);

impl<'a> ReaderHolds<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Relaxed);
        Self(flag)
    }
}

impl Drop for ReaderHolds<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Reserve space on the guest listener at `target` within one readiness window.
///
/// A guest's virtual listener is registered from inside its run loop, so there
/// is a real interval after the real port is bound during which nothing is
/// listening behind it. The same interval reopens whenever a supervised guest
/// restarts. Holding the connection through it is the difference between "first
/// request after deploy fails" and "first request after deploy is a little
/// slow".
async fn wait_for_listener(
    network: &NetworkHandle,
    target: SocketAddr,
    timeout: Duration,
) -> Result<mpsc::OwnedPermit<loopback::TcpConn>> {
    tokio::time::timeout(timeout, async {
        let mut waited = false;
        loop {
            // Re-read the handle every pass, not once: if the owner restarted while
            // this connection was waiting, the listener it is waiting for lives in
            // the *new* incarnation's network.
            //
            // Scoped so the lock is not held across the sleep.
            let found = {
                match network.current() {
                    Some(net) => {
                        let mut net = net
                            .lock()
                            .map_err(|e| anyhow::anyhow!("loopback network lock poisoned: {e}"))?;
                        net.connect_tcp(&target).ok().cloned()
                    }
                    // No incarnation is running: keep waiting, it may be restarting.
                    None => None,
                }
            };
            if let Some(tx) = found
                && let Ok(permit) = tx.reserve_owned().await
            {
                if waited {
                    trace!(%target, "guest listener appeared during the readiness window");
                }
                return Ok(permit);
            }
            waited = true;
            tokio::time::sleep(READINESS_POLL_INTERVAL).await;
        }
    })
    .await
    .with_context(|| {
        format!(
            "guest listener on {target} was not ready within the readiness window ({timeout:?})"
        )
    })?
}

/// Pump bytes until both directions close, either fails, or nothing moves in
/// either direction for `idle_timeout`.
///
/// The idle timeout is what returns a quiet connection's per-port permit and
/// `inbound` quota slot. Both are held for the splice's lifetime, so without
/// it a peer could pin them by connecting and sending nothing. A write stalled
/// on a peer that stopped reading counts as idle too. Bytes handed to the
/// guest that it has not finished with do not: that wait is the guest's.
///
/// Both directions are bounded, and it matters that they are bounded
/// differently:
///
/// - **Toward the guest**, this side owns the semaphore. It reads at most
///   [`CHUNK_SIZE`] at a time and will not have more than
///   [`MAX_INFLIGHT_CHUNKS`] permits outstanding, so a guest that stops reading
///   stops this loop from reading, which lets TCP push back on the external
///   peer instead of growing host memory.
/// - **From the guest**, the guest owns the semaphore. Each chunk arrives
///   carrying a permit that is released only when this side drops it, which
///   happens after the write to the real socket completes. A slow external peer
///   therefore blocks the guest's writes rather than queueing without limit.
///
/// This is not [`LoopbackStream`](crate::host::loopback_http::LoopbackStream)
/// driven by `copy_bidirectional`, though both adapt the same channels. That
/// adapter copies through a buffer and releases the guest's permit once the
/// chunk is read, before the real write; this hands the guest the read buffer
/// without copying, holds the permit until the write completes, and stops
/// reading an idle peer as soon as the guest drops its receiving half.
async fn splice(stream: TcpStream, conn: loopback::TcpConn, idle_timeout: Duration) -> Result<()> {
    let (mut from_guest, to_guest) = conn.into_channels()?;
    let activity = LastActivity::new();
    let activity = &activity;

    let (mut read_half, mut write_half) = stream.into_split();
    let permits = Arc::new(Semaphore::new(MAX_INFLIGHT_CHUNKS));
    // The inbound loop takes a permit before each read, so one permit can be
    // out while it waits on an idle peer. Only the rest are chunks the guest
    // has not finished with.
    let reading = AtomicBool::new(false);
    let reading = &reading;
    let undelivered = Arc::clone(&permits);
    let guest_has_unread_data = move || {
        let out = MAX_INFLIGHT_CHUNKS - undelivered.available_permits();
        out > usize::from(reading.load(Ordering::Relaxed))
    };

    let inbound = async move {
        let mut buf = BytesMut::with_capacity(CHUNK_SIZE);
        loop {
            // Take the permit *before* reading, so a guest that is not
            // draining stops this task inside `acquire` rather than after it
            // has already pulled bytes off the socket.
            let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
                return Ok::<(), anyhow::Error>(());
            };
            let held_for_read = ReaderHolds::new(reading);
            buf.reserve(CHUNK_SIZE);
            // One permit covers one chunk however large it is, so the read is
            // capped: `MAX_INFLIGHT_CHUNKS * CHUNK_SIZE` is only a real memory
            // bound while no chunk exceeds `CHUNK_SIZE`. `reserve` may hand
            // back more spare capacity than asked for.
            // The peer may be idle when the guest stops reading.
            let mut limited = (&mut buf).limit(CHUNK_SIZE);
            let n = tokio::select! {
                _ = to_guest.closed() => return Ok(()),
                n = read_half.read_buf(&mut limited) => n?,
            };
            if n == 0 {
                // The peer half-closed. Dropping `to_guest` is what the guest
                // observes as end-of-input; its reply is still on the way, so
                // this direction ends without ending the other.
                drop(to_guest);
                return Ok(());
            }
            activity.touch();
            // Hands the guest the bytes just read without copying them: the
            // `Bytes` shares this allocation and releases its share when the
            // guest is done, which is also when the permit returns.
            let chunk = buf.split().freeze();
            drop(held_for_read);
            if to_guest.send((chunk, permit)).is_err() {
                // Guest dropped its receive half.
                return Ok(());
            }
        }
    };

    let outbound = async move {
        while let Some((chunk, permit)) = from_guest.recv().await {
            let result = write_half.write_all(&chunk).await;
            // Release the guest's permit only once the bytes are actually
            // gone, so its next send waits on the external peer.
            drop::<OwnedSemaphorePermit>(permit);
            result?;
            activity.touch();
        }
        // Guest closed its side: half-close ours so the peer sees EOF.
        let _ = write_half.shutdown().await;
        Ok::<(), anyhow::Error>(())
    };

    // On clean EOF both directions run to completion. Ending on whichever finishes
    // first would discard the guest's reply whenever a peer half-closes its
    // write side and waits for an answer — the ordinary shape of a
    // FIN-delimited request.
    //
    // Dropping both directions on timeout closes the real socket and ends the
    // guest's channels, which the guest observes as end-of-input.
    tokio::select! {
        result = async { tokio::try_join!(inbound, outbound) } => {
            result?;
            Ok(())
        }
        () = activity.idle_for(idle_timeout, guest_has_unread_data) => {
            bail!("no data moved in either direction for {idle_timeout:?}; closed as idle")
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::host::declared_port::Protocol;
    use crate::host::ports::tests::{addr, quota, test_config, wait_for_available_slots};
    use crate::host::ports::{PortTable, PublishConfig, PublishRequest, publish};
    use std::sync::Mutex;

    /// Stand in for a guest registering a virtual listener from its run loop.
    fn register_listener(
        network: &Arc<Mutex<loopback::Network>>,
        target: SocketAddr,
    ) -> mpsc::Receiver<loopback::TcpConn> {
        let mut net = network.lock().unwrap();
        net.bind_tcp(target, loopback::Owner::new()).unwrap();
        let (tx, rx) = mpsc::channel(4);
        net.get_tcp_net_mut(target.ip()).insert(
            target.port().try_into().unwrap(),
            loopback::TcpEndpoint::Listening(tx),
        );
        rx
    }

    #[tokio::test]
    async fn the_readiness_window_gives_up_with_a_reason() {
        let network = NetworkHandle::new();
        network.replace();
        let err = wait_for_listener(&network, addr("127.0.0.1:50051"), Duration::from_millis(80))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("readiness window"), "got: {err}");
    }

    #[tokio::test]
    async fn a_full_accept_queue_is_bounded_by_the_readiness_window() {
        let network = NetworkHandle::new();
        let target = addr("127.0.0.1:50051");
        let rx = register_listener(&network.replace(), target);
        let mut permits = Vec::new();
        for _ in 0..rx.max_capacity() {
            permits.push(
                wait_for_listener(&network, target, Duration::ZERO)
                    .await
                    .unwrap(),
            );
        }
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_listener(&network, target, Duration::from_millis(50)),
        )
        .await
        .expect("a full queue must time out")
        .unwrap_err();
        assert!(err.to_string().contains("readiness window"));
    }

    #[tokio::test]
    async fn the_readiness_window_succeeds_once_the_listener_appears() {
        let network = NetworkHandle::new();
        let current = network.replace();
        let target = addr("127.0.0.1:50051");

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let _rx = register_listener(&current, target);
            std::mem::forget(_rx);
        });

        wait_for_listener(&network, target, Duration::from_secs(2))
            .await
            .expect("listener registered inside the window should be found");
    }

    /// The per-port cap bounds one port; the owner's inbound quota is what
    /// bounds the owner across every port it exposes, and is the tier that
    /// rolls up into the host-wide ceiling.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_owner_at_its_inbound_quota_stops_serving_connections() {
        let network = NetworkHandle::new();
        let current = network.replace();
        let target = addr("127.0.0.1:50055");
        let mut accepts = register_listener(&current, target);

        let quota = quota(1);
        let table = PortTable::new();
        let published = publish(
            &test_config(),
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "grpc",
                0,
                target,
                network,
            )
            .with_quota(Some(quota.clone())),
        )
        .await
        .unwrap();

        // The first connection is served, and holds the owner's only slot.
        let _first = TcpStream::connect(published.local_addr()).await.unwrap();
        let served = tokio::time::timeout(Duration::from_secs(5), accepts.recv())
            .await
            .expect("the first connection should reach the guest")
            .expect("the listener channel should be open");
        assert_eq!(quota.inbound_sockets_available(), 0);

        // The second is accepted by the OS and then closed: the owner has
        // nothing left to spend on it.
        let mut second = TcpStream::connect(published.local_addr()).await.unwrap();
        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), second.read(&mut buf))
            .await
            .expect("a refused connection should close promptly, not hang");
        match read {
            // Either shape is a refusal; which one depends on the platform.
            Ok(0) | Err(_) => {}
            Ok(n) => panic!("expected a closed connection, read {n} bytes"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(200), accepts.recv())
                .await
                .is_err(),
            "a connection over the owner's quota must never reach the guest"
        );

        // The client is still idle when the guest closes both halves.
        drop(served);
        wait_for_available_slots(&quota, 1).await;
    }

    /// The whole point of routing through [`NetworkHandle`]: a restart swaps the
    /// network out from under a connection that is already waiting, and the wait
    /// has to follow it rather than poll a dead one until it times out.
    #[tokio::test]
    async fn the_readiness_window_follows_a_restart_to_the_new_network() {
        let network = NetworkHandle::new();
        // The incarnation that was running when the connection arrived, with no
        // listener registered — it faulted before getting that far.
        network.replace();
        let target = addr("127.0.0.1:50051");

        let restarting = network.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            // Supervisor installs the next incarnation's network...
            let next = restarting.replace();
            tokio::time::sleep(Duration::from_millis(20)).await;
            // ...which then registers its listener.
            let rx = register_listener(&next, target);
            std::mem::forget(rx);
        });

        wait_for_listener(&network, target, Duration::from_secs(2))
            .await
            .expect("a wait in progress should find the listener of the new incarnation");
    }

    /// Bytes have to actually move, in both directions, and the guest has to see
    /// the real client rather than a synthetic loopback address.
    #[tokio::test]
    async fn a_spliced_connection_round_trips_and_carries_the_real_peer() {
        let network = NetworkHandle::new();
        let current = network.replace();
        let target = addr("127.0.0.1:50051");
        let mut accepts = register_listener(&current, target);

        let table = PortTable::new();
        let published = publish(
            &test_config(),
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "grpc",
                0,
                target,
                network,
            ),
        )
        .await
        .unwrap();

        let mut client = TcpStream::connect(published.local_addr()).await.unwrap();
        let client_addr = client.local_addr().unwrap();

        let guest = accepts.recv().await.expect("splice should deliver a conn");
        // `accept()` matches on this, and the guest reads its peer from it.
        assert_eq!(guest.local_address, target);
        assert_eq!(
            guest.remote_address, client_addr,
            "guest should see the real external client, not a synthetic address"
        );

        let mut guest_rx = guest.rx.expect("accepted conn has a receiver");
        let guest_tx = guest.tx.expect("accepted conn has a sender");

        client.write_all(b"ping").await.unwrap();
        client.shutdown().await.unwrap();
        let (chunk, permit) = guest_rx.recv().await.expect("guest should receive");
        assert_eq!(&chunk[..], b"ping");
        drop(permit);
        assert!(guest_rx.recv().await.is_none());

        let permits = Arc::new(Semaphore::new(1));
        let permit = permits.acquire_owned().await.unwrap();
        guest_tx
            .send((bytes::Bytes::from_static(b"pong"), permit))
            .unwrap();

        let mut buf = [0u8; 4];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
    }

    /// A peer that connects and goes quiet must not hold the owner's inbound
    /// slot forever: the splice closes it, toward the peer and toward the guest.
    #[tokio::test]
    async fn an_idle_spliced_connection_is_closed_and_frees_its_slot() {
        let network = NetworkHandle::new();
        let current = network.replace();
        let target = addr("127.0.0.1:50053");
        let mut accepts = register_listener(&current, target);

        let quota = quota(1);
        let table = PortTable::new();
        let published = publish(
            &PublishConfig {
                idle_timeout: Duration::from_millis(150),
                ..test_config()
            },
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "idle",
                0,
                target,
                network,
            )
            .with_quota(Some(quota.clone())),
        )
        .await
        .unwrap();

        let mut client = TcpStream::connect(published.local_addr()).await.unwrap();
        let guest = accepts.recv().await.unwrap();
        let mut guest_rx = guest.rx.expect("accepted conn has a receiver");
        let _guest_tx = guest.tx.expect("accepted conn has a sender");
        assert_eq!(quota.inbound_sockets_available(), 0);

        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
            .await
            .expect("an idle connection should be closed, not held open");
        match read {
            Ok(0) | Err(_) => {}
            Ok(n) => panic!("expected a closed connection, read {n} bytes"),
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(5), guest_rx.recv())
                .await
                .expect("the guest should see end-of-input")
                .is_none()
        );
        wait_for_available_slots(&quota, 1).await;
    }

    /// A guest that has not yet read what the peer sent is busy, not idle: the
    /// wait is on the guest's side, and closing would lose the request.
    #[tokio::test]
    async fn unread_data_at_the_guest_is_not_idle() {
        let network = NetworkHandle::new();
        let current = network.replace();
        let target = addr("127.0.0.1:50056");
        let mut accepts = register_listener(&current, target);

        let idle_timeout = Duration::from_millis(150);
        let table = PortTable::new();
        let published = publish(
            &PublishConfig {
                idle_timeout,
                ..test_config()
            },
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "slow-guest",
                0,
                target,
                network,
            ),
        )
        .await
        .unwrap();

        let mut client = TcpStream::connect(published.local_addr()).await.unwrap();
        let guest = accepts.recv().await.unwrap();
        let mut guest_rx = guest.rx.expect("accepted conn has a receiver");
        let guest_tx = guest.tx.expect("accepted conn has a sender");

        client.write_all(b"request").await.unwrap();
        let (chunk, permit) = guest_rx.recv().await.expect("guest should receive");
        // The guest sits on the request well past the idle timeout.
        tokio::time::sleep(idle_timeout * 4).await;
        assert_eq!(&chunk[..], b"request");
        drop(permit);

        let permits = Arc::new(Semaphore::new(1));
        let permit = permits.acquire_owned().await.unwrap();
        guest_tx
            .send((bytes::Bytes::from_static(b"reply"), permit))
            .expect("the splice should still be open");
        let mut buf = [0u8; 5];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"reply");
    }

    /// Once a slow guest finishes with the data it was holding, it gets a
    /// whole idle timeout to reply, however the release lines up with the
    /// watchdog's checks.
    #[tokio::test(start_paused = true)]
    async fn a_guest_that_catches_up_gets_the_whole_idle_timeout() {
        let timeout = Duration::from_millis(100);
        let activity = LastActivity::new();
        let busy = AtomicBool::new(true);
        let idle = activity.idle_for(timeout, || busy.load(Ordering::Relaxed));
        tokio::pin!(idle);

        let release_at = Instant::now() + timeout * 4 + timeout / 2;
        assert!(
            tokio::time::timeout_at(release_at, &mut idle)
                .await
                .is_err(),
            "a guest holding data is not idle"
        );
        busy.store(false, Ordering::Relaxed);
        let released = Instant::now();
        idle.await;
        assert!(
            released.elapsed() >= timeout,
            "closed {:?} after the guest caught up",
            released.elapsed()
        );
    }

    /// A zero idle timeout disables the timeout rather than closing every
    /// connection on arrival.
    #[tokio::test(start_paused = true)]
    async fn a_zero_idle_timeout_never_fires() {
        let activity = LastActivity::new();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(3600),
                activity.idle_for(Duration::ZERO, || false)
            )
            .await
            .is_err()
        );
    }

    /// Traffic in either direction keeps a connection alive past the idle
    /// timeout; only silence ends it.
    #[tokio::test]
    async fn a_spliced_connection_with_traffic_outlives_the_idle_timeout() {
        let network = NetworkHandle::new();
        let current = network.replace();
        let target = addr("127.0.0.1:50054");
        let mut accepts = register_listener(&current, target);

        let idle_timeout = Duration::from_millis(300);
        let table = PortTable::new();
        let published = publish(
            &PublishConfig {
                idle_timeout,
                ..test_config()
            },
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "busy",
                0,
                target,
                network,
            ),
        )
        .await
        .unwrap();

        let mut client = TcpStream::connect(published.local_addr()).await.unwrap();
        let guest = accepts.recv().await.unwrap();
        let mut guest_rx = guest.rx.expect("accepted conn has a receiver");
        let guest_tx = guest.tx.expect("accepted conn has a sender");

        // Alternate directions so each one alone stays quieter than the
        // timeout, while the connection as a whole never does.
        let permits = Arc::new(Semaphore::new(1));
        for round in 0..6 {
            tokio::time::sleep(idle_timeout / 3).await;
            if round % 2 == 0 {
                client.write_all(b"x").await.unwrap();
                let (chunk, permit) = guest_rx.recv().await.expect("guest should receive");
                assert_eq!(&chunk[..], b"x");
                drop(permit);
            } else {
                let permit = Arc::clone(&permits).acquire_owned().await.unwrap();
                guest_tx
                    .send((bytes::Bytes::from_static(b"y"), permit))
                    .unwrap();
                let mut buf = [0u8; 1];
                client.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"y");
            }
        }
    }

    /// A guest that stops reading must stop the splice from reading, so an
    /// external peer cannot buffer without limit into host memory.
    #[tokio::test]
    async fn a_guest_that_stops_reading_stops_the_splice_from_reading() {
        let network = NetworkHandle::new();
        let current = network.replace();
        let target = addr("127.0.0.1:50052");
        let mut accepts = register_listener(&current, target);

        let table = PortTable::new();
        let published = publish(
            &test_config(),
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "slow",
                0,
                target,
                network,
            ),
        )
        .await
        .unwrap();

        let mut client = TcpStream::connect(published.local_addr()).await.unwrap();
        let guest = accepts.recv().await.unwrap();
        // Hold the receiver without draining it: every permit stays taken.
        let _guest_rx = guest.rx.expect("accepted conn has a receiver");

        // Write far more than the splice may hold. The socket buffers absorb
        // some, then the write blocks because the splice stopped reading.
        let payload = vec![0u8; CHUNK_SIZE];
        let mut written = 0usize;
        let ceiling = CHUNK_SIZE * MAX_INFLIGHT_CHUNKS * 64;
        loop {
            match tokio::time::timeout(Duration::from_millis(200), client.write_all(&payload)).await
            {
                Ok(Ok(())) => written += payload.len(),
                // Blocked: backpressure reached the external peer, which is the
                // property under test.
                Err(_elapsed) => break,
                Ok(Err(err)) => panic!("unexpected write error: {err}"),
            }
            assert!(
                written < ceiling,
                "splice accepted {written} bytes to a guest that never read; \
                 backpressure is not reaching the peer"
            );
        }
    }
}
