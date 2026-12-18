//! Test-only loopback port allocator.
//!
//! Binding `127.0.0.1:0` and dropping the listener frees the port, so tests running as threads
//! of one process (libtest, e.g. `cargo bench --all-features -- --test` / `make bench-check`)
//! can be handed the same number and a later bind fails with `AddrInUse`. Every port returned
//! by `unique_port` is recorded in a process-wide registry and never handed out twice within
//! that process. `closed_port` holds its socket instead and does not use the registry.
//!
//! Scope: in-process races only. The registry is per process, so it does not prevent
//! cross-process collisions, e.g. nextest (one process per test) or other test binaries.
//! It coordinates only callers of `unique_port`; direct port-0 binds can also collide.

use std::collections::HashSet;
use std::net::TcpListener;
use std::sync::Mutex;

static RESERVED: Mutex<Option<HashSet<u16>>> = Mutex::new(None);

/// Holds a bound, non-listening TCP port so connections cannot succeed while it is held.
pub(crate) fn closed_port() -> (socket2::Socket, u16) {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket
        .bind(
            &"127.0.0.1:0"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        )
        .unwrap();
    let port = socket.local_addr().unwrap().as_socket().unwrap().port();
    (socket, port)
}

/// Returns a loopback port no other caller in this process has been given.
pub(crate) fn unique_port() -> u16 {
    reserve(|| {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    })
}

/// Draws candidates from `next` until one is not yet reserved, then reserves it.
fn reserve(mut next: impl FnMut() -> u16) -> u16 {
    let mut guard = RESERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let set = guard.get_or_insert_with(HashSet::new);
    loop {
        let port = next();
        if set.insert(port) {
            return port;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_skips_already_reserved_ports() {
        let first = reserve(|| 1);
        assert_eq!(first, 1);
        let mut candidates = [1_u16, 1, 2].into_iter();
        // 1 is taken, so the allocator must keep drawing until it sees 2.
        assert_eq!(reserve(|| candidates.next().unwrap()), 2);
    }

    #[test]
    fn closed_port_is_reserved_and_does_not_accept_connections() {
        let (_socket, port) = closed_port();
        let address = (std::net::Ipv4Addr::LOCALHOST, port);
        assert_eq!(
            TcpListener::bind(address).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse
        );
        let error = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(address),
            std::time::Duration::from_millis(500),
        )
        .unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn unique_ports_never_repeat() {
        let ports: HashSet<u16> = (0..64).map(|_| unique_port()).collect();
        assert_eq!(ports.len(), 64);
    }
}
