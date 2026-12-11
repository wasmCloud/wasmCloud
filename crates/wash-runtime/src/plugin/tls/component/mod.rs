//! Client import inspection for component plugins that declare TLS trust.

/// Which of the clients that apply a plugin's declared trust it imports.
///
/// An import under an `(implements ..)` label counts for none: these are
/// linked by interface name, so a labeled one would not reach them.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ClientImports {
    /// `wasi:tls/client`, over a guest's socket.
    pub(crate) tls_client: bool,
    /// `wasi:http`, whose outgoing requests take the grant's trust.
    pub(crate) http_client: bool,
    /// `wasi:http/client@0.3.x`, which can also apply `identity: { caller: true }`.
    pub(crate) http_client_p3: bool,
}

impl ClientImports {
    pub(crate) fn of<'a>(imports: impl IntoIterator<Item = &'a crate::wit::WitInterface>) -> Self {
        let mut clients = Self::default();
        for wit in imports.into_iter().filter(|wit| wit.name.is_none()) {
            let version = wit.version.as_ref();
            clients.tls_client |=
                wit.is_host_builtin() && wit.package == "tls" && wit.interfaces.contains("client");
            if (wit.namespace.as_str(), wit.package.as_str()) == ("wasi", "http") {
                let p2 = version.map(|v| (v.major, v.minor)) == Some((0, 2))
                    && wit.interfaces.contains("outgoing-handler");
                let p3 = version.map(|v| (v.major, v.minor)) == Some((0, 3))
                    && wit.interfaces.contains("client");
                clients.http_client |= p2 || p3;
                clients.http_client_p3 |= p3;
            }
        }
        clients
    }

    /// Whether anything here can apply declared trust at all.
    pub(crate) fn any(self) -> bool {
        self.tls_client || self.http_client
    }
}
