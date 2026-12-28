use super::host_network::{ip_socket_address_to_socket_addr, socket_addr_to_ip_socket_address};
use super::network::{SocketError, SocketResult};
use super::p2_udp::{IncomingDatagramStream, OutgoingDatagramStream};
use super::util::{is_valid_address_family, is_valid_remote_address};
use super::{
    MAX_UDP_DATAGRAM_SIZE, SocketAddrUse, SocketAddressFamily, UdpSocket, WasiSocketsCtxView,
};
use async_trait::async_trait;
use std::net::SocketAddr;
use tokio::io::Interest;
use wasmtime::component::Resource;
use wasmtime_wasi::p2::bindings::sockets::network::{
    ErrorCode, IpAddressFamily, IpSocketAddress, Network,
};
use wasmtime_wasi::p2::bindings::sockets::udp;
use wasmtime_wasi_io::poll::DynPollable;
use wasmtime_wasi_io::poll::Pollable;

/// Rebind a borrowed resource from the upstream type to our local type.
fn rebind_udp_borrow(this: &Resource<udp::UdpSocket>) -> Resource<UdpSocket> {
    Resource::<UdpSocket>::new_borrow(this.rep())
}

/// Rebind an owned resource from the upstream type to our local type (for drop).
fn rebind_udp_own(this: Resource<udp::UdpSocket>) -> Resource<UdpSocket> {
    Resource::<UdpSocket>::new_own(this.rep())
}

/// Rebind a borrowed resource from the upstream network type to our local type.
fn rebind_network_borrow(this: &Resource<Network>) -> Resource<super::network::Network> {
    Resource::<super::network::Network>::new_borrow(this.rep())
}

/// Rebind a borrowed resource from the upstream incoming datagram stream type to our local type.
fn rebind_incoming_borrow(
    this: &Resource<udp::IncomingDatagramStream>,
) -> Resource<IncomingDatagramStream> {
    Resource::<IncomingDatagramStream>::new_borrow(this.rep())
}

/// Rebind an owned resource from the upstream incoming datagram stream type to our local type (for drop).
fn rebind_incoming_own(
    this: Resource<udp::IncomingDatagramStream>,
) -> Resource<IncomingDatagramStream> {
    Resource::<IncomingDatagramStream>::new_own(this.rep())
}

/// Rebind a borrowed resource from the upstream outgoing datagram stream type to our local type.
fn rebind_outgoing_borrow(
    this: &Resource<udp::OutgoingDatagramStream>,
) -> Resource<OutgoingDatagramStream> {
    Resource::<OutgoingDatagramStream>::new_borrow(this.rep())
}

/// Rebind an owned resource from the upstream outgoing datagram stream type to our local type (for drop).
fn rebind_outgoing_own(
    this: Resource<udp::OutgoingDatagramStream>,
) -> Resource<OutgoingDatagramStream> {
    Resource::<OutgoingDatagramStream>::new_own(this.rep())
}

impl udp::Host for WasiSocketsCtxView<'_> {}

impl udp::HostUdpSocket for WasiSocketsCtxView<'_> {
    async fn start_bind(
        &mut self,
        this: Resource<udp::UdpSocket>,
        network: Resource<Network>,
        local_address: IpSocketAddress,
    ) -> SocketResult<()> {
        let this = rebind_udp_borrow(&this);
        let network = rebind_network_borrow(&network);
        let local_address = ip_socket_address_to_socket_addr(local_address);
        let check = self.table.get(&network)?.socket_addr_check.clone();
        let allowed = check
            .check(local_address, SocketAddrUse::UdpBind)
            .map_err(super::network::socket_error_from_util)?;
        let local_address = allowed.addr;

        let socket = self.table.get_mut(&this)?;

        let mut loopback = self
            .ctx
            .loopback
            .lock()
            .map_err(|e| SocketError::trap(wasmtime::format_err!("{e}")))?;
        socket
            .bind(local_address, &mut loopback)
            .map_err(super::network::socket_error_from_util)?;
        socket.set_socket_addr_check(Some(check));

        Ok(())
    }

    fn finish_bind(&mut self, this: Resource<udp::UdpSocket>) -> SocketResult<()> {
        let this = rebind_udp_borrow(&this);
        self.table
            .get_mut(&this)?
            .finish_bind()
            .map_err(super::network::socket_error_from_util)?;
        Ok(())
    }

    async fn stream(
        &mut self,
        this: Resource<udp::UdpSocket>,
        remote_address: Option<IpSocketAddress>,
    ) -> SocketResult<(
        Resource<udp::IncomingDatagramStream>,
        Resource<udp::OutgoingDatagramStream>,
    )> {
        let this = rebind_udp_borrow(&this);

        let has_active_streams = self
            .table
            .iter_children(&this)?
            .map(|child| child.entry())
            .any(|c| c.is::<IncomingDatagramStream>() || c.is::<OutgoingDatagramStream>());

        if has_active_streams {
            return Err(SocketError::trap(wasmtime::format_err!(
                "UDP streams not dropped yet"
            )));
        }

        let socket = self.table.get_mut(&this)?;
        // Reassigned below if the policy rewrote it, so the streams built at the
        // end address what was actually connected rather than what was asked for.
        let mut remote_address = remote_address.map(ip_socket_address_to_socket_addr);

        if !socket.is_bound() {
            return Err(ErrorCode::InvalidState.into());
        }

        let mut connect_plane = None;
        let mut valid_until = None;
        if let Some(connect_addr) = remote_address {
            let Some(check) = socket.socket_addr_check() else {
                return Err(ErrorCode::InvalidState.into());
            };
            let allowed = check
                .check(connect_addr, SocketAddrUse::UdpConnect)
                .map_err(super::network::socket_error_from_util)?;
            connect_plane = Some(allowed.plane);
            valid_until = allowed.valid_until;
            let connect_addr = allowed.addr;
            remote_address = Some(connect_addr);
            let mut loopback = self
                .ctx
                .loopback
                .lock()
                .map_err(|e| SocketError::trap(wasmtime::format_err!("{e}")))?;
            socket
                .connect(connect_addr, allowed.plane, valid_until, &mut loopback)
                .map_err(super::network::socket_error_from_util)?;
            // Held for the socket's life: one descriptor, however many
            // datagrams it goes on to send.
            socket.hold_quota_slot(allowed.permit);
        } else if socket.is_connected() {
            let mut loopback = self
                .ctx
                .loopback
                .lock()
                .map_err(|e| SocketError::trap(wasmtime::format_err!("{e}")))?;
            socket
                .disconnect(&mut loopback)
                .map_err(super::network::socket_error_from_util)?;
        }
        // Which network carries this socket's datagrams: the policy's answer for
        // the peer it connected to, or — for an unconnected socket — the address
        // it was bound on.
        let is_loopback = connect_plane
            .map(|plane| plane == crate::sockets::Plane::Virtual)
            .or_else(|| remote_address.map(|addr| addr.ip().to_canonical().is_loopback()));

        let (incoming_stream, outgoing_stream) = match (socket, is_loopback) {
            (UdpSocket::Network(socket), ..)
            | (UdpSocket::Unspecified { net: socket, .. }, Some(false)) => (
                IncomingDatagramStream::Network(super::p2_udp::NetworkIncomingDatagramStream {
                    inner: socket.socket().clone(),
                    remote_address,
                    egress_peers: socket.egress_peers(),
                    socket_addr_check: socket.socket_addr_check().cloned(),
                }),
                OutgoingDatagramStream::Network(super::p2_udp::NetworkOutgoingDatagramStream {
                    inner: socket.socket().clone(),
                    remote_address,
                    valid_until,
                    family: socket.address_family(),
                    check_send_permit_count: 0,
                    socket_addr_check: socket.socket_addr_check().cloned(),
                    egress_peers: socket.egress_peers(),
                }),
            ),
            (UdpSocket::Loopback(socket), ..)
            | (UdpSocket::Unspecified { lo: socket, .. }, Some(true)) => {
                let (rx, tx) = socket
                    .p2_udp_streams(remote_address)
                    .map_err(super::network::socket_error_from_util)?;
                (
                    IncomingDatagramStream::Loopback(rx),
                    OutgoingDatagramStream::Loopback(tx),
                )
            }
            (UdpSocket::Unspecified { lo, net }, None) => {
                let (lo_rx, lo_tx) = lo
                    .p2_udp_streams(remote_address)
                    .map_err(super::network::socket_error_from_util)?;
                (
                    IncomingDatagramStream::Unspecified {
                        lo: lo_rx,
                        net: super::p2_udp::NetworkIncomingDatagramStream {
                            inner: net.socket().clone(),
                            remote_address,
                            egress_peers: net.egress_peers(),
                            socket_addr_check: net.socket_addr_check().cloned(),
                        },
                    },
                    OutgoingDatagramStream::Unspecified {
                        lo: lo_tx,
                        net: super::p2_udp::NetworkOutgoingDatagramStream {
                            inner: net.socket().clone(),
                            remote_address,
                            valid_until,
                            family: net.address_family(),
                            check_send_permit_count: 0,
                            socket_addr_check: net.socket_addr_check().cloned(),
                            egress_peers: net.egress_peers(),
                        },
                    },
                )
            }
        };
        let incoming: Resource<IncomingDatagramStream> =
            self.table.push_child(incoming_stream, &this)?;
        let outgoing: Resource<OutgoingDatagramStream> =
            self.table.push_child(outgoing_stream, &this)?;
        Ok((
            Resource::new_own(incoming.rep()),
            Resource::new_own(outgoing.rep()),
        ))
    }

    fn local_address(&mut self, this: Resource<udp::UdpSocket>) -> SocketResult<IpSocketAddress> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get(&this)?;
        socket
            .local_address()
            .map(socket_addr_to_ip_socket_address)
            .map_err(super::network::socket_error_from_util)
    }

    fn remote_address(&mut self, this: Resource<udp::UdpSocket>) -> SocketResult<IpSocketAddress> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get(&this)?;
        socket
            .remote_address()
            .map(socket_addr_to_ip_socket_address)
            .map_err(super::network::socket_error_from_util)
    }

    fn address_family(
        &mut self,
        this: Resource<udp::UdpSocket>,
    ) -> wasmtime::Result<IpAddressFamily> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get(&this)?;
        Ok(socket.address_family().into())
    }

    fn unicast_hop_limit(&mut self, this: Resource<udp::UdpSocket>) -> SocketResult<u8> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get(&this)?;
        socket
            .unicast_hop_limit()
            .map_err(super::network::socket_error_from_util)
    }

    fn set_unicast_hop_limit(
        &mut self,
        this: Resource<udp::UdpSocket>,
        value: u8,
    ) -> SocketResult<()> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get_mut(&this)?;
        socket
            .set_unicast_hop_limit(value)
            .map_err(super::network::socket_error_from_util)?;
        Ok(())
    }

    fn receive_buffer_size(&mut self, this: Resource<udp::UdpSocket>) -> SocketResult<u64> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get(&this)?;
        socket
            .receive_buffer_size()
            .map_err(super::network::socket_error_from_util)
    }

    fn set_receive_buffer_size(
        &mut self,
        this: Resource<udp::UdpSocket>,
        value: u64,
    ) -> SocketResult<()> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get_mut(&this)?;
        socket
            .set_receive_buffer_size(value)
            .map_err(super::network::socket_error_from_util)?;
        Ok(())
    }

    fn send_buffer_size(&mut self, this: Resource<udp::UdpSocket>) -> SocketResult<u64> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get(&this)?;
        socket
            .send_buffer_size()
            .map_err(super::network::socket_error_from_util)
    }

    fn set_send_buffer_size(
        &mut self,
        this: Resource<udp::UdpSocket>,
        value: u64,
    ) -> SocketResult<()> {
        let this = rebind_udp_borrow(&this);
        let socket = self.table.get_mut(&this)?;
        socket
            .set_send_buffer_size(value)
            .map_err(super::network::socket_error_from_util)?;
        Ok(())
    }

    fn subscribe(
        &mut self,
        this: Resource<udp::UdpSocket>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        let this = rebind_udp_borrow(&this);
        wasmtime_wasi_io::poll::subscribe(self.table, this)
    }

    fn drop(&mut self, this: Resource<udp::UdpSocket>) -> wasmtime::Result<()> {
        let this = rebind_udp_own(this);
        // As in the filesystem implementation, we assume closing a socket
        // doesn't block.
        let socket = self.table.delete(this)?;
        let mut loopback = self
            .ctx
            .loopback
            .lock()
            .map_err(|e| wasmtime::format_err!("{e}"))?;
        socket.drop(&mut loopback)?;

        Ok(())
    }
}

#[async_trait]
impl Pollable for UdpSocket {
    async fn ready(&mut self) {
        // None of the socket-level operations block natively
    }
}

impl udp::HostIncomingDatagramStream for WasiSocketsCtxView<'_> {
    fn receive(
        &mut self,
        this: Resource<udp::IncomingDatagramStream>,
        max_results: u64,
    ) -> SocketResult<Vec<udp::IncomingDatagram>> {
        let this = rebind_incoming_borrow(&this);

        // Returns Ok(None) when the message was dropped.
        fn recv_one(
            stream: &super::p2_udp::NetworkIncomingDatagramStream,
        ) -> SocketResult<Option<udp::IncomingDatagram>> {
            let mut buf = [0; MAX_UDP_DATAGRAM_SIZE];
            let (size, received_addr) = stream
                .inner
                .try_recv_from(&mut buf)
                .map_err(super::network::socket_error_from_io)?;
            debug_assert!(size <= buf.len());

            match stream.remote_address {
                Some(connected_addr) if connected_addr != received_addr => {
                    // Normally, this should have already been checked for us by the OS.
                    return Ok(None);
                }
                _ => {}
            }

            // An unspecified-bound socket is reachable on every interface, so
            // it hears from anyone. Deliver only what answers something the
            // guest sent: a reply is what makes it a client, and anything else
            // would make it an unsolicited server on a real interface.
            if let Some(peers) = stream.egress_peers.as_ref()
                && !peers
                    .lock()
                    .is_ok_and(|peers| peers.contains(&received_addr))
            {
                return Ok(None);
            }

            if stream.socket_addr_check.as_ref().is_some_and(|check| {
                check
                    .check(received_addr, SocketAddrUse::UdpReceive)
                    .is_err()
            }) {
                return Ok(None);
            }

            Ok(Some(udp::IncomingDatagram {
                data: buf.get(..size).unwrap_or_default().into(),
                remote_address: socket_addr_to_ip_socket_address(received_addr),
            }))
        }

        let max_results: usize = max_results.try_into().unwrap_or(usize::MAX);

        if max_results == 0 {
            return Ok(vec![]);
        }

        let mut datagrams = vec![];

        let stream = self.table.get_mut(&this)?;
        let stream = match stream {
            IncomingDatagramStream::Network(stream) => stream,
            IncomingDatagramStream::Loopback(stream) => {
                stream
                    .recv(&mut datagrams, max_results)
                    .map_err(super::network::socket_error_from_util)?;
                return Ok(datagrams);
            }
            IncomingDatagramStream::Unspecified { net, lo } => {
                lo.recv(&mut datagrams, max_results)
                    .map_err(super::network::socket_error_from_util)?;
                net
            }
        };

        while datagrams.len() < max_results {
            match recv_one(stream) {
                Ok(Some(datagram)) => {
                    datagrams.push(datagram);
                }
                Ok(None) => {
                    // Message was dropped
                }
                Err(_) if !datagrams.is_empty() => {
                    return Ok(datagrams);
                }
                Err(e) if matches!(e.downcast_ref(), Some(ErrorCode::WouldBlock)) => {
                    return Ok(datagrams);
                }
                Err(e) => {
                    return Err(e);
                }
            }
        }

        Ok(datagrams)
    }

    fn subscribe(
        &mut self,
        this: Resource<udp::IncomingDatagramStream>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        let this = rebind_incoming_borrow(&this);
        wasmtime_wasi_io::poll::subscribe(self.table, this)
    }

    async fn drop(&mut self, this: Resource<udp::IncomingDatagramStream>) -> wasmtime::Result<()> {
        let this = rebind_incoming_own(this);
        // As in the filesystem implementation, we assume closing a socket
        // doesn't block.
        let dropped = self.table.delete(this)?;
        drop(dropped);

        Ok(())
    }
}

#[async_trait]
impl Pollable for IncomingDatagramStream {
    async fn ready(&mut self) {
        let stream = match self {
            IncomingDatagramStream::Network(stream) => stream,
            IncomingDatagramStream::Loopback(stream) => {
                if stream.received.is_some() {
                    return;
                }
                let mut rx = stream.rx.lock().await;
                stream.received = rx.recv().await;
                return;
            }
            IncomingDatagramStream::Unspecified { net, lo } => {
                if lo.received.is_some() {
                    return;
                }
                let mut lo_rx = lo.rx.lock().await;
                let mut net_ready = core::pin::pin!(async {
                    // FIXME: Add `Interest::ERROR` when we update to tokio 1.32.
                    _ = net.inner.ready(Interest::READABLE).await;
                });
                core::future::poll_fn(|cx| match lo_rx.poll_recv(cx) {
                    core::task::Poll::Ready(received) => {
                        lo.received = received;
                        core::task::Poll::Ready(())
                    }
                    core::task::Poll::Pending => net_ready.as_mut().poll(cx),
                })
                .await;
                return;
            }
        };
        _ = stream
            .inner
            .ready(Interest::READABLE.add(Interest::ERROR))
            .await;
    }
}

impl udp::HostOutgoingDatagramStream for WasiSocketsCtxView<'_> {
    fn check_send(&mut self, this: Resource<udp::OutgoingDatagramStream>) -> SocketResult<u64> {
        let this = rebind_outgoing_borrow(&this);
        let stream = self.table.get_mut(&this)?;
        let is_unspecified = matches!(stream, &mut OutgoingDatagramStream::Unspecified { .. });
        let stream = match stream {
            OutgoingDatagramStream::Network(stream) => stream,
            OutgoingDatagramStream::Loopback(lo) => return Ok(lo.check_send().into()),
            OutgoingDatagramStream::Unspecified { net, lo } => {
                if !lo.check_send() {
                    return Ok(0);
                }
                net
            }
        };

        let count: u64 =
            if std::pin::pin!(stream.inner.ready(Interest::WRITABLE.add(Interest::ERROR)))
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_ready()
            {
                16
            } else {
                0
            };

        let count = if is_unspecified { count.min(1) } else { count };
        stream.check_send_permit_count = count as usize;
        Ok(count)
    }

    fn send(
        &mut self,
        this: Resource<udp::OutgoingDatagramStream>,
        datagrams: Vec<udp::OutgoingDatagram>,
    ) -> SocketResult<u64> {
        let this = rebind_outgoing_borrow(&this);

        /// Resolve one datagram's destination, returning the address to use and
        /// — when the policy was consulted — the plane it put that address on.
        ///
        /// The address may differ from the one the guest supplied: an
        /// internal-zone sentinel resolves here, so the caller must send to
        /// what this returns. `None` for the plane means the socket is
        /// connected: connect chose the plane, and the peer is decided again
        /// here only once `valid_until` has passed.
        fn prepare_one(
            remote_address: Option<SocketAddr>,
            valid_until: &mut Option<std::time::Instant>,
            family: SocketAddressFamily,
            socket_addr_check: Option<&super::SocketAddrCheck>,
            datagram: &udp::OutgoingDatagram,
        ) -> SocketResult<(SocketAddr, Option<super::Plane>)> {
            if datagram.data.len() > MAX_UDP_DATAGRAM_SIZE {
                return Err(ErrorCode::DatagramTooLarge.into());
            }

            let provided_addr = datagram
                .remote_address
                .map(ip_socket_address_to_socket_addr);
            let (addr, plane) = match (remote_address, provided_addr) {
                (None, Some(addr)) => {
                    let Some(check) = socket_addr_check else {
                        return Err(ErrorCode::InvalidState.into());
                    };
                    let allowed = check
                        .check(addr, SocketAddrUse::UdpOutgoingDatagram)
                        .map_err(super::network::socket_error_from_util)?;
                    (allowed.addr, Some(allowed.plane))
                }
                (Some(connected_addr), provided_addr)
                    if provided_addr.is_none_or(|provided| provided == connected_addr) =>
                {
                    if valid_until.is_some() {
                        let Some(check) = socket_addr_check else {
                            return Err(ErrorCode::InvalidState.into());
                        };
                        check
                            .refresh_connected(connected_addr, valid_until)
                            .map_err(super::network::socket_error_from_util)?;
                    }
                    (connected_addr, None)
                }
                _ => return Err(ErrorCode::InvalidArgument.into()),
            };

            if !is_valid_remote_address(addr) || !is_valid_address_family(addr.ip(), family) {
                return Err(ErrorCode::InvalidArgument.into());
            }
            Ok((addr, plane))
        }

        fn send_one_net(
            stream: &super::p2_udp::NetworkOutgoingDatagramStream,
            datagram: &udp::OutgoingDatagram,
            addr: SocketAddr,
        ) -> SocketResult<()> {
            // Remember the peer before sending, so its reply is admitted by
            // the receive path even if it beats us back.
            if let Some(peers) = stream.egress_peers.as_ref()
                && let Ok(mut peers) = peers.lock()
            {
                peers.insert(addr);
            }
            if stream.remote_address == Some(addr) {
                stream
                    .inner
                    .try_send(&datagram.data)
                    .map_err(super::network::socket_error_from_io)?;
            } else {
                stream
                    .inner
                    .try_send_to(&datagram.data, addr)
                    .map_err(super::network::socket_error_from_io)?;
            }

            Ok(())
        }

        fn send_one_lo(
            stream: &mut super::p2_udp::LoopbackOutgoingDatagramStream,
            datagram: udp::OutgoingDatagram,
            loopback: &std::sync::Mutex<super::loopback::Network>,
        ) -> SocketResult<()> {
            // A virtual peer's decision does not lapse.
            let (addr, _plane) = prepare_one(
                stream.remote_address,
                &mut None,
                stream.family,
                stream.socket_addr_check.as_ref(),
                &datagram,
            )?;
            let Some(mut permit) = stream.permit.take() else {
                return Err(SocketError::trap(wasmtime::format_err!(
                    "unpermitted: must call check-send first"
                )));
            };
            if permit.num_permits() < datagram.data.len() {
                return Err(ErrorCode::DatagramTooLarge.into());
            }
            let required = core::num::NonZeroUsize::new(datagram.data.len())
                .unwrap_or(core::num::NonZeroUsize::MIN);
            let Some(unused) = permit.num_permits().checked_sub(required.into()) else {
                return Err(ErrorCode::DatagramTooLarge.into());
            };
            if unused > 0 {
                _ = permit.split(unused);
            }
            let mut loopback = loopback
                .lock()
                .map_err(|e| SocketError::trap(wasmtime::format_err!("{e}")))?;
            if let Some(endpoint) = loopback
                .connect_udp(&stream.local_address, &addr)
                .map_err(super::network::socket_error_from_util)?
            {
                endpoint.send(stream.local_address, datagram.data, Some(permit));
            }
            Ok(())
        }

        let stream = self.table.get_mut(&this)?;
        let (mut lo, stream) = match stream {
            OutgoingDatagramStream::Network(stream) => (None, stream),
            OutgoingDatagramStream::Loopback(stream) => {
                let mut datagrams = datagrams.into_iter();
                let datagram = match core::array::from_fn(|_| datagrams.next()) {
                    [None, None] => return Ok(0),
                    [Some(datagram), None] => datagram,
                    _ => {
                        return Err(SocketError::trap(wasmtime::format_err!(
                            "unpermitted: argument exceeds permitted size"
                        )));
                    }
                };
                send_one_lo(stream, datagram, &self.ctx.loopback)?;
                return Ok(1);
            }
            OutgoingDatagramStream::Unspecified { lo, net } => {
                if datagrams.len() > 1 {
                    return Err(SocketError::trap(wasmtime::format_err!(
                        "unpermitted: argument exceeds permitted size"
                    )));
                }
                (Some(lo), net)
            }
        };

        if datagrams.is_empty() {
            return Ok(0);
        }

        if datagrams.len() > stream.check_send_permit_count {
            return Err(SocketError::trap(wasmtime::format_err!(
                "unpermitted: argument exceeds permitted size"
            )));
        }

        stream.check_send_permit_count -= datagrams.len();

        let mut count = 0;

        for datagram in datagrams {
            // A refusal part-way through a batch — a grant that lapsed between
            // two datagrams — reports what was sent, like a failed send below.
            // An error would have the guest retry datagrams already delivered.
            let (addr, plane) = match prepare_one(
                stream.remote_address,
                &mut stream.valid_until,
                stream.family,
                stream.socket_addr_check.as_ref(),
                &datagram,
            ) {
                Ok(prepared) => prepared,
                Err(_) if count > 0 => return Ok(count),
                Err(e) => return Err(e),
            };

            // The policy says which network carries this datagram. The address
            // cannot: a sentinel resolved to the machine's own loopback looks
            // exactly like the guest's virtual loopback by then, so dispatching
            // on `is_loopback` would send host-plane traffic into the virtual
            // network, where it is dropped in silence.
            let virtual_plane = match plane {
                Some(plane) => plane == crate::sockets::Plane::Virtual,
                None => addr.ip().to_canonical().is_loopback(),
            };
            if virtual_plane && let Some(stream) = lo.as_mut() {
                send_one_lo(stream, datagram, &self.ctx.loopback)?;
                count += 1;
                continue;
            }
            match send_one_net(stream, &datagram, addr) {
                Ok(_) => count += 1,
                Err(_) if count > 0 => {
                    // WIT: "If at least one datagram has been sent successfully, this function never returns an error."
                    return Ok(count);
                }
                Err(e) if matches!(e.downcast_ref(), Some(ErrorCode::WouldBlock)) => {
                    debug_assert!(count == 0);
                    return Ok(0);
                }
                Err(e) => {
                    return Err(e);
                }
            }
        }

        Ok(count)
    }

    fn subscribe(
        &mut self,
        this: Resource<udp::OutgoingDatagramStream>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        let this = rebind_outgoing_borrow(&this);
        wasmtime_wasi_io::poll::subscribe(self.table, this)
    }

    async fn drop(&mut self, this: Resource<udp::OutgoingDatagramStream>) -> wasmtime::Result<()> {
        let this = rebind_outgoing_own(this);
        // As in the filesystem implementation, we assume closing a socket
        // doesn't block.
        let dropped = self.table.delete(this)?;
        drop(dropped);

        Ok(())
    }
}

#[async_trait]
impl Pollable for OutgoingDatagramStream {
    async fn ready(&mut self) {
        let stream = match self {
            OutgoingDatagramStream::Network(stream) => stream,
            OutgoingDatagramStream::Loopback(stream) => {
                if stream.permit.is_none() {
                    _ = stream.permits.acquire().await;
                }
                return;
            }
            OutgoingDatagramStream::Unspecified { net, lo } => {
                if lo.permit.is_none() {
                    _ = lo.permits.acquire().await;
                }
                net
            }
        };
        _ = stream
            .inner
            .ready(Interest::WRITABLE.add(Interest::ERROR))
            .await;
    }
}

impl From<SocketAddressFamily> for IpAddressFamily {
    fn from(family: SocketAddressFamily) -> IpAddressFamily {
        match family {
            SocketAddressFamily::Ipv4 => IpAddressFamily::Ipv4,
            SocketAddressFamily::Ipv6 => IpAddressFamily::Ipv6,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::sockets::policy::{EgressMode, SocketPolicy};
    use crate::sockets::resolved_names::ResolvedNameLimits;
    use crate::sockets::{WasiSocketsCtx, WasiSocketsCtxView};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use wasmtime::component::ResourceTable;
    use wasmtime_wasi::p2::bindings::sockets::udp::{HostOutgoingDatagramStream, HostUdpSocket};
    use wasmtime_wasi::p2::bindings::sockets::{instance_network, udp_create_socket};

    /// A connected socket's peer was permitted when it connected. A grant by
    /// resolved name lapses, so each datagram has to ask again rather than
    /// ride on the connect.
    #[tokio::test]
    async fn a_connected_stream_stops_sending_once_its_name_grant_lapses() {
        let lifetime = Duration::from_millis(300);
        let policy = SocketPolicy {
            egress_mode: EgressMode::Enforce,
            allowed_hosts: Arc::from(["db.internal:9".parse().unwrap()]),
            resolved_names: ResolvedNameLimits {
                lifetime: Some(lifetime),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ctx = WasiSocketsCtx::for_store(Arc::new(policy), Arc::default(), Arc::from([]));
        let mut table = ResourceTable::new();
        let peer: SocketAddr = "10.255.255.1:9".parse().unwrap();
        ctx.resolved_names
            .record("db.internal", [peer.ip()], Instant::now());
        let mut view = WasiSocketsCtxView {
            ctx: &mut ctx,
            table: &mut table,
        };

        let network = instance_network::Host::instance_network(&mut view).unwrap();
        let socket = udp_create_socket::Host::create_udp_socket(&mut view, IpAddressFamily::Ipv4)
            .await
            .unwrap();
        HostUdpSocket::start_bind(
            &mut view,
            Resource::new_borrow(socket.rep()),
            Resource::new_borrow(network.rep()),
            socket_addr_to_ip_socket_address("0.0.0.0:0".parse().unwrap()),
        )
        .await
        .unwrap();
        HostUdpSocket::finish_bind(&mut view, Resource::new_borrow(socket.rep())).unwrap();
        let (_incoming, outgoing) = HostUdpSocket::stream(
            &mut view,
            Resource::new_borrow(socket.rep()),
            Some(socket_addr_to_ip_socket_address(peer)),
        )
        .await
        .unwrap();

        let send = |view: &mut WasiSocketsCtxView<'_>| {
            HostOutgoingDatagramStream::check_send(view, Resource::new_borrow(outgoing.rep()))
                .unwrap();
            HostOutgoingDatagramStream::send(
                view,
                Resource::new_borrow(outgoing.rep()),
                vec![udp::OutgoingDatagram {
                    data: vec![0],
                    remote_address: None,
                }],
            )
            .map_err(|e| e.downcast().expect("an error code, not a trap"))
        };

        // Whether the datagram leaves depends on the machine's routes; what
        // matters is that policy did not refuse it.
        assert!(!matches!(send(&mut view), Err(ErrorCode::AccessDenied)));

        tokio::time::sleep(lifetime + Duration::from_millis(100)).await;
        assert!(matches!(send(&mut view), Err(ErrorCode::AccessDenied)));
    }

    /// A grant that lapses between two datagrams of one batch must report the
    /// one that was sent. An error would tell the guest nothing left, and a
    /// retry of the batch would deliver the first datagram twice.
    #[tokio::test]
    async fn a_grant_lapsing_mid_batch_reports_the_datagrams_already_sent() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // A real peer, so the first datagram's delivery does not depend on the
        // machine's routes. The check puts it on the host plane and hands
        // every decision a deadline that has already passed, so each datagram
        // asks again: the first is permitted, the second refused.
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_nonblocking(true).unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let datagrams_decided = Arc::new(AtomicUsize::new(0));
        let decided = Arc::clone(&datagrams_decided);
        let mut ctx = WasiSocketsCtx {
            socket_addr_check: crate::sockets::SocketAddrCheck::new(move |addr, reason| {
                if matches!(reason, SocketAddrUse::UdpOutgoingDatagram)
                    && decided.fetch_add(1, Ordering::Relaxed) > 0
                {
                    return crate::sockets::AddrDecision::Deny(
                        crate::sockets::DenyReason::NotPermitted,
                    );
                }
                crate::sockets::AddrDecision::Allow(crate::sockets::Allowed {
                    addr,
                    plane: crate::sockets::Plane::Host,
                    permit: None,
                    valid_until: Some(Instant::now()),
                })
            }),
            ..Default::default()
        };
        let mut table = ResourceTable::new();
        let mut view = WasiSocketsCtxView {
            ctx: &mut ctx,
            table: &mut table,
        };

        let network = instance_network::Host::instance_network(&mut view).unwrap();
        let socket = udp_create_socket::Host::create_udp_socket(&mut view, IpAddressFamily::Ipv4)
            .await
            .unwrap();
        HostUdpSocket::start_bind(
            &mut view,
            Resource::new_borrow(socket.rep()),
            Resource::new_borrow(network.rep()),
            // Unspecified, so the socket has a real half for the host plane.
            socket_addr_to_ip_socket_address("0.0.0.0:0".parse().unwrap()),
        )
        .await
        .unwrap();
        HostUdpSocket::finish_bind(&mut view, Resource::new_borrow(socket.rep())).unwrap();
        let (_incoming, outgoing) = HostUdpSocket::stream(
            &mut view,
            Resource::new_borrow(socket.rep()),
            Some(socket_addr_to_ip_socket_address(peer_addr)),
        )
        .await
        .unwrap();

        let permitted =
            HostOutgoingDatagramStream::check_send(&mut view, Resource::new_borrow(outgoing.rep()))
                .unwrap();
        assert!(permitted >= 2, "check-send permitted {permitted}");
        let datagram = |byte| udp::OutgoingDatagram {
            data: vec![byte],
            remote_address: None,
        };
        let sent = HostOutgoingDatagramStream::send(
            &mut view,
            Resource::new_borrow(outgoing.rep()),
            vec![datagram(1), datagram(2)],
        )
        .map_err(|e| e.downcast().expect("an error code, not a trap"));

        assert!(matches!(sent, Ok(1)), "{sent:?}");
        assert_eq!(datagrams_decided.load(Ordering::Relaxed), 2);

        // Alone in a batch, the same refusal is an error.
        HostOutgoingDatagramStream::check_send(&mut view, Resource::new_borrow(outgoing.rep()))
            .unwrap();
        let refused = HostOutgoingDatagramStream::send(
            &mut view,
            Resource::new_borrow(outgoing.rep()),
            vec![datagram(3)],
        )
        .map_err(|e| e.downcast().expect("an error code, not a trap"));
        assert!(
            matches!(refused, Err(ErrorCode::AccessDenied)),
            "{refused:?}"
        );

        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut buf = [0u8; 8];
        assert_eq!(peer.recv(&mut buf).unwrap(), 1);
        assert_eq!(buf[0], 1);
        assert!(peer.recv(&mut buf).is_err(), "only the first datagram left");
    }

    #[tokio::test]
    async fn p2_udp_receive_preserves_progress_across_empty_polls() -> anyhow::Result<()> {
        use wasmtime_wasi::p2::bindings::sockets::udp::HostIncomingDatagramStream;

        let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?);
        let local_address = socket.local_addr()?;
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let mut table = ResourceTable::new();
        let incoming = table.push(IncomingDatagramStream::Network(
            super::super::p2_udp::NetworkIncomingDatagramStream {
                inner: Arc::clone(&socket),
                remote_address: None,
                egress_peers: None,
                socket_addr_check: None,
            },
        ))?;
        let mut ctx = WasiSocketsCtx::default();
        let mut view = WasiSocketsCtxView {
            ctx: &mut ctx,
            table: &mut table,
        };
        let receive = |view: &mut WasiSocketsCtxView<'_>| {
            HostIncomingDatagramStream::receive(view, Resource::new_borrow(incoming.rep()), 1)
        };
        assert!(
            receive(&mut view)?.is_empty(),
            "an empty socket is not a permanent failure"
        );
        for byte in 1..=3 {
            peer.send_to(&[byte], local_address).await?;
            tokio::time::timeout(Duration::from_secs(1), socket.readable()).await??;
            let datagrams = receive(&mut view)?;
            assert_eq!(datagrams.len(), 1);
            assert_eq!(
                datagrams.first().map(|d| d.data.as_slice()),
                Some([byte].as_slice())
            );
            assert!(
                receive(&mut view)?.is_empty(),
                "draining returns to nonblocking readiness"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "host_udp_tests.rs"]
mod behavior_tests;
