//! Test-only loopback port allocator.
//!
//! Binding `127.0.0.1:0` and dropping the listener frees the port, so tests running as threads
//! of one process (libtest, e.g. `cargo bench --all-features -- --test` / `make bench-check`)
//! can be handed the same number and a later bind fails with `AddrInUse`. `unique_port` draws
//! from a dedicated non-ephemeral loopback pool (`20_000..30_000`, disjoint from Linux
//! `32768..60999` and macOS `49152..65535` ephemeral ranges), seeds its starting offset from
//! a multiplicatively mixed process ID (so consecutive `nextest` PIDs start far apart), skips
//! ports already reserved or currently returning `AddrInUse` on `127.0.0.1`, fails fast on
//! non-`AddrInUse` bind errors or pool exhaustion (scanning at most one full pass), and records
//! every returned port in a process-wide registry so it is never handed out twice within that
//! process. `closed_port` holds its OS-assigned socket instead and does not use the registry.
//!
//! Scope: in-process races plus avoiding OS ephemeral `127.0.0.1:0` collisions. The registry
//! is per process, so concurrent processes or external binders on `20_000..30_000` can still
//! race a returned port after its probe listener drops (the mixed PID seed only reduces overlap).

use std::collections::HashSet;
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::Mutex;

const PORT_POOL_START: u16 = 20_000;
const PORT_POOL_LEN: u16 = 10_000;

struct PortPool {
    next_offset: u16,
    used: HashSet<u16>,
}

impl PortPool {
    fn seeded() -> Self {
        let offset = std::process::id().wrapping_mul(0x9e37_79b1) % u32::from(PORT_POOL_LEN);
        Self {
            next_offset: u16::try_from(offset).unwrap_or(0),
            used: HashSet::new(),
        }
    }
}

static RESERVED: Mutex<Option<PortPool>> = Mutex::new(None);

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

/// Returns a loopback port from `20_000..30_000` no other caller in this process has been given.
pub(crate) fn unique_port() -> u16 {
    let mut guard = RESERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let pool = guard.get_or_insert_with(PortPool::seeded);
    reserve_from(pool, &mut |port| {
        let bound = TcpListener::bind((Ipv4Addr::LOCALHOST, port));
        probe_port_bind(bound)
    })
    .unwrap()
}

/// Classifies a loopback probe bind as free (`Ok(true)`), busy (`Ok(false)`), or fatal (`Err`).
fn probe_port_bind(result: io::Result<TcpListener>) -> io::Result<bool> {
    match result {
        Ok(_listener) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => Ok(false),
        Err(err) => Err(err),
    }
}

/// Scans at most `PORT_POOL_LEN` candidates in `pool` from `next_offset`, skipping reserved or
/// busy ports, failing fast on unexpected probe errors, and recording the winner.
fn reserve_from(
    pool: &mut PortPool, probe: &mut dyn FnMut(u16) -> io::Result<bool>,
) -> io::Result<u16> {
    for _ in 0..PORT_POOL_LEN {
        let port = PORT_POOL_START + pool.next_offset;
        pool.next_offset = (pool.next_offset + 1) % PORT_POOL_LEN;
        if !pool.used.contains(&port) && probe(port)? {
            pool.used.insert(port);
            return Ok(port);
        }
    }
    let err = io::Error::new(io::ErrorKind::AddrInUse, "test port pool exhausted");
    Err(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_from_skips_reserved_and_busy_ports_and_wraps() {
        let mut pool = PortPool {
            next_offset: PORT_POOL_LEN - 1,
            used: HashSet::from([PORT_POOL_START]),
        };
        // First port is at the top of the range and free, wrapping next_offset to 0.
        let last = PORT_POOL_START + PORT_POOL_LEN - 1;
        let first = reserve_from(&mut pool, &mut |_| Ok(true)).unwrap();
        assert_eq!(first, last);
        assert_eq!(pool.next_offset, 0);

        // Offset 0 (PORT_POOL_START) is already reserved, offset 1 is busy, offset 2 is free.
        let busy = PORT_POOL_START + 1;
        let expected = PORT_POOL_START + 2;
        let mut probed = Vec::new();
        let next = reserve_from(&mut pool, &mut |port| {
            probed.push(port);
            Ok(port != busy)
        })
        .unwrap();
        assert_eq!(next, expected);
        assert_eq!(probed, vec![busy, expected]);
        assert_eq!(pool.next_offset, 3);
        assert!(pool.used.contains(&expected));
    }

    #[test]
    fn reserve_from_errors_when_pool_is_exhausted() {
        let mut pool = PortPool {
            next_offset: 0,
            used: HashSet::from([PORT_POOL_START]),
        };
        let mut attempts = 0_u16;
        let err = reserve_from(&mut pool, &mut |_| {
            attempts += 1;
            Ok(false)
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert_eq!(attempts, PORT_POOL_LEN - 1);
        assert_eq!(pool.next_offset, 0);
    }

    #[test]
    fn reserve_from_propagates_non_addr_in_use_probe_errors() {
        let mut pool = PortPool {
            next_offset: 0,
            used: HashSet::new(),
        };
        let mut attempts = 0_u16;
        let err = reserve_from(&mut pool, &mut |_| {
            attempts += 1;
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(attempts, 1);
        assert_eq!(pool.next_offset, 1);
        assert!(pool.used.is_empty());
    }

    #[test]
    fn probe_port_bind_classifies_bind_outcomes() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(probe_port_bind(Ok(listener)).unwrap());

        let busy = io::Error::from(io::ErrorKind::AddrInUse);
        assert!(!probe_port_bind(Err(busy)).unwrap());

        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        let err = probe_port_bind(Err(denied)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn closed_port_is_reserved_and_does_not_accept_connections() {
        let (_socket, port) = closed_port();
        let address = (Ipv4Addr::LOCALHOST, port);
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
        let range = PORT_POOL_START..PORT_POOL_START + PORT_POOL_LEN;
        let ports: HashSet<u16> = (0..64).map(|_| unique_port()).collect();
        assert_eq!(ports.len(), 64);
        assert!(ports.iter().all(|port| range.contains(port)));
    }
}
