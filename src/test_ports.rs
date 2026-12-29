//! Test-only loopback port allocator.
//!
//! Binding `127.0.0.1:0` and dropping the listener frees the port, so tests running as threads
//! of one process (libtest, e.g. `cargo bench --all-features -- --test` / `make bench-check`)
//! can be handed the same number and a later bind fails with `AddrInUse`. `unique_port` draws
//! from a dedicated non-ephemeral loopback pool (`20_000..30_000`, disjoint from Linux
//! `32768..60999` and macOS `49152..65535` ephemeral ranges), seeds its starting offset from
//! the process ID, skips ports already reserved or currently busy on `127.0.0.1`, and records
//! every returned port in a process-wide registry so it is never handed out twice within that
//! process. `closed_port` holds its OS-assigned socket instead and does not use the registry.
//!
//! Scope: in-process races plus avoiding OS ephemeral `127.0.0.1:0` collisions. The registry
//! is per process, so concurrent processes or external binders on `20_000..30_000` can still
//! race a returned port after its probe listener drops (the PID seed only reduces overlap).

use std::collections::HashSet;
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
        Self {
            next_offset: u16::try_from(std::process::id() % u32::from(PORT_POOL_LEN)).unwrap_or(0),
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
    reserve_from(pool, |port| {
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
    })
}

/// Scans `pool` from `next_offset`, skipping reserved or busy ports, and records the winner.
fn reserve_from(pool: &mut PortPool, mut is_free: impl FnMut(u16) -> bool) -> u16 {
    loop {
        let port = PORT_POOL_START + pool.next_offset;
        pool.next_offset = (pool.next_offset + 1) % PORT_POOL_LEN;
        if !pool.used.contains(&port) && is_free(port) {
            pool.used.insert(port);
            return port;
        }
    }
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
        assert_eq!(reserve_from(&mut pool, |_| true), last);
        assert_eq!(pool.next_offset, 0);

        // Offset 0 (PORT_POOL_START) is already reserved, offset 1 is busy, offset 2 is free.
        let busy = PORT_POOL_START + 1;
        let expected = PORT_POOL_START + 2;
        let mut probed = Vec::new();
        let next = reserve_from(&mut pool, |port| {
            probed.push(port);
            port != busy
        });
        assert_eq!(next, expected);
        assert_eq!(probed, vec![busy, expected]);
        assert_eq!(pool.next_offset, 3);
        assert!(pool.used.contains(&expected));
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
