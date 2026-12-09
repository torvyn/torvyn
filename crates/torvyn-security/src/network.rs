//! The network a component may reach, in the form the sandbox enforces.
//!
//! A component's network grants become a [`NetworkPolicy`]: for each kind of
//! socket operation, the set of addresses the grants allow. The engine asks
//! the policy about every address a component binds, connects to, or sends a
//! datagram to, and refuses the operation unless it answers yes.
//!
//! # What a grant allows
//!
//! | Grant                     | Allows                                                        |
//! |---------------------------|---------------------------------------------------------------|
//! | `network:tcp-connect`     | Outbound TCP connections to the addresses in scope.           |
//! | `network:tcp-listen`      | Binding TCP sockets — and so listening — on the addresses in scope. |
//! | `network:udp`             | Sending to and connecting UDP sockets to the addresses in scope, from an ephemeral local port; binding a scoped address. |
//!
//! Each grant allows only its own operations: connecting does not allow
//! listening, and neither allows UDP.
//!
//! # Scopes are addresses
//!
//! The sandbox sees the address a component connects to, never the name it
//! looked up, so a scope can only be enforced on IP addresses and ports. A
//! grant whose scope names a host — `api.example.com`, or a wildcard such as
//! `*.example.com` — is refused rather than enforced loosely; see
//! [`NetworkScopeError`].
//!
//! Name lookups are allowed exactly when the component may connect to any
//! host. A lookup is itself a query that leaves the sandbox, and for a
//! component scoped to particular addresses it would be a query its grants
//! do not cover — for an address it could not connect to anyway.

use std::fmt;
use std::net::{IpAddr, SocketAddr};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::capability::{Capability, NetScope, PortRange};

// ---------------------------------------------------------------------------
// SocketUse
// ---------------------------------------------------------------------------

/// A socket operation the sandbox checks before a component may perform it.
///
/// Mirrors the operations the Wasmtime WASI implementation reports, without
/// depending on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SocketUse {
    /// Binding a TCP socket to a local address, which listening requires.
    TcpBind,
    /// Connecting a TCP socket to a remote address.
    TcpConnect,
    /// Binding a UDP socket to a local address.
    UdpBind,
    /// Connecting a UDP socket to a remote address.
    UdpConnect,
    /// Sending a datagram from an unconnected UDP socket.
    UdpSend,
}

// ---------------------------------------------------------------------------
// AddressScope
// ---------------------------------------------------------------------------

/// The addresses one network grant allows: IP addresses and ports.
///
/// # Invariants
/// - Every address in `hosts` is canonical ([`IpAddr::to_canonical`]), so an
///   IPv4 address and its IPv4-mapped IPv6 form are the same host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct AddressScope {
    /// The allowed hosts, or `None` for every host.
    hosts: Option<Vec<IpAddr>>,
    /// The allowed ports. Empty means every port.
    ports: Vec<PortRange>,
}

impl AddressScope {
    /// A scope allowing every host and port.
    pub fn any() -> Self {
        Self {
            hosts: None,
            ports: Vec::new(),
        }
    }

    /// The enforceable form of a grant's [`NetScope`].
    ///
    /// # Errors
    /// Returns [`NetworkScopeError`] if the scope names a host by name or
    /// wildcard rather than by address.
    ///
    /// # COLD PATH — called once per grant when a sandbox is built.
    pub fn from_net_scope(
        capability: &Capability,
        scope: &NetScope,
    ) -> Result<Self, NetworkScopeError> {
        let hosts = if scope.hosts().is_empty() {
            None
        } else {
            Some(
                scope
                    .hosts()
                    .iter()
                    .map(|host| {
                        host.trim_start_matches('[')
                            .trim_end_matches(']')
                            .parse::<IpAddr>()
                            .map(|address| address.to_canonical())
                            .map_err(|_| NetworkScopeError {
                                capability: capability.to_string(),
                                host: host.clone(),
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )
        };
        Ok(Self {
            hosts,
            ports: scope.ports().to_vec(),
        })
    }

    /// Whether this scope allows every host (whatever it allows of ports).
    #[inline]
    pub fn allows_any_host(&self) -> bool {
        self.hosts.is_none()
    }

    /// The allowed hosts, or `None` for every host.
    pub fn hosts(&self) -> Option<&[IpAddr]> {
        self.hosts.as_deref()
    }

    /// The allowed ports. Empty means every port.
    pub fn ports(&self) -> &[PortRange] {
        &self.ports
    }

    /// Whether `address` is inside this scope.
    ///
    /// # WARM PATH — called once per socket operation a component attempts.
    pub fn permits(&self, address: SocketAddr) -> bool {
        let host = address.ip().to_canonical();
        let host_allowed = self
            .hosts
            .as_ref()
            .is_none_or(|hosts| hosts.contains(&host));
        let port_allowed =
            self.ports.is_empty() || self.ports.iter().any(|r| r.contains(address.port()));
        host_allowed && port_allowed
    }
}

// ---------------------------------------------------------------------------
// NetworkPolicy
// ---------------------------------------------------------------------------

/// What a component's network grants let it do.
///
/// The default policy, and the policy of a component with no network grant,
/// allows nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct NetworkPolicy {
    /// Scopes of the `network:tcp-connect` grants.
    tcp_connect: Vec<AddressScope>,
    /// Scopes of the `network:tcp-listen` grants.
    tcp_listen: Vec<AddressScope>,
    /// Scopes of the `network:udp` grants.
    udp: Vec<AddressScope>,
}

impl NetworkPolicy {
    /// A policy that allows no network access.
    pub fn deny_all() -> Self {
        Self::default()
    }

    /// The policy a component's capabilities describe.
    ///
    /// Capabilities that are not socket grants are ignored. Several grants of
    /// one kind allow the union of their scopes.
    ///
    /// # Errors
    /// Returns [`NetworkScopeError`] for the first socket grant whose scope
    /// names a host the sandbox cannot enforce.
    ///
    /// # COLD PATH — called once per component when its sandbox is built.
    pub fn from_capabilities<'a>(
        capabilities: impl IntoIterator<Item = &'a Capability>,
    ) -> Result<Self, NetworkScopeError> {
        let mut policy = Self::deny_all();
        for capability in capabilities {
            let (scopes, scope) = match capability {
                Capability::TcpConnect { scope } => (&mut policy.tcp_connect, scope),
                Capability::TcpListen { scope } => (&mut policy.tcp_listen, scope),
                Capability::UdpAccess { scope } => (&mut policy.udp, scope),
                _ => continue,
            };
            scopes.push(AddressScope::from_net_scope(capability, scope)?);
        }
        Ok(policy)
    }

    /// Whether the policy allows no network access at all.
    pub fn is_deny_all(&self) -> bool {
        self.tcp_connect.is_empty() && self.tcp_listen.is_empty() && self.udp.is_empty()
    }

    /// Whether the component may use TCP at all.
    pub fn allows_tcp(&self) -> bool {
        !self.tcp_connect.is_empty() || !self.tcp_listen.is_empty()
    }

    /// Whether the component may use UDP at all.
    pub fn allows_udp(&self) -> bool {
        !self.udp.is_empty()
    }

    /// Whether the component may resolve host names.
    ///
    /// True exactly when a grant lets it reach any host, by TCP connection or
    /// by datagram. A component scoped to particular addresses has no use for
    /// a lookup that its grants could not let it act on, and the lookup would
    /// itself be a query to a host outside its scope.
    pub fn allows_name_lookup(&self) -> bool {
        self.tcp_connect
            .iter()
            .chain(&self.udp)
            .any(AddressScope::allows_any_host)
    }

    /// Whether the component may perform `operation` on `address`.
    ///
    /// For a bind, `address` is the local address; otherwise it is the peer.
    /// A UDP socket may always bind the unspecified address on an ephemeral
    /// port when UDP is granted: every UDP client does so before it sends,
    /// and it names no address a scope could restrict.
    ///
    /// # WARM PATH — called once per socket operation a component attempts.
    pub fn permits(&self, address: SocketAddr, operation: SocketUse) -> bool {
        let any = |scopes: &[AddressScope]| scopes.iter().any(|scope| scope.permits(address));
        match operation {
            SocketUse::TcpConnect => any(&self.tcp_connect),
            SocketUse::TcpBind => any(&self.tcp_listen),
            SocketUse::UdpConnect | SocketUse::UdpSend => any(&self.udp),
            SocketUse::UdpBind => {
                let ephemeral = address.ip().is_unspecified() && address.port() == 0;
                self.allows_udp() && (ephemeral || any(&self.udp))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// NetworkScopeError
// ---------------------------------------------------------------------------

/// A socket grant whose scope names a host the sandbox cannot enforce.
///
/// The sandbox checks the address a component binds or connects to; it never
/// sees the name the component looked up. A scope naming `api.example.com`
/// could therefore be enforced only by guessing which addresses that name
/// meant at the moment of each connection, and a wildcard could not be
/// enforced at all. Rather than enforce such a scope loosely — which is how
/// every scoped grant used to behave — the grant is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkScopeError {
    /// The grant, in its canonical string form.
    pub capability: String,
    /// The host pattern that cannot be enforced.
    pub host: String,
}

impl fmt::Display for NetworkScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[E0532] Grant '{}' scopes network access to '{}', which the sandbox cannot \
             enforce: it checks the address a component connects to, not the name it looked \
             up. Name IP addresses instead, as in '192.0.2.10' or '[2001:db8::10]', or omit \
             the host to allow any host.",
            self.capability, self.host
        )
    }
}

impl std::error::Error for NetworkScopeError {}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(grants: &[&str]) -> NetworkPolicy {
        let capabilities: Vec<Capability> = grants
            .iter()
            .map(|g| g.parse().unwrap_or_else(|e| panic!("{g}: {e}")))
            .collect();
        NetworkPolicy::from_capabilities(&capabilities).expect("enforceable grants")
    }

    fn addr(text: &str) -> SocketAddr {
        text.parse().expect("socket address")
    }

    #[test]
    fn no_grant_allows_nothing() {
        let none = policy(&["stdio:stdout", "filesystem:read:/data"]);
        assert!(none.is_deny_all());
        assert!(!none.allows_tcp() && !none.allows_udp() && !none.allows_name_lookup());
        for operation in [
            SocketUse::TcpBind,
            SocketUse::TcpConnect,
            SocketUse::UdpBind,
            SocketUse::UdpConnect,
            SocketUse::UdpSend,
        ] {
            assert!(!none.permits(addr("0.0.0.0:0"), operation), "{operation:?}");
            assert!(
                !none.permits(addr("127.0.0.1:443"), operation),
                "{operation:?}"
            );
        }
    }

    #[test]
    fn a_connect_scope_allows_only_its_hosts_and_ports() {
        let p = policy(&["network:tcp-connect:192.0.2.10,192.0.2.11:443,8000-8099"]);
        assert!(p.permits(addr("192.0.2.10:443"), SocketUse::TcpConnect));
        assert!(p.permits(addr("192.0.2.11:8050"), SocketUse::TcpConnect));
        assert!(!p.permits(addr("192.0.2.10:80"), SocketUse::TcpConnect));
        assert!(!p.permits(addr("192.0.2.12:443"), SocketUse::TcpConnect));
        assert!(!p.permits(addr("192.0.2.10:8100"), SocketUse::TcpConnect));
    }

    #[test]
    fn connecting_does_not_allow_listening_or_udp() {
        let p = policy(&["network:tcp-connect"]);
        assert!(p.permits(addr("203.0.113.7:9999"), SocketUse::TcpConnect));
        assert!(!p.permits(addr("0.0.0.0:8080"), SocketUse::TcpBind));
        assert!(!p.permits(addr("0.0.0.0:0"), SocketUse::UdpBind));
        assert!(!p.permits(addr("203.0.113.7:53"), SocketUse::UdpSend));
        assert!(p.allows_tcp() && !p.allows_udp());
    }

    #[test]
    fn listening_binds_only_its_scope_and_does_not_allow_connecting() {
        let p = policy(&["network:tcp-listen:127.0.0.1:8080"]);
        assert!(p.permits(addr("127.0.0.1:8080"), SocketUse::TcpBind));
        // Every interface, and an OS-chosen port, are broader than the grant.
        assert!(!p.permits(addr("0.0.0.0:8080"), SocketUse::TcpBind));
        assert!(!p.permits(addr("127.0.0.1:0"), SocketUse::TcpBind));
        assert!(!p.permits(addr("127.0.0.1:8080"), SocketUse::TcpConnect));
        assert!(
            !p.allows_name_lookup(),
            "a listener has no hosts to look up"
        );
    }

    #[test]
    fn an_unscoped_listen_grant_binds_any_address() {
        let p = policy(&["network:tcp-listen"]);
        assert!(p.permits(addr("0.0.0.0:0"), SocketUse::TcpBind));
        assert!(p.permits(addr("[::]:9000"), SocketUse::TcpBind));
    }

    #[test]
    fn udp_sends_only_to_its_scope_from_an_ephemeral_port() {
        let p = policy(&["network:udp:192.0.2.53:53"]);
        assert!(p.permits(addr("192.0.2.53:53"), SocketUse::UdpSend));
        assert!(p.permits(addr("192.0.2.53:53"), SocketUse::UdpConnect));
        assert!(!p.permits(addr("192.0.2.54:53"), SocketUse::UdpSend));
        // Every UDP client binds the wildcard on an ephemeral port first.
        assert!(p.permits(addr("0.0.0.0:0"), SocketUse::UdpBind));
        assert!(p.permits(addr("[::]:0"), SocketUse::UdpBind));
        // A fixed local port, or a particular interface, is a bind the scope
        // must allow.
        assert!(!p.permits(addr("0.0.0.0:5353"), SocketUse::UdpBind));
        assert!(!p.permits(addr("127.0.0.1:0"), SocketUse::UdpBind));
        assert!(!p.permits(addr("192.0.2.53:53"), SocketUse::TcpConnect));
    }

    #[test]
    fn a_udp_scope_with_any_host_allows_binding_its_ports() {
        let p = policy(&["network:udp:*:5353"]);
        assert!(p.permits(addr("0.0.0.0:5353"), SocketUse::UdpBind));
        assert!(!p.permits(addr("0.0.0.0:5354"), SocketUse::UdpBind));
    }

    #[test]
    fn grants_of_one_kind_allow_the_union_of_their_scopes() {
        let p = policy(&[
            "network:tcp-connect:192.0.2.10:443",
            "network:tcp-connect:198.51.100.20:5432",
        ]);
        assert!(p.permits(addr("192.0.2.10:443"), SocketUse::TcpConnect));
        assert!(p.permits(addr("198.51.100.20:5432"), SocketUse::TcpConnect));
        assert!(!p.permits(addr("192.0.2.10:5432"), SocketUse::TcpConnect));
    }

    #[test]
    fn ipv6_scopes_match_ipv6_addresses() {
        let p = policy(&["network:tcp-connect:[2001:db8::10]:443"]);
        assert!(p.permits(addr("[2001:db8::10]:443"), SocketUse::TcpConnect));
        assert!(p.permits(addr("[2001:0db8:0000::0010]:443"), SocketUse::TcpConnect));
        assert!(!p.permits(addr("[2001:db8::11]:443"), SocketUse::TcpConnect));
    }

    #[test]
    fn an_ipv4_mapped_address_is_the_ipv4_host() {
        // The same host reached through an IPv6 socket must neither escape a
        // scope nor be refused by one.
        let p = policy(&["network:tcp-connect:192.0.2.10:443"]);
        assert!(p.permits(addr("[::ffff:192.0.2.10]:443"), SocketUse::TcpConnect));
        assert!(!p.permits(addr("[::ffff:192.0.2.11]:443"), SocketUse::TcpConnect));
    }

    #[test]
    fn names_resolve_only_for_a_grant_to_any_host() {
        assert!(policy(&["network:tcp-connect"]).allows_name_lookup());
        assert!(policy(&["network:tcp-connect:*:443"]).allows_name_lookup());
        assert!(policy(&["network:udp"]).allows_name_lookup());
        assert!(!policy(&["network:tcp-connect:192.0.2.10:443"]).allows_name_lookup());
        assert!(!policy(&["network:tcp-listen"]).allows_name_lookup());
    }

    #[test]
    fn a_host_name_scope_is_refused_rather_than_widened() {
        for grant in [
            "network:tcp-connect:api.example.com:443",
            "network:tcp-listen:localhost:8080",
            "network:udp:*.example.com",
            "network:tcp-connect:192.0.2.10,api.example.com",
        ] {
            let capability: Capability = grant.parse().expect("a valid capability");
            let error = NetworkPolicy::from_capabilities([&capability])
                .expect_err("a host name cannot be enforced");
            assert!(error.to_string().contains("E0532"), "{error}");
            assert!(
                grant.contains(&error.host),
                "{grant} was refused for '{}'",
                error.host
            );
        }
    }

    #[test]
    fn http_outgoing_does_not_open_sockets() {
        // `wasi:http` is not provided, so this grant gives no socket access,
        // and a host name in its scope is not a socket scope to refuse.
        let p = policy(&["network:http-outgoing:api.example.com:443"]);
        assert!(p.is_deny_all());
    }
}
