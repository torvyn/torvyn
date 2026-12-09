//! Network probe: performs one network operation per `lifecycle.init` call
//! and reports whether the sandbox allowed it.
//!
//! The capability tests use it to observe, from inside a real component, what
//! a grant actually permits. Each operation goes through the Rust standard
//! library's `std::net`, which on `wasm32-wasip2` is `wasi:sockets` — the
//! same path any real component's networking takes, so what is allowed here
//! is what a component written against `std::net` is allowed.
//!
//! The init config is a single command:
//!
//! | Command             | Operation                                              |
//! |---------------------|--------------------------------------------------------|
//! | `connect <addr>`    | `TcpStream::connect(addr)`                             |
//! | `listen <addr>`     | `TcpListener::bind(addr)`                              |
//! | `udp-send <addr>`   | bind `0.0.0.0:0`, then `send_to(addr)`                 |
//! | `udp-bind <addr>`   | `UdpSocket::bind(addr)`                                |
//! | `lookup <host>`     | resolve `host` through `wasi:sockets/ip-name-lookup`   |
//!
//! `init` returns `Ok` when the operation succeeds, and otherwise an
//! `unavailable` error whose message begins with the `std::io::ErrorKind` of
//! the failure, followed by a colon — `PermissionDenied: ...` when the sandbox
//! refused it — so a test can tell a refusal from an ordinary network error
//! such as a refused connection.
//!
//! `pull` produces nothing: the probe exists for its `init`.

#[allow(warnings)]
mod bindings;

use std::io;
use std::net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket};

use bindings::exports::torvyn::streaming::{lifecycle, source};
use bindings::torvyn::streaming::types::{BackpressureSignal, OutputElement, ProcessError};

struct NetProbe;

/// Run one command, returning the I/O error that stopped it, if any.
fn run(command: &str) -> io::Result<()> {
    let (operation, target) = command.trim().split_once(' ').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected '<operation> <target>', got '{command}'"),
        )
    })?;
    let target = target.trim();

    match operation {
        "connect" => TcpStream::connect(target).map(drop),
        "listen" => TcpListener::bind(target).map(drop),
        "udp-send" => {
            let socket = UdpSocket::bind("0.0.0.0:0")?;
            socket.send_to(b"torvyn-net-probe", target).map(drop)
        }
        "udp-bind" => UdpSocket::bind(target).map(drop),
        "lookup" => {
            let found = (target, 0).to_socket_addrs()?.count();
            if found == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("'{target}' resolved to no addresses"),
                ));
            }
            Ok(())
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown operation '{other}'"),
        )),
    }
}

impl lifecycle::Guest for NetProbe {
    fn init(config: String) -> Result<(), ProcessError> {
        run(&config).map_err(|e| ProcessError::Unavailable(format!("{:?}: {e}", e.kind())))
    }

    fn teardown() {}
}

impl source::Guest for NetProbe {
    fn pull() -> Result<Option<OutputElement>, ProcessError> {
        Ok(None)
    }

    fn notify_backpressure(_signal: BackpressureSignal) {}
}

bindings::export!(NetProbe with_types_in bindings);
