//! `--publish HOST:CONTAINER`: a userspace TCP proxy on the host.
//!
//! One process, one poll(2) loop, no threads: loopbox forks it before the
//! PID namespace exists, and it serves every published port of one
//! container. A connection to HOST is accepted, a connection to the
//! container's address and port is opened, and bytes are copied both ways.
//! When one side finishes sending, the other side's write half is shut down
//! (half-close), so request/response protocols that rely on EOF still work.
//!
//! Docker's docker-proxy does the same for traffic from the host itself;
//! it adds iptables DNAT rules for traffic from outside. loopbox has no
//! iptables rules at all.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::raw::{c_int, c_ulong};
use std::time::Duration;

const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLERR: i16 = 8;
const POLLHUP: i16 = 0x10;
/// Bytes buffered per direction before reading from that side pauses.
const BUFFER: usize = 64 * 1024;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

extern "C" {
    fn poll(fds: *mut PollFd, count: c_ulong, timeout_ms: c_int) -> c_int;
}

/// One direction of a connection.
struct Pipe {
    buf: Vec<u8>,
    /// The source has sent EOF.
    eof: bool,
    /// EOF was passed on (the destination's write half is shut down).
    done: bool,
}

impl Pipe {
    fn new() -> Pipe {
        Pipe {
            buf: Vec::new(),
            eof: false,
            done: false,
        }
    }

    fn wants_read(&self) -> bool {
        !self.eof && self.buf.len() < BUFFER
    }

    fn wants_write(&self) -> bool {
        !self.buf.is_empty()
    }

    /// Reads what is available from `from`. Returns false on a hard error.
    fn fill(&mut self, from: &mut TcpStream) -> bool {
        let mut chunk = [0u8; 16 * 1024];
        let room = (BUFFER - self.buf.len()).min(chunk.len());
        match from.read(&mut chunk[..room]) {
            Ok(0) => self.eof = true,
            Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
        true
    }

    /// Writes what it can to `to`, then passes EOF on once drained.
    fn drain(&mut self, to: &mut TcpStream) -> bool {
        if !self.buf.is_empty() {
            match to.write(&self.buf) {
                Ok(n) => {
                    self.buf.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        if self.eof && self.buf.is_empty() && !self.done {
            let _ = to.shutdown(Shutdown::Write);
            self.done = true;
        }
        true
    }
}

struct Connection {
    client: TcpStream,
    backend: TcpStream,
    up: Pipe,   // client → backend
    down: Pipe, // backend → client
}

impl Connection {
    fn finished(&self) -> bool {
        self.up.done && self.down.done
    }
}

/// Serves `ports` (listener, container address) until the process is
/// killed. Never returns.
pub fn serve(ports: Vec<(TcpListener, SocketAddrV4)>) -> ! {
    for (listener, _) in &ports {
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on a listener");
    }
    let mut connections: Vec<Connection> = Vec::new();
    loop {
        let mut fds = Vec::with_capacity(ports.len() + 2 * connections.len());
        for (listener, _) in &ports {
            fds.push(PollFd {
                fd: listener.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            });
        }
        for c in &connections {
            let mut client = 0;
            let mut backend = 0;
            if c.up.wants_read() {
                client |= POLLIN;
            }
            if c.down.wants_write() {
                client |= POLLOUT;
            }
            if c.down.wants_read() {
                backend |= POLLIN;
            }
            if c.up.wants_write() {
                backend |= POLLOUT;
            }
            fds.push(PollFd {
                fd: c.client.as_raw_fd(),
                events: client,
                revents: 0,
            });
            fds.push(PollFd {
                fd: c.backend.as_raw_fd(),
                events: backend,
                revents: 0,
            });
        }
        // SAFETY: fds is a live array of the given length.
        let ready = unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, -1) };
        if ready < 0 {
            continue; // EINTR
        }
        for (i, (listener, target)) in ports.iter().enumerate() {
            if fds[i].revents & POLLIN != 0 {
                accept_all(listener, *target, &mut connections);
            }
        }
        // Old connections only (new ones were not polled).
        let polled = (fds.len() - ports.len()) / 2;
        let mut broken = vec![false; connections.len()];
        for (k, c) in connections.iter_mut().take(polled).enumerate() {
            let client = fds[ports.len() + 2 * k].revents;
            let backend = fds[ports.len() + 2 * k + 1].revents;
            let mut ok = true;
            if client & (POLLIN | POLLHUP | POLLERR) != 0 && c.up.wants_read() {
                ok &= c.up.fill(&mut c.client);
            }
            if backend & (POLLIN | POLLHUP | POLLERR) != 0 && c.down.wants_read() {
                ok &= c.down.fill(&mut c.backend);
            }
            ok &= c.up.drain(&mut c.backend);
            ok &= c.down.drain(&mut c.client);
            broken[k] = !ok;
        }
        let mut k = 0;
        connections.retain(|c| {
            let keep = !broken.get(k).copied().unwrap_or(false) && !c.finished();
            k += 1;
            keep
        });
    }
}

fn accept_all(listener: &TcpListener, target: SocketAddrV4, connections: &mut Vec<Connection>) {
    loop {
        let client = match listener.accept() {
            Ok((client, _)) => client,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return, // WouldBlock, or out of descriptors: try later
        };
        // The container is one hop away on the bridge: it answers or
        // refuses at once, so a short blocking connect is enough.
        let backend =
            match TcpStream::connect_timeout(&SocketAddr::V4(target), Duration::from_secs(2)) {
                Ok(backend) => backend,
                Err(_) => continue, // dropping `client` closes it
            };
        if client.set_nonblocking(true).is_err() || backend.set_nonblocking(true).is_err() {
            continue;
        }
        let _ = client.set_nodelay(true);
        let _ = backend.set_nodelay(true);
        connections.push(Connection {
            client,
            backend,
            up: Pipe::new(),
            down: Pipe::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The proxy forwards both ways and passes half-closes on, between two
    /// ports on 127.0.0.1 (no container, no root needed).
    #[test]
    fn copies_both_ways_and_passes_eof_on() {
        let backend = TcpListener::bind("127.0.0.1:0").unwrap();
        let backend_addr = match backend.local_addr().unwrap() {
            SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let front = TcpListener::bind("127.0.0.1:0").unwrap();
        let front_addr = front.local_addr().unwrap();
        // loopbox runs serve() in a forked process; the test harness is
        // multi-threaded, where fork is unsafe, so here it gets a thread
        // (fine: this process never unshares a PID namespace).
        std::thread::spawn(move || serve(vec![(front, backend_addr)]));
        let echo = std::thread::spawn(move || {
            let (mut s, _) = backend.accept().unwrap();
            let mut got = Vec::new();
            s.read_to_end(&mut got).unwrap(); // ends at the client's EOF
            got.reverse();
            s.write_all(&got).unwrap();
        });
        let mut client = TcpStream::connect(front_addr).unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        client.write_all(&data).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut back = Vec::new();
        client.read_to_end(&mut back).unwrap();
        echo.join().unwrap();
        let mut want = data;
        want.reverse();
        assert_eq!(back.len(), want.len());
        assert!(back == want, "the bytes came back changed");
    }
}
