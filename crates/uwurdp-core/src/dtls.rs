//! DTLS client for the UDP paths that need it: lossy UDP ([MS-RDPEMT] over
//! RDP-UDP-L) and the RD Gateway's UDP side channel ([MS-TSGU] 3.2.5.3).
//!
//! OpenSSL does the protocol; we move the datagrams ourselves (sans-IO):
//! [`Dtls::push`] hands it one received datagram, [`Dtls::take_outgoing`]
//! returns what it wants sent. That lets the same code run on a bare UDP
//! socket (gateway) or inside RDP-UDP datagrams (lossy).
//!
//! The peer is not checked against any CA: the caller compares the
//! certificate with the one already trusted on TCP ([`Dtls::peer_der`]).
//!
//! [MS-RDPEMT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemt/
//! [MS-TSGU]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tsgu/

use openssl::ssl::{ErrorCode, Ssl, SslContext, SslMethod, SslOptions, SslStream, SslVerifyMode};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::Instant;

/// Received datagrams waiting for OpenSSL. A peer flooding us faster than we
/// read loses the excess, as UDP would.
const MAX_INBOX: usize = 64;

/// How often the handshake wakes without input, so OpenSSL can retransmit a
/// lost flight (its timer starts at 1 s).
const TICK: Duration = Duration::from_millis(250);

/// Largest datagram we accept from the socket.
pub(crate) const MAX_DATAGRAM: usize = 2048;

/// The "socket" OpenSSL sees: one read is one datagram, one write is one
/// datagram.
#[derive(Default)]
struct Datagrams {
    inbox: VecDeque<Vec<u8>>,
    outbox: Vec<Vec<u8>>,
}

impl Read for Datagrams {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let datagram = self
            .inbox
            .pop_front()
            .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
        let n = datagram.len().min(buf.len());
        buf[..n].copy_from_slice(&datagram[..n]);
        Ok(n)
    }
}

impl Write for Datagrams {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.outbox.push(buf.to_vec());
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct Dtls {
    stream: SslStream<Datagrams>,
}

fn ssl_err(e: impl std::fmt::Display) -> String {
    format!("DTLS: {e}")
}

impl Dtls {
    /// A client whose records fit into `mtu` bytes.
    pub(crate) fn client(mtu: u32) -> Result<Self, String> {
        let mut ctx = SslContext::builder(SslMethod::dtls_client()).map_err(ssl_err)?;
        // The certificate is pinned by the caller after the handshake.
        ctx.set_verify(SslVerifyMode::NONE);
        // Our BIO cannot know the path MTU; we say it.
        ctx.set_options(SslOptions::NO_QUERY_MTU);
        // OpenSSL 3 allows DTLS 1.0 (Windows before 10 1803) only at level 0;
        // the cipher list below keeps the weak suites out anyway.
        ctx.set_security_level(0);
        // No static RSA key exchange (no forward secrecy), PSK or SRP.
        ctx.set_cipher_list("HIGH:!aNULL:!eNULL:!MD5:!3DES:!kRSA:!PSK:!SRP")
            .map_err(ssl_err)?;
        Self::new(ctx.build(), mtu, false)
    }

    fn new(ctx: SslContext, mtu: u32, server: bool) -> Result<Self, String> {
        let mut ssl = Ssl::new(&ctx).map_err(ssl_err)?;
        ssl.set_mtu(mtu).map_err(ssl_err)?;
        if server {
            ssl.set_accept_state();
        } else {
            ssl.set_connect_state();
        }
        let stream = SslStream::new(ssl, Datagrams::default()).map_err(ssl_err)?;
        Ok(Self { stream })
    }

    /// Hands OpenSSL one datagram from the peer.
    pub(crate) fn push(&mut self, datagram: Vec<u8>) {
        let inbox = &mut self.stream.get_mut().inbox;
        if inbox.len() < MAX_INBOX {
            inbox.push_back(datagram);
        }
    }

    /// The datagrams OpenSSL wants sent, each to go out as is.
    pub(crate) fn take_outgoing(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.stream.get_mut().outbox)
    }

    /// Advances the handshake; `true` once it is done.
    pub(crate) fn handshake(&mut self) -> Result<bool, String> {
        match self.stream.do_handshake() {
            Ok(()) => Ok(true),
            Err(e) if matches!(e.code(), ErrorCode::WANT_READ | ErrorCode::WANT_WRITE) => Ok(false),
            Err(e) => Err(ssl_err(e)),
        }
    }

    /// The peer's certificate (DER), once the handshake is done.
    pub(crate) fn peer_der(&self) -> Option<Vec<u8>> {
        self.stream.ssl().peer_certificate()?.to_der().ok()
    }

    /// Encrypts one record; the result is in [`Self::take_outgoing`].
    pub(crate) fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.stream.ssl_write(data).map(drop).map_err(ssl_err)
    }

    /// Decrypts what has been pushed, one entry per record. `Err` when the
    /// peer closed the session or broke the protocol.
    pub(crate) fn read(&mut self) -> Result<Vec<Vec<u8>>, String> {
        let mut records = Vec::new();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match self.stream.ssl_read(&mut buf) {
                Ok(n) => records.push(buf[..n].to_vec()),
                Err(e) if e.code() == ErrorCode::WANT_READ => return Ok(records),
                Err(e) if e.code() == ErrorCode::ZERO_RETURN => {
                    return Err("DTLS: the peer closed the session".to_owned());
                }
                Err(e) => return Err(ssl_err(e)),
            }
        }
    }
}

/// Runs the handshake on `socket` (connected to the peer) until it is done or
/// `deadline` passes. `wrap` turns a DTLS datagram into what goes on the
/// wire, `unwrap` the reverse (`None`: not for DTLS, ignore).
pub(crate) async fn handshake(
    dtls: &mut Dtls,
    socket: &UdpSocket,
    deadline: Instant,
    mut wrap: impl FnMut(&[u8]) -> Vec<u8>,
    mut unwrap: impl FnMut(&[u8]) -> Option<Vec<u8>>,
) -> Result<(), String> {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        let done = dtls.handshake()?;
        for datagram in dtls.take_outgoing() {
            socket
                .send(&wrap(&datagram))
                .await
                .map_err(|e| format!("UDP send: {e}"))?;
        }
        if done {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("DTLS handshake timed out".to_owned());
        }
        match tokio::time::timeout(TICK.min(deadline - now), socket.recv(&mut buf)).await {
            Ok(Ok(n)) => {
                if let Some(datagram) = unwrap(&buf[..n]) {
                    dtls.push(datagram);
                }
            }
            Ok(Err(e)) => return Err(format!("UDP receive: {e}")),
            Err(_) => {} // tick: OpenSSL retransmits when its timer is due
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A DTLS server with a fresh self-signed certificate, for loopback tests.

    use super::*;
    use openssl::asn1::Asn1Time;
    use openssl::ec::{EcGroup, EcKey};
    use openssl::hash::MessageDigest;
    use openssl::nid::Nid;
    use openssl::pkey::PKey;
    use openssl::x509::{X509NameBuilder, X509};

    /// A server and its certificate (DER).
    pub(crate) fn server(mtu: u32) -> (Dtls, Vec<u8>) {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "host.example").unwrap();
        let name = name.build();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(&name).unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        cert.sign(&key, MessageDigest::sha256()).unwrap();
        let cert = cert.build();

        let mut ctx = SslContext::builder(SslMethod::dtls_server()).unwrap();
        ctx.set_options(SslOptions::NO_QUERY_MTU);
        ctx.set_certificate(&cert).unwrap();
        ctx.set_private_key(&key).unwrap();
        (
            Dtls::new(ctx.build(), mtu, true).unwrap(),
            cert.to_der().unwrap(),
        )
    }

    /// A connected socket pair on loopback.
    pub(crate) async fn sockets() -> (UdpSocket, UdpSocket) {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        a.connect(b.local_addr().unwrap()).await.unwrap();
        b.connect(a.local_addr().unwrap()).await.unwrap();
        (a, b)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{server, sockets};
    use super::*;

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    async fn pair(drop_first: bool) -> (Dtls, Dtls, Vec<u8>) {
        let (a, b) = sockets().await;
        let (mut srv, der) = server(1200);
        let srv_task = tokio::spawn(async move {
            let mut dropped = !drop_first;
            handshake(&mut srv, &b, soon(), <[u8]>::to_vec, |d| {
                // Losing the ClientHello must cost a retransmit, not the session.
                if dropped {
                    Some(d.to_vec())
                } else {
                    dropped = true;
                    None
                }
            })
            .await
            .map(|()| srv)
        });
        let mut client = Dtls::client(1200).unwrap();
        handshake(&mut client, &a, soon(), <[u8]>::to_vec, |d| {
            Some(d.to_vec())
        })
        .await
        .unwrap();
        let srv = srv_task.await.unwrap().unwrap();
        (client, srv, der)
    }

    #[tokio::test]
    async fn handshake_shows_the_server_certificate_and_carries_records() {
        let (mut client, mut srv, der) = pair(false).await;
        assert_eq!(client.peer_der().unwrap(), der);

        client.write(b"one").unwrap();
        client.write(b"two").unwrap();
        for d in client.take_outgoing() {
            srv.push(d);
        }
        assert_eq!(srv.read().unwrap(), [b"one".to_vec(), b"two".to_vec()]);
        // Garbage is not a record; it must not panic or yield data.
        srv.push(vec![0x17, 0xFE, 0xFD, 0, 0, 0, 0, 0, 0, 0, 9, 0, 1, 0]);
        assert!(srv.read().map(|r| r.is_empty()).unwrap_or(true));
    }

    #[tokio::test]
    async fn a_lost_client_hello_is_retransmitted() {
        let (client, _srv, der) = pair(true).await;
        assert_eq!(client.peer_der().unwrap(), der);
    }

    #[tokio::test]
    async fn a_silent_peer_times_out() {
        let (a, _b) = sockets().await;
        let mut client = Dtls::client(1200).unwrap();
        let deadline = Instant::now() + Duration::from_millis(300);
        let err = handshake(&mut client, &a, deadline, <[u8]>::to_vec, |d| {
            Some(d.to_vec())
        })
        .await
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
    }
}
