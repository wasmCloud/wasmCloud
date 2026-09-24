//! Host component plugin using the standard wasi:tls client.

mod bindings {
    wit_bindgen::generate!({
        world: "tls-plugin",
        generate_all,
    });
}

use bindings::exports::acme::tlsprobe::probe::Guest;
use bindings::wasi::sockets::types::{
    IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, TcpSocket,
};
use bindings::wit_stream;

struct Component;

fn parse_addr(addr: &str) -> Option<IpSocketAddress> {
    let (host, port) = addr.rsplit_once(':')?;
    let mut octets = host.split('.').map(|o| o.parse::<u8>());
    let address = (
        octets.next()?.ok()?,
        octets.next()?.ok()?,
        octets.next()?.ok()?,
        octets.next()?.ok()?,
    );
    Some(IpSocketAddress::Ipv4(Ipv4SocketAddress {
        port: port.parse().ok()?,
        address,
    }))
}

/// Far past every buffer between the guest and the server, so a server that
/// echoes as it reads pushes back on the guest's writes while they run.
const PAYLOAD: usize = 1024 * 1024;

async fn ping_tls(sock: TcpSocket, server_name: String) -> String {
    use bindings::wasi::tls::client;
    let (sock_rx, _sock_rx_done) = sock.receive();
    let conn = client::Connector::new();
    let (tls_rx, tls_rx_done) = conn.receive(sock_rx);
    let (mut data_tx, data_rx) = wit_stream::new();
    let (tls_tx, tls_tx_done) = conn.send(data_rx);
    let _sock_tx_done = sock.send(tls_tx);

    match client::Connector::connect(conn, server_name).await {
        Ok(()) => {
            let mut payload = vec![b'x'; PAYLOAD];
            payload.extend_from_slice(b"\r\n");
            // Write and read at once: both directions under backpressure.
            let write = async move {
                let unwritten = data_tx.write_all(payload).await;
                drop(data_tx);
                if !unwritten.is_empty() {
                    return Err("error: write".to_string());
                }
                tls_tx_done.await.map_err(|e| format!("error: send: {}", e.to_debug_string()))
            };
            let read = async move {
                let reply = tls_rx.collect().await;
                tls_rx_done.await.map_err(|e| format!("error: receive: {}", e.to_debug_string()))?;
                Ok(reply)
            };
            match futures::try_join!(write, read) {
                Ok(((), reply)) => String::from_utf8_lossy(&reply).into_owned(),
                Err(err) => err,
            }
        }
        Err(e) => format!("error: connect: {}", e.to_debug_string()),
    }
}

impl Guest for Component {
    async fn ping(addr: String, server_name: String) -> String {
        let Some(addr) = parse_addr(&addr) else {
            return "error: addr".to_string();
        };
        let Ok(sock) = TcpSocket::create(IpAddressFamily::Ipv4) else {
            return "error: socket".to_string();
        };
        if let Err(e) = sock.connect(addr).await {
            return format!("error: tcp connect: {e:?}");
        }
        ping_tls(sock, server_name).await
    }
}

bindings::export!(Component with_types_in bindings);
