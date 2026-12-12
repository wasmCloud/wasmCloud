//! Binding a declared port on a real interface and keeping it published for
//! as long as its owner holds the returned [`PublishedPort`].

use core::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{Instrument as _, debug, info, instrument};

use crate::host::declared_port::Protocol;
use crate::host::quota::GuestConnectionQuota;

use super::serve::accept_loop;
use super::{NetworkHandle, PortOwner, PortReservation, PortTable, PublishConfig};

/// One port to publish: everything about it that is not host-wide.
///
/// Bundled rather than passed as eight positional arguments, most of them
/// addresses and `Arc`s that would substitute for one another silently.
#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub protocol: Protocol,
    pub owner: PortOwner,
    pub name: Arc<str>,
    /// Port on the host's bind address. Zero takes an ephemeral one.
    pub host_port: u16,
    /// The virtual endpoint inside the owner's network to splice into.
    pub target: SocketAddr,
    pub network: NetworkHandle,
    /// The owner's connection allowance.
    ///
    /// Each served TCP connection holds an `inbound` slot for its lifetime,
    /// so an owner's exposed ports draw on the
    /// same ceiling as its outbound sockets and its pooled HTTP rather than
    /// being bounded only per port. `None` leaves it bounded only per port,
    /// which is what a host with no quota registry configures.
    pub quota: Option<GuestConnectionQuota>,
}

impl PublishRequest {
    pub fn new(
        protocol: Protocol,
        owner: PortOwner,
        name: impl Into<Arc<str>>,
        host_port: u16,
        target: SocketAddr,
        network: NetworkHandle,
    ) -> Self {
        Self {
            protocol,
            owner,
            name: name.into(),
            host_port,
            target,
            network,
            quota: None,
        }
    }

    /// Draw this port's connections from `quota`.
    #[must_use]
    pub fn with_quota(mut self, quota: Option<GuestConnectionQuota>) -> Self {
        self.quota = quota;
        self
    }
}

/// A real listener, bound and serving, spliced into a virtual endpoint.
///
/// [`Self::close`] revokes the exposure and returns once the listening socket
/// is closed, so the port can be bound again at once. Dropping this revokes it
/// too, but `Drop` cannot await: the reservation is released synchronously and
/// the accept loop is aborted, while the socket closes once the aborted task is
/// reaped, a scheduler pass later. Until then a same-port re-publish passes
/// the table check and fails its OS bind with `AddressInUse`.
///
/// Its lifetime is deliberately the *owner's* lifetime, not one guest
/// incarnation's: a supervised plugin that restarts re-registers its virtual
/// listener while this stays bound, so external clients see a readiness wait
/// rather than a port that vanishes and returns.
#[derive(Debug)]
pub struct PublishedPort {
    owner: PortOwner,
    name: Arc<str>,
    protocol: Protocol,
    local_addr: SocketAddr,
    target: SocketAddr,
    reservation: PortReservation,
    task: tokio::task::JoinHandle<()>,
}

impl PublishedPort {
    /// The real address external clients connect to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The virtual address inside the owner's loopback that this splices into.
    pub fn target(&self) -> SocketAddr {
        self.target
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn owner(&self) -> &PortOwner {
        &self.owner
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Stop serving new connections without waiting for the socket to close.
    pub(crate) fn abort(&self) {
        self.task.abort();
    }

    /// Revoke the exposure, returning once the listening socket is closed.
    /// The port-table reservation is released after the socket, so the table
    /// never reports free a port the OS still holds.
    pub async fn close(mut self) {
        self.task.abort();
        // A cancelled task drops its future, and with it the listener, before
        // its handle resolves.
        let _ = (&mut self.task).await;
    }
}

/// [`PublishedPort::close`] each of `ports`, concurrently.
pub async fn close_all(ports: Vec<PublishedPort>) {
    futures::future::join_all(ports.into_iter().map(PublishedPort::close)).await;
}

impl Drop for PublishedPort {
    fn drop(&mut self) {
        self.task.abort();
        debug!(
            owner = %self.owner,
            port = %self.name,
            addr = %self.local_addr,
            "unpublished port"
        );
        // `reservation` releases the port table entry on its own drop, after
        // the listener task is gone.
        let _ = &self.reservation;
    }
}

/// Bind `host_port` and splice every accepted connection into `target` inside
/// `network`.
///
/// The listener is bound before this returns, so a port conflict is an error
/// here — at owner start, with a name attached — rather than a mystery later.
/// The guest's virtual listener does *not* need to exist yet: connections
/// arriving before it does wait out
/// [`PublishConfig::readiness_timeout`].
///
/// # Errors
///
/// Fails if publishing is disabled, the port is outside the configured range,
/// the port is already reserved by another owner, or the OS refuses the bind.
#[instrument(skip_all, fields(owner = %request.owner, port = %request.name))]
async fn publish_tcp(
    config: &PublishConfig,
    table: &Arc<PortTable>,
    request: PublishRequest,
) -> Result<PublishedPort> {
    let PublishRequest {
        owner,
        name,
        host_port,
        target,
        network,
        quota,
        ..
    } = request;
    if !config.enabled {
        bail!(
            "{owner} declares published port '{name}', but this host does not allow publishing. \
             Enable it to honor the declaration (wash --publish-ports, chart \
             networking.publishPorts)"
        );
    }
    config.check_in_range(host_port)?;

    let bind_addr = SocketAddr::new(config.bind_address, host_port);
    // Reserve a concrete port before binding, so a clash with another owner is
    // reported as a conflict naming the holder rather than as a bare
    // `AddressInUse` from the OS. An ephemeral request (port 0) has no address
    // to reserve yet.
    let requested = (host_port != 0)
        .then(|| table.reserve(Protocol::Tcp, bind_addr, owner.clone()))
        .transpose()?;

    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind published port {bind_addr} for {owner}"))?;
    let local_addr = listener
        .local_addr()
        .context("failed to read published listener address")?;

    // Key the reservation on what was actually bound. For an ephemeral request
    // the requested address was `:0`, which would make the table answer "no" for
    // the port that is really open — and the table is what tells the rest of the
    // host which addresses it published.
    let reservation = match requested {
        Some(reservation) if reservation.addr() == local_addr => reservation,
        stale => {
            drop(stale);
            table.reserve(Protocol::Tcp, local_addr, owner.clone())?
        }
    };

    let permits = Arc::new(Semaphore::new(config.max_connections_per_port.max(1)));
    let readiness_timeout = config.readiness_timeout;
    let idle_timeout = config.idle_timeout;

    let task = tokio::spawn(
        accept_loop(
            listener,
            target,
            network,
            permits,
            quota,
            readiness_timeout,
            idle_timeout,
            owner.clone(),
            Arc::clone(&name),
        )
        .in_current_span(),
    );

    info!(
        addr = %local_addr,
        %target,
        "published port"
    );

    Ok(PublishedPort {
        owner,
        name,
        protocol: Protocol::Tcp,
        local_addr,
        target,
        reservation,
        task,
    })
}

/// Bind and serve a TCP port until the returned [`PublishedPort`] is dropped.
///
/// # Errors
///
/// Fails for other protocols, disabled publishing, ports outside the configured
/// range, reservation conflicts, or OS bind errors.
pub async fn publish(
    config: &PublishConfig,
    table: &Arc<PortTable>,
    request: PublishRequest,
) -> Result<PublishedPort> {
    if request.protocol != Protocol::Tcp {
        bail!(
            "{} declares published port '{}' as {}, but only TCP ports can be published",
            request.owner,
            request.name,
            request.protocol
        );
    }
    publish_tcp(config, table, request).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::host::ports::tests::{addr, quota, test_config, wait_for_available_slots};
    use core::time::Duration;
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn publishing_is_refused_unless_the_host_enabled_it() {
        let table = PortTable::new();
        let config = PublishConfig::default();
        let err = publish_tcp(
            &config,
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "grpc",
                31000,
                addr("127.0.0.1:50051"),
                NetworkHandle::new(),
            ),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("--publish-ports"), "got: {err}");
        // A refused publish leaves no reservation behind.
        assert!(!table.is_published(Protocol::Tcp, addr("127.0.0.1:31000")));
    }

    #[tokio::test]
    async fn a_port_outside_the_configured_range_is_refused() {
        let table = PortTable::new();
        let config = PublishConfig {
            port_range: Some((31000, 32767)),
            ..test_config()
        };
        let err = publish_tcp(
            &config,
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "grpc",
                8080,
                addr("127.0.0.1:50051"),
                NetworkHandle::new(),
            ),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("publish-port-range"), "got: {err}");
    }

    /// An ephemeral request must end up recorded under the port it actually got,
    /// not under `:0` — the table is what tells the rest of the host which
    /// addresses it published.
    #[tokio::test]
    async fn an_ephemeral_publish_is_reserved_under_the_port_it_got() {
        let table = PortTable::new();
        let published = publish_tcp(
            &test_config(),
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "grpc",
                0,
                addr("127.0.0.1:50051"),
                NetworkHandle::new(),
            ),
        )
        .await
        .unwrap();

        assert_ne!(published.local_addr().port(), 0);
        assert!(table.is_published(Protocol::Tcp, published.local_addr()));
        assert!(!table.is_published(Protocol::Tcp, addr("127.0.0.1:0")));
    }

    /// The real listener must be bound before `publish_tcp` returns, so a
    /// conflict is an owner-start failure rather than a surprise later.
    #[tokio::test]
    async fn the_real_port_is_bound_before_the_guest_exists() {
        let table = PortTable::new();
        let published = publish_tcp(
            &test_config(),
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "grpc",
                0,
                addr("127.0.0.1:50051"),
                NetworkHandle::new(),
            ),
        )
        .await
        .unwrap();

        // Nothing is listening in the virtual network, but the real port
        // accepts: the connection waits out the readiness window.
        let connected = TcpStream::connect(published.local_addr()).await;
        assert!(connected.is_ok(), "real port should accept immediately");
    }

    #[tokio::test]
    async fn dropping_a_published_port_closes_the_listener() {
        let table = PortTable::new();
        let quota = quota(1);
        let published = publish_tcp(
            &PublishConfig {
                readiness_timeout: Duration::from_secs(60),
                ..test_config()
            },
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "grpc",
                0,
                addr("127.0.0.1:50051"),
                NetworkHandle::new(),
            )
            .with_quota(Some(quota.clone())),
        )
        .await
        .unwrap();
        let real_addr = published.local_addr();
        assert!(table.is_published(Protocol::Tcp, real_addr));

        let _pending = TcpStream::connect(real_addr).await.unwrap();
        wait_for_available_slots(&quota, 0).await;
        drop(published);
        // The reservation goes synchronously.
        assert!(!table.is_published(Protocol::Tcp, real_addr));
        wait_for_available_slots(&quota, 1).await;

        // The socket closes when the aborted accept task is reaped, which is a
        // scheduler pass away rather than immediate.
        let freed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(listener) = TcpListener::bind(real_addr).await {
                    return listener;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            freed.is_ok(),
            "port should be free shortly after the publisher is dropped"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closing_a_published_port_frees_it_at_once() {
        let table = PortTable::new();
        let published = publish_tcp(
            &test_config(),
            &table,
            PublishRequest::new(
                Protocol::Tcp,
                PortOwner::Plugin("gateway".into()),
                "grpc",
                0,
                addr("127.0.0.1:50051"),
                NetworkHandle::new(),
            ),
        )
        .await
        .unwrap();
        let real_addr = published.local_addr();
        let _pending = TcpStream::connect(real_addr).await.unwrap();

        published.close().await;
        assert!(!table.is_published(Protocol::Tcp, real_addr));
        assert!(
            TcpStream::connect(real_addr).await.is_err(),
            "the listener must be closed when close returns"
        );
        TcpListener::bind(real_addr)
            .await
            .expect("the port must be free when close returns");
    }
}
