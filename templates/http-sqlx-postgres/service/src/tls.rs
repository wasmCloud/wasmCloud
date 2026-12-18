//! TLS to the upstream database over `wasi:tls`.
//!
//! Postgres negotiates TLS in-band. The client sends an `SSLRequest` in the
//! clear and the server answers with one byte, `S` to proceed or `N` to
//! refuse, before any TLS record is exchanged. The handshake then runs on the
//! same connection.
//!
//! `wasi:sockets` lets a socket's `send` be called only once, so the
//! plaintext `SSLRequest` and every TLS record after it go through the one
//! outbound stream the session already holds: the connector's ciphertext is
//! copied into it for the life of the session.

use crate::bindings::wasi::tls::client::Connector;
use crate::bindings::wasi::tls::types::Error as TlsError;
use crate::bindings::wit_stream;
use crate::{ByteReader, ByteWriter};

/// `SSLRequest`: an 8-byte startup-style message (length, then this code).
const SSL_REQUEST_CODE: i32 = 80877103;

/// Completion of one direction of the TLS transform. Held for the life of the
/// session: dropping it would cancel that direction.
type TlsDone = wit_bindgen::FutureReader<Result<(), TlsError>>;

/// The plaintext halves of an upgraded connection.
pub(crate) struct TlsSession {
    /// Application bytes to encrypt and send.
    pub(crate) tx: ByteWriter,
    /// Application bytes received and decrypted.
    pub(crate) rx: ByteReader,
    pub(crate) guards: TlsGuards,
}

/// Keeps both directions of the transform running.
pub(crate) struct TlsGuards {
    _sent: TlsDone,
    _received: TlsDone,
}

/// Ask the server for TLS, then run the handshake against `server_name`,
/// which the server's certificate must match.
///
/// `sock_tx` and `sock_rx` are the raw socket streams. The server's trust
/// roots are the host's `wasi:tls` provider's, not this component's.
pub(crate) async fn upgrade(
    mut sock_tx: ByteWriter,
    mut sock_rx: ByteReader,
    server_name: &str,
) -> Result<TlsSession, String> {
    let mut request = 8i32.to_be_bytes().to_vec();
    request.extend_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
    if !sock_tx.write_all(request).await.is_empty() {
        return Err("upstream closed before the TLS request was sent".to_string());
    }

    // Read exactly the one answer byte, so anything the server sends after
    // it is left for the TLS layer rather than consumed here in the clear.
    let (_, answer) = sock_rx.read(Vec::with_capacity(1)).await;
    match answer.first() {
        Some(b'S') => {}
        Some(b'N') => return Err("upstream refused TLS".to_string()),
        Some(other) => return Err(format!("unexpected answer {other:#04x} to the TLS request")),
        None => return Err("upstream closed before answering the TLS request".to_string()),
    }

    let connector = Connector::new();
    let (rx, received) = connector.receive(sock_rx);
    let (tx, plaintext) = wit_stream::new();
    let (ciphertext, sent) = connector.send(plaintext);
    wit_bindgen::spawn_local(copy(ciphertext, sock_tx));

    Connector::connect(connector, server_name.to_string())
        .await
        .map_err(|err| {
            format!(
                "TLS handshake with {server_name:?} failed: {}",
                err.to_debug_string()
            )
        })?;

    Ok(TlsSession {
        tx,
        rx,
        guards: TlsGuards {
            _sent: sent,
            _received: received,
        },
    })
}

/// Forward every byte from `from` into `to` until either side closes.
async fn copy(mut from: ByteReader, mut to: ByteWriter) {
    loop {
        let (result, chunk) = from.read(Vec::with_capacity(16 * 1024)).await;
        if !chunk.is_empty() && !to.write_all(chunk).await.is_empty() {
            return;
        }
        if matches!(result, wit_bindgen::StreamResult::Dropped) {
            return;
        }
    }
}
