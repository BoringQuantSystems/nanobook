//! A port for tests that refuses every connection.

use std::net::{SocketAddr, TcpListener, TcpStream};

/// Nothing listens on this port, and no other program can take it: it is the
/// local end of an open connection. It stays so until the value is dropped.
pub(crate) struct RefusedPort {
    held: TcpStream,
    _peer: TcpListener,
}

impl RefusedPort {
    pub(crate) fn new() -> Self {
        let peer = TcpListener::bind("127.0.0.1:0").unwrap();
        let held = TcpStream::connect(peer.local_addr().unwrap()).unwrap();
        Self { held, _peer: peer }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.held.local_addr().unwrap()
    }
}
