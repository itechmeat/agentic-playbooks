//! A listener that keeps the first TLS record a client sends (its
//! ClientHello) and closes, so a test sees what a TLS client offers without a
//! certificate or a finished handshake.

use std::io::{ErrorKind, Read};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// `X25519MLKEM768`, the hybrid post-quantum key exchange. Of the two rustls
/// providers only aws-lc-rs implements it, so a ClientHello that offers it
/// was built by the aws-lc-rs provider.
pub const X25519MLKEM768: u16 = 0x11ec;
/// `x25519`, the classical half the client also sends a share for.
pub const X25519: u16 = 0x001d;

/// One accepted connection whose first TLS record is kept.
pub struct HelloCatcher {
    pub host: String,
    pub port: u16,
    handle: JoinHandle<Vec<u8>>,
}

impl HelloCatcher {
    /// Listens on 127.0.0.1 and accepts one connection. `before_tls` runs
    /// the plaintext opening of the protocol first (nothing for implicit
    /// TLS); then one whole TLS record is read and the connection closed.
    pub fn spawn(before_tls: impl FnOnce(&mut TcpStream) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(accepted) => break accepted,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            panic!("no client connected within 20s");
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("the listener failed: {err}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            before_tls(&mut stream);
            let mut record = vec![0u8; 5];
            stream.read_exact(&mut record).unwrap();
            let len = usize::from(u16::from_be_bytes([record[3], record[4]]));
            record.resize(5 + len, 0);
            stream.read_exact(&mut record[5..]).unwrap();
            record
        });
        Self {
            host: addr.ip().to_string(),
            port: addr.port(),
            handle,
        }
    }

    /// The first TLS record the client sent.
    pub fn record(self) -> Vec<u8> {
        self.handle.join().unwrap_or_else(|payload| {
            let message = if let Some(message) = payload.downcast_ref::<&str>() {
                (*message).to_string()
            } else if let Some(message) = payload.downcast_ref::<String>() {
                message.clone()
            } else {
                "unknown panic".to_string()
            };
            panic!("the client sent no whole TLS record: {message}")
        })
    }
}

/// The named groups of the key shares a ClientHello record offers, in the
/// client's order. Panics on anything but one whole ClientHello.
pub fn key_share_groups(record: &[u8]) -> Vec<u16> {
    let mut r = Reader(record);
    assert_eq!(r.u8(), 22, "not a TLS handshake record");
    r.take(4); // legacy record version, record length
    assert_eq!(r.u8(), 1, "not a ClientHello");
    r.take(3 + 2 + 32); // handshake length, legacy version, random
    r.vec8(); // legacy session id
    r.vec16(); // cipher suites
    r.vec8(); // compression methods
    let mut extensions = Reader(r.vec16());
    while !extensions.0.is_empty() {
        let kind = extensions.u16();
        let mut data = Reader(extensions.vec16());
        if kind != 0x0033 {
            continue;
        }
        let mut shares = Reader(data.vec16());
        let mut groups = Vec::new();
        while !shares.0.is_empty() {
            groups.push(shares.u16());
            shares.vec16(); // the key exchange
        }
        return groups;
    }
    panic!("the ClientHello carries no key_share extension");
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> &'a [u8] {
        assert!(n <= self.0.len(), "the ClientHello ends early");
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        head
    }

    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }

    fn u16(&mut self) -> u16 {
        let b = self.take(2);
        u16::from_be_bytes([b[0], b[1]])
    }

    /// A vector with a one-byte length.
    fn vec8(&mut self) -> &'a [u8] {
        let n = usize::from(self.u8());
        self.take(n)
    }

    /// A vector with a two-byte length.
    fn vec16(&mut self) -> &'a [u8] {
        let n = usize::from(self.u16());
        self.take(n)
    }
}
