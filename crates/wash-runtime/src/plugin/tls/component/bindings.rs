//! Host bindings for the host-owned TLS dialer.

crate::wasmtime::component::bindgen!({
    world: "plugin-tls",
    imports: {
        "wasmcloud:tls/dialer.[method]connection.send": store | trappable | tracing,
        "wasmcloud:tls/dialer.[method]connection.receive": store | trappable | tracing,
        default: trappable | tracing,
    },
    with: {
        "wasmcloud:tls/dialer.connection": super::Connection,
        "wasmcloud:tls/dialer.error": super::TlsError,
    },
    require_store_data_send: true,
});
