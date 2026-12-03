//! The RD Gateway's UDP side channel ([MS-TSGU] 3.8, "RDGUDP").
//!
//! The gateway relays RDP-UDP datagrams between us and the target host:
//! DTLS to the gateway's UDP port, a CONNECT_PKT with the cookie from the
//! channel response, then every RDP-UDP datagram travels as one DATA_PKT in
//! one DTLS record. One side channel carries one transport (reliable or
//! lossy, `fLossy`).
//!
//! [`open`] hides all that behind a loopback socket: the RDP-UDP code
//! (IronRDP's reliable transport, our lossy one) talks to [`Relay::addr`]
//! as if it were the host, and a task wraps and unwraps the datagrams. The
//! host's own certificate pin works unchanged on top.
//!
//! The gateway's DTLS certificate must be the very certificate its TCP side
//! presented (checked against the system roots there); anything else is
//! refused and the session stays on TCP.
//!
//! [MS-TSGU]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tsgu/

use crate::dtls::{self, Dtls, MAX_DATAGRAM};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info};

/// What the channel response told us (see `gateway::connect`).
#[derive(Clone)]
pub(crate) struct GatewayUdp {
    pub addr: SocketAddr,
    pub cookie: Vec<u8>,
    /// The gateway's TCP leaf certificate (DER).
    pub cert_der: Vec<u8>,
    pub target_port: u16,
}

const PKT_CONNECT_REQ: u16 = 1;
const PKT_CONNECT_RESP: u16 = 2;
const PKT_PAYLOAD: u16 = 3;
const PKT_DISCONNECT: u16 = 4;
const PKT_CONNECT_REQ_FRAGMENT: u16 = 5;

/// [MS-TSGU] 3.8.3: fragments carry at most this much of the CONNECT_PKT.
const FRAGMENT_SIZE: usize = 1000;
/// What we announce for both directions, as Windows does (4.3.1).
const MTU: u16 = 1500;
/// DTLS + UDP overhead the spec subtracts from the MTU (3.8.3).
const LAYER_2_OVERHEAD: usize = 100;
/// DTLS record limit towards the gateway: Ethernet minus IPv4 and UDP.
const DTLS_MTU: u32 = 1472;
/// CONNECT_PKT is resent this often until the answer comes.
const CONNECT_RETRY: Duration = Duration::from_secs(1);
/// The relay gives up after this long without traffic either way. RDP-UDP
/// keepalives come far more often on a live transport.
pub(crate) const IDLE: Duration = Duration::from_secs(65);

fn header(kind: u16, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + len);
    out.extend_from_slice(&kind.to_le_bytes());
    // Callers keep `len` below 64 KiB (cookie cap, datagram size).
    out.extend_from_slice(&(len as u16).to_le_bytes());
    out
}

/// CONNECT_PKT (2.2.11.3). The ISN is -1 as in Windows' own exchange (4.3.1):
/// the RDP-UDP handshake runs end to end through the relay.
fn connect_pkt(target_port: u16, cookie: &[u8], lossy: bool) -> Vec<u8> {
    let mut out = header(PKT_CONNECT_REQ, 2 + 2 + 12 + cookie.len());
    out.extend_from_slice(&target_port.to_le_bytes());
    out.extend_from_slice(&(cookie.len() as u16).to_le_bytes());
    out.extend_from_slice(&MTU.to_le_bytes());
    out.extend_from_slice(&MTU.to_le_bytes());
    out.extend_from_slice(&u32::from(lossy).to_le_bytes());
    out.extend_from_slice(&u32::MAX.to_le_bytes());
    out.extend_from_slice(cookie);
    out
}

/// Splits a CONNECT_PKT into CONNECT_PKT_FRAGMENTs (2.2.11.10, 3.8.3). The
/// first one is padded to the largest packet the path should carry, which
/// is how Windows finds out early that it does not.
fn fragments(pkt: &[u8]) -> Vec<Vec<u8>> {
    let chunks: Vec<&[u8]> = pkt.chunks(FRAGMENT_SIZE).collect();
    let count = chunks.len() as u16;
    let pad_to = usize::from(MTU) - LAYER_2_OVERHEAD;
    chunks
        .iter()
        .enumerate()
        .map(|(id, chunk)| {
            let mut out = header(PKT_CONNECT_REQ_FRAGMENT, 6 + chunk.len());
            out.extend_from_slice(&(id as u16).to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            out.extend_from_slice(chunk);
            if id == 0 && out.len() < pad_to {
                out.resize(pad_to, 0);
            }
            out
        })
        .collect()
}

fn data_pkt(data: &[u8]) -> Vec<u8> {
    let mut out = header(PKT_PAYLOAD, data.len());
    out.extend_from_slice(data);
    out
}

#[derive(Debug, PartialEq)]
enum Packet<'a> {
    /// CONNECT_PKT_RESP: the result (0 is S_OK).
    ConnectResp(u64),
    Data(&'a [u8]),
    Disconnect,
}

/// One decrypted record from the gateway; `None` for anything malformed or
/// unknown (ignored, like a lost datagram).
fn parse(record: &[u8]) -> Option<Packet<'_>> {
    let kind = u16::from_le_bytes(record.get(..2)?.try_into().ok()?);
    let len = usize::from(u16::from_le_bytes(record.get(2..4)?.try_into().ok()?));
    let body = record.get(4..4 + len)?;
    match kind {
        PKT_CONNECT_RESP => {
            // up/down MTU (2+2), snRecvISN (4), then the 8-byte result.
            let result = body.get(8..16)?;
            Some(Packet::ConnectResp(u64::from_le_bytes(
                result.try_into().ok()?,
            )))
        }
        PKT_PAYLOAD => Some(Packet::Data(body)),
        PKT_DISCONNECT => Some(Packet::Disconnect),
        _ => None,
    }
}

/// The loopback end of a side channel. Dropping it ends the relay.
pub(crate) struct Relay {
    /// Where the RDP-UDP code sends its datagrams instead of the host.
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn any_addr(like: SocketAddr) -> SocketAddr {
    match like {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    }
}

async fn send_all(dtls: &mut Dtls, socket: &UdpSocket) -> Result<(), String> {
    for datagram in dtls.take_outgoing() {
        socket
            .send(&datagram)
            .await
            .map_err(|e| format!("UDP send to the gateway: {e}"))?;
    }
    Ok(())
}

/// Opens a side channel for one transport and relays it for the socket at
/// `client` (which must already be bound: only its datagrams are taken).
pub(crate) async fn open(
    gw: &GatewayUdp,
    lossy: bool,
    client: SocketAddr,
    deadline: Instant,
) -> Result<Relay, String> {
    let socket = UdpSocket::bind(any_addr(gw.addr))
        .await
        .map_err(|e| format!("UDP bind: {e}"))?;
    socket
        .connect(gw.addr)
        .await
        .map_err(|e| format!("UDP connect to the gateway: {e}"))?;

    let mut dtls = Dtls::client(DTLS_MTU)?;
    dtls::handshake(&mut dtls, &socket, deadline, <[u8]>::to_vec, |d| {
        Some(d.to_vec())
    })
    .await?;
    if dtls.peer_der().as_deref() != Some(gw.cert_der.as_slice()) {
        return Err(
            "the gateway's UDP side presented another certificate than its TCP side".into(),
        );
    }

    let request = fragments(&connect_pkt(gw.target_port, &gw.cookie, lossy));
    let mut buf = vec![0u8; MAX_DATAGRAM];
    'attempts: loop {
        for fragment in &request {
            dtls.write(fragment)?;
        }
        send_all(&mut dtls, &socket).await?;
        let resend = Instant::now() + CONNECT_RETRY;
        loop {
            let wait = resend.min(deadline);
            let n = match tokio::time::timeout_at(wait, socket.recv(&mut buf)).await {
                Ok(n) => n.map_err(|e| format!("UDP receive from the gateway: {e}"))?,
                Err(_) if wait == deadline => {
                    return Err("the gateway did not answer the UDP connect".into());
                }
                Err(_) => continue 'attempts,
            };
            dtls.push(buf[..n].to_vec());
            let records = dtls.read()?;
            send_all(&mut dtls, &socket).await?;
            for record in &records {
                match parse(record) {
                    Some(Packet::ConnectResp(0)) => break 'attempts,
                    Some(Packet::ConnectResp(result)) => {
                        return Err(format!("the gateway refused UDP (0x{result:X})"));
                    }
                    Some(Packet::Disconnect) => {
                        return Err("the gateway closed the UDP side channel".into());
                    }
                    _ => {}
                }
            }
        }
    }

    let loopback = match client {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
    };
    let local = UdpSocket::bind(loopback)
        .await
        .map_err(|e| format!("UDP bind: {e}"))?;
    // A connected socket only takes datagrams from `client`.
    local
        .connect(client)
        .await
        .map_err(|e| format!("UDP connect to the local transport: {e}"))?;
    drain(&local);
    let addr = local.local_addr().map_err(|e| e.to_string())?;
    info!(gateway = %gw.addr, lossy, "UDP side channel through the gateway is up");
    let task = tokio::spawn(async move {
        if let Err(e) = relay(dtls, socket, local).await {
            info!(error = %e, "the gateway's UDP side channel ended");
        }
    });
    Ok(Relay { addr, task })
}

/// Drops what reached `socket` before `connect` narrowed it to one peer: the
/// kernel keeps such datagrams queued, from any local sender.
pub(crate) fn drain(socket: &UdpSocket) {
    let mut buf = [0u8; 1];
    while socket.try_recv(&mut buf).is_ok() {}
}

async fn relay(mut dtls: Dtls, gateway: UdpSocket, local: UdpSocket) -> Result<(), String> {
    let mut from_gw = vec![0u8; MAX_DATAGRAM];
    let mut from_local = vec![0u8; MAX_DATAGRAM];
    // Only the gateway's datagrams count as life: our own keepalives must
    // not hide a gateway that went away.
    let mut gw_deadline = Instant::now() + IDLE;
    loop {
        tokio::select! {
            r = tokio::time::timeout_at(gw_deadline, gateway.recv(&mut from_gw)) => {
                let n = r.map_err(|_| "idle".to_owned())?
                    .map_err(|e| format!("UDP receive from the gateway: {e}"))?;
                gw_deadline = Instant::now() + IDLE;
                dtls.push(from_gw[..n].to_vec());
                let records = dtls.read()?;
                send_all(&mut dtls, &gateway).await?;
                for record in &records {
                    match parse(record) {
                        // The local transport may be gone for a moment; UDP loses it.
                        Some(Packet::Data(data)) => drop(local.send(data).await),
                        Some(Packet::Disconnect) => return Err("the gateway disconnected".into()),
                        _ => debug!(len = record.len(), "ignoring a gateway UDP record"),
                    }
                }
            }
            r = local.recv(&mut from_local) => {
                let n = r.map_err(|e| format!("UDP receive from the local transport: {e}"))?;
                // Too big for one record: lost, as on any UDP path.
                if let Err(e) = dtls.write(&data_pkt(&from_local[..n])) {
                    debug!(error = %e, len = n, "dropping a datagram for the gateway");
                    continue;
                }
                send_all(&mut dtls, &gateway).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dtls::testing::server;

    #[test]
    fn connect_pkt_layout() {
        let pkt = connect_pkt(3389, b"cookie", true);
        assert_eq!(&pkt[..2], &PKT_CONNECT_REQ.to_le_bytes());
        assert_eq!(
            usize::from(u16::from_le_bytes([pkt[2], pkt[3]])),
            pkt.len() - 4
        );
        assert_eq!(&pkt[4..6], &3389u16.to_le_bytes());
        assert_eq!(&pkt[6..8], &6u16.to_le_bytes());
        assert_eq!(&pkt[12..16], &1u32.to_le_bytes());
        assert_eq!(&pkt[16..20], &[0xFF; 4]);
        assert_eq!(&pkt[20..], b"cookie");
    }

    /// Glues fragments back together the way a gateway would.
    fn reassemble(frags: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, f) in frags.iter().enumerate() {
            assert_eq!(&f[..2], &PKT_CONNECT_REQ_FRAGMENT.to_le_bytes());
            assert_eq!(u16::from_le_bytes([f[4], f[5]]) as usize, i);
            assert_eq!(u16::from_le_bytes([f[6], f[7]]) as usize, frags.len());
            let len = usize::from(u16::from_le_bytes([f[8], f[9]]));
            assert_eq!(usize::from(u16::from_le_bytes([f[2], f[3]])), 6 + len);
            out.extend_from_slice(&f[10..10 + len]);
        }
        out
    }

    #[test]
    fn a_short_request_is_one_padded_fragment() {
        let pkt = connect_pkt(3389, b"abc", false);
        let frags = fragments(&pkt);
        assert_eq!(frags.len(), 1);
        assert_eq!(frags[0].len(), usize::from(MTU) - LAYER_2_OVERHEAD);
        assert_eq!(reassemble(&frags), pkt);
    }

    #[test]
    fn a_long_cookie_is_split_into_1000_byte_fragments() {
        let pkt = connect_pkt(3389, &[7; 2500], false);
        let frags = fragments(&pkt);
        assert_eq!(frags.len(), 3);
        assert_eq!(reassemble(&frags), pkt);
    }

    #[test]
    fn parsing_records() {
        let mut resp = header(PKT_CONNECT_RESP, 16);
        resp.extend_from_slice(&[0; 8]);
        resp.extend_from_slice(&0x8000_4005u64.to_le_bytes());
        assert_eq!(parse(&resp), Some(Packet::ConnectResp(0x8000_4005)));
        assert_eq!(parse(&data_pkt(b"hi")), Some(Packet::Data(&b"hi"[..])));
        let mut disc = header(PKT_DISCONNECT, 8);
        disc.extend_from_slice(&[0; 8]);
        assert_eq!(parse(&disc), Some(Packet::Disconnect));
        // Truncated or lying about its length: ignored, never a panic.
        assert_eq!(parse(&resp[..10]), None);
        assert_eq!(parse(&[3, 0, 0xFF, 0xFF, 1]), None);
        assert_eq!(parse(&[3]), None);
        assert_eq!(parse(&[9, 0, 0, 0]), None);
    }

    /// A gateway on loopback: DTLS, checks the CONNECT, answers `result`,
    /// then echoes DATA payloads with a prefix.
    async fn fake_gateway(result: u64) -> (SocketAddr, Vec<u8>, JoinHandle<Vec<u8>>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let (mut srv, der) = server(DTLS_MTU);
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            let (n, peer) = socket.recv_from(&mut buf).await.unwrap();
            socket.connect(peer).await.unwrap();
            srv.push(buf[..n].to_vec());
            let deadline = Instant::now() + Duration::from_secs(10);
            dtls::handshake(&mut srv, &socket, deadline, <[u8]>::to_vec, |d| {
                Some(d.to_vec())
            })
            .await
            .unwrap();
            let mut frags = Vec::new();
            let mut connect = Vec::new();
            loop {
                let n = socket.recv(&mut buf).await.unwrap();
                srv.push(buf[..n].to_vec());
                for record in srv.read().unwrap() {
                    if record[..2] == PKT_CONNECT_REQ_FRAGMENT.to_le_bytes() {
                        frags.push(record);
                        let total = u16::from_le_bytes([frags[0][6], frags[0][7]]);
                        if frags.len() == usize::from(total) {
                            connect = reassemble(&frags);
                            let mut resp = header(PKT_CONNECT_RESP, 16);
                            resp.extend_from_slice(&[0; 8]);
                            resp.extend_from_slice(&result.to_le_bytes());
                            srv.write(&resp).unwrap();
                        }
                    } else if let Some(Packet::Data(d)) = parse(&record) {
                        srv.write(&data_pkt(&[b"echo:", d].concat())).unwrap();
                    }
                }
                for d in srv.take_outgoing() {
                    socket.send(&d).await.unwrap();
                }
                if result != 0 && !connect.is_empty() {
                    return connect;
                }
            }
        });
        (addr, der, task)
    }

    fn gw(addr: SocketAddr, cert_der: Vec<u8>) -> GatewayUdp {
        GatewayUdp {
            addr,
            cookie: vec![0xC0; 1200],
            cert_der,
            target_port: 3389,
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[tokio::test]
    async fn datagrams_go_through_the_relay() {
        let (addr, der, _gw_task) = fake_gateway(0).await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay = open(&gw(addr, der), true, client.local_addr().unwrap(), soon())
            .await
            .unwrap();
        client.connect(relay.addr).await.unwrap();
        client.send(b"syn").await.unwrap();
        let mut buf = [0u8; 64];
        let n = client.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"echo:syn");
        // A stranger on loopback cannot inject into the transport.
        let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        stranger.send_to(b"evil", relay.addr).await.unwrap();
        client.send(b"two").await.unwrap();
        let n = client.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"echo:two");
    }

    #[tokio::test]
    async fn another_certificate_is_refused() {
        let (addr, _der, _gw_task) = fake_gateway(0).await;
        let (_, other) = server(1200);
        let err = open(
            &gw(addr, other),
            false,
            "127.0.0.1:9".parse().unwrap(),
            soon(),
        )
        .await
        .err()
        .unwrap();
        assert!(err.contains("certificate"), "{err}");
    }

    #[tokio::test]
    async fn a_refused_connect_is_an_error() {
        let (addr, der, gw_task) = fake_gateway(0x8007_0005).await;
        let err = open(
            &gw(addr, der),
            false,
            "127.0.0.1:9".parse().unwrap(),
            soon(),
        )
        .await
        .err()
        .unwrap();
        assert!(err.contains("refused"), "{err}");
        let connect = gw_task.await.unwrap();
        assert_eq!(&connect[12..16], &0u32.to_le_bytes(), "fLossy off");
        assert_eq!(&connect[20..], &[0xC0; 1200][..]);
    }
}
