//! Lossy UDP ([MS-RDPEUDP] v1 with `RDPUDP_FLAG_SYNLOSSY`, DTLS, [MS-RDPEMT]).
//!
//! The datagram layer is ours (IronRDP only does the reliable mode): SYN,
//! SYN+ACK, then every DTLS datagram travels as one Source Packet with an
//! ACK vector. Nothing is retransmitted; DTLS drops duplicates and replays,
//! and what the server sends on a lossy channel (audio, some graphics
//! updates) is allowed to go missing.
//!
//! The DTLS certificate must be the one the user trusted on TCP. Each DTLS
//! record carries exactly one RDPEMT tunnel PDU.
//!
//! shortcut: no congestion control, FEC or retransmission of our own sends
//! (the client sends little on lossy channels); add them if a server is seen
//! to throttle or drop us.
//!
//! [MS-RDPEUDP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeudp/
//! [MS-RDPEMT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemt/

use crate::dtls::{self, Dtls, MAX_DATAGRAM};
use crate::tls::certificate_fingerprint;
use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpemt::{RdpemtTunnel, TunnelConfig, TunnelEvent};
use ironrdp_rdpeudp::pdu::{
    FecHeader, SourceData, SourcePayloadHeader, SynDataPayload, V1AckOfAcksHeader,
    V1AckVectorElement, V1AckVectorHeader, V1Datagram, V1Flags, VectorElementState, MTU_MAX,
    MTU_MIN,
};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, trace};

/// What we announce as our receive window (datagrams).
const RECEIVE_WINDOW: u16 = 64;
/// Room the RDP-UDP headers need around a DTLS datagram (8 header + at most
/// 36 ACK vector + 4 AckOfAcks + 8 source header).
const HEADER_ROOM: u16 = 64;
/// How many received sequence numbers we remember for the ACK vector.
const ACK_HISTORY: usize = 256;
/// ACK vector elements per datagram (as IronRDP's reliable mode).
const ACK_ELEMENTS: usize = 32;
/// A jump this far ahead starts the ACK history over.
const MAX_JUMP: u32 = 1024;
/// MS-RDPEUDP 2.2.2.6: an AckOfAcks every 20 datagrams.
const ACK_OF_ACKS_EVERY: u32 = 20;
/// How often SYN, tunnel create request are sent again while unanswered.
const RETRY: Duration = Duration::from_secs(1);
/// MS-RDPEUDP 3.1.1.9: keepalive, and how long silence means the peer is gone.
const KEEPALIVE: Duration = Duration::from_secs(8);
const IDLE: Duration = Duration::from_secs(65);
/// Received datagrams are acknowledged at most this late.
const ACK_DELAY: Duration = Duration::from_millis(50);
/// Messages queued in each direction; a full inbound queue loses messages,
/// as the link itself may.
const QUEUE: usize = 256;

/// The RDP-UDP-L datagram layer, sans-IO.
struct Link {
    /// Our next Source Packet sequence number.
    next_seq: u32,
    /// Highest sequence number received, and which of the ones below it
    /// arrived (index 0 is `highest`, index i is `highest - i`).
    highest: u32,
    seen: VecDeque<bool>,
    /// What the peer last acknowledged of ours (for AckOfAcks).
    peer_ack: u32,
    since_ack_of_acks: u32,
    /// The negotiated datagram size.
    mtu: u16,
    /// A well-formed datagram arrived since the flag was last cleared; the
    /// peer's keepalives are bare ACKs, so payload alone is no sign of life.
    heard: bool,
}

impl Link {
    fn syn(isn: u32) -> Vec<u8> {
        let datagram = V1Datagram {
            header: FecHeader {
                sn_source_ack: u32::MAX,
                receive_window_size: RECEIVE_WINDOW,
                flags: V1Flags::SYN | V1Flags::SYNLOSSY,
            },
            ack_vector: None,
            ack_of_acks: None,
            syn_data: Some(SynDataPayload {
                initial_sequence_number: isn,
                upstream_mtu: MTU_MAX,
                downstream_mtu: MTU_MAX,
            }),
            correlation_id: None,
            syn_data_ex: None,
            data: None,
        };
        // A well-formed SYN always encodes.
        let mut bytes = encode_vec(&datagram).unwrap_or_default();
        // MS-RDPEUDP 3.1.5.1.1: the SYN is padded to the MTU it announces.
        bytes.resize(usize::from(MTU_MAX), 0);
        bytes
    }

    /// The link a SYN+ACK answering `isn` sets up, `None` for anything else.
    fn from_syn_ack(bytes: &[u8], isn: u32) -> Option<Self> {
        let datagram: V1Datagram = decode(bytes).ok()?;
        let syn = datagram.syn_data?;
        let flags = datagram.header.flags;
        if !flags.contains(V1Flags::ACK) || datagram.header.sn_source_ack != isn {
            return None;
        }
        if !flags.contains(V1Flags::SYNLOSSY) {
            debug!("the server answered the lossy SYN without SYNLOSSY");
            return None;
        }
        let mtu = syn
            .upstream_mtu
            .min(syn.downstream_mtu)
            .clamp(MTU_MIN, MTU_MAX);
        Some(Self {
            next_seq: isn.wrapping_add(1),
            highest: syn.initial_sequence_number,
            seen: VecDeque::from([true]),
            peer_ack: isn,
            since_ack_of_acks: 0,
            mtu,
            heard: false,
        })
    }

    fn dtls_mtu(&self) -> u32 {
        u32::from(self.mtu - HEADER_ROOM)
    }

    fn header(&self) -> FecHeader {
        FecHeader {
            sn_source_ack: self.highest,
            receive_window_size: RECEIVE_WINDOW,
            flags: V1Flags::empty(),
        }
    }

    /// Runs of received/missing, newest first, as MS-RDPEUDP 2.2.2.7 lists them.
    fn ack_vector(&self) -> V1AckVectorHeader {
        let max_run = usize::from(V1AckVectorElement::MAX_LENGTH) + 1;
        let mut elements: Vec<V1AckVectorElement> = Vec::new();
        let mut run: Option<(bool, usize)> = None;
        for &received in &self.seen {
            run = match run {
                Some((state, n)) if state == received && n < max_run => Some((state, n + 1)),
                Some(done) => {
                    elements.push(element(done));
                    if elements.len() == ACK_ELEMENTS {
                        return V1AckVectorHeader { elements };
                    }
                    Some((received, 1))
                }
                None => Some((received, 1)),
            };
        }
        if let Some(done) = run {
            elements.push(element(done));
        }
        V1AckVectorHeader { elements }
    }

    fn ack_of_acks(&mut self) -> Option<V1AckOfAcksHeader> {
        self.since_ack_of_acks += 1;
        (self.since_ack_of_acks >= ACK_OF_ACKS_EVERY).then(|| {
            self.since_ack_of_acks = 0;
            V1AckOfAcksHeader {
                reset_seq_num: self.peer_ack,
            }
        })
    }

    /// A standalone ACK (also the keepalive).
    fn ack(&mut self) -> Vec<u8> {
        let datagram = V1Datagram {
            header: self.header(),
            ack_vector: Some(self.ack_vector()),
            ack_of_acks: self.ack_of_acks(),
            syn_data: None,
            correlation_id: None,
            syn_data_ex: None,
            data: None,
        };
        encode_vec(&datagram).unwrap_or_default()
    }

    /// One Source Packet; `None` when it would not fit the MTU.
    fn data(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        let seq = self.next_seq;
        let datagram = V1Datagram {
            header: self.header(),
            ack_vector: Some(self.ack_vector()),
            ack_of_acks: self.ack_of_acks(),
            syn_data: None,
            correlation_id: None,
            syn_data_ex: None,
            data: Some(SourceData {
                header: SourcePayloadHeader {
                    sn_coded: seq,
                    sn_source_start: seq,
                },
                payload: payload.to_vec(),
            }),
        };
        let bytes = encode_vec(&datagram).ok()?;
        if bytes.len() > usize::from(self.mtu) {
            debug!(
                len = bytes.len(),
                mtu = self.mtu,
                "lossy datagram too large, dropped"
            );
            return None;
        }
        self.next_seq = seq.wrapping_add(1);
        Some(bytes)
    }

    /// Takes in a datagram from the peer; its payload if it carried one.
    fn receive(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        // FEC packets (which IronRDP does not decode) and garbage end here.
        let datagram: V1Datagram = decode(bytes).ok()?;
        self.heard = true;
        if datagram.syn_data.is_some() {
            return None; // a repeated SYN+ACK
        }
        if datagram.header.flags.contains(V1Flags::ACK) {
            self.peer_ack = datagram.header.sn_source_ack;
        }
        if let Some(aoa) = datagram.ack_of_acks {
            // Everything up to the reset number need not be reported again.
            let keep = self.highest.wrapping_sub(aoa.reset_seq_num) as usize;
            if keep > 0 && keep < self.seen.len() {
                self.seen.truncate(keep);
            }
        }
        let data = datagram.data?;
        self.mark(data.header.sn_source_start);
        Some(data.payload)
    }

    fn mark(&mut self, seq: u32) {
        let ahead = seq.wrapping_sub(self.highest);
        if ahead == 0 {
            // A duplicate of the newest.
        } else if ahead <= MAX_JUMP {
            for _ in 1..ahead {
                self.seen.push_front(false);
            }
            self.seen.push_front(true);
            self.highest = seq;
        } else if let Some(slot) = self.seen.get_mut(self.highest.wrapping_sub(seq) as usize) {
            *slot = true;
        } else if ahead < u32::MAX / 2 {
            // Far ahead: we lost a lot; start over from here.
            self.seen.clear();
            self.seen.push_front(true);
            self.highest = seq;
        }
        // Else: too old to be reported.
        self.seen.truncate(ACK_HISTORY);
    }
}

/// The handshake's wrap and unwrap both need the link; never held across an await.
fn lock<'a, T>(m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn element((received, count): (bool, usize)) -> V1AckVectorElement {
    V1AckVectorElement {
        state: if received {
            VectorElementState::DatagramReceived
        } else {
            VectorElementState::DatagramNotYetReceived
        },
        // The wire carries count - 1; runs are at most MAX_LENGTH + 1 long.
        length: u8::try_from(count - 1).unwrap_or(V1AckVectorElement::MAX_LENGTH),
    }
}

/// A lossy transport carrying unframed DVC PDUs, as [`ironrdp_rdpeudp_tokio::UdpTransport`].
pub(crate) struct LossyTransport {
    rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Vec<u8>>,
    task: JoinHandle<()>,
}

impl Drop for LossyTransport {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LossyTransport {
    /// The next message; `None` once the link is gone.
    pub(crate) async fn recv(&mut self) -> Option<Vec<u8>> {
        self.rx.recv().await
    }

    pub(crate) fn sender(&self) -> LossySender {
        LossySender(self.tx.clone())
    }
}

#[derive(Clone)]
pub(crate) struct LossySender(mpsc::Sender<Vec<u8>>);

impl LossySender {
    pub(crate) async fn send(&self, data: Vec<u8>) -> Result<(), String> {
        self.0
            .send(data)
            .await
            .map_err(|_| "the lossy UDP link is closed".to_owned())
    }
}

/// Sends what DTLS has queued, each datagram as one Source Packet.
async fn flush(dtls: &mut Dtls, link: &mut Link, socket: &UdpSocket) -> Result<(), String> {
    for record in dtls.take_outgoing() {
        if let Some(bytes) = link.data(&record) {
            socket
                .send(&bytes)
                .await
                .map_err(|e| format!("UDP send: {e}"))?;
        }
    }
    Ok(())
}

/// Opens lossy UDP on `socket` (connected to the host, or to a gateway
/// relay) until `deadline`. The DTLS certificate must have `fingerprint`.
pub(crate) async fn connect(
    socket: UdpSocket,
    fingerprint: &str,
    tunnel: TunnelConfig,
    deadline: Instant,
) -> Result<LossyTransport, String> {
    let mut isn = [0u8; 4];
    openssl::rand::rand_bytes(&mut isn).map_err(|e| e.to_string())?;
    let isn = u32::from_le_bytes(isn);

    // SYN until the SYN+ACK.
    let syn = Link::syn(isn);
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut link = 'syn: loop {
        socket
            .send(&syn)
            .await
            .map_err(|e| format!("UDP send: {e}"))?;
        let resend = (Instant::now() + RETRY).min(deadline);
        loop {
            match tokio::time::timeout_at(resend, socket.recv(&mut buf)).await {
                Ok(n) => {
                    let n = n.map_err(|e| format!("UDP receive: {e}"))?;
                    if let Some(link) = Link::from_syn_ack(&buf[..n], isn) {
                        break 'syn link;
                    }
                }
                Err(_) if resend == deadline => return Err("no lossy SYN+ACK".into()),
                Err(_) => continue 'syn,
            }
        }
    };
    socket
        .send(&link.ack())
        .await
        .map_err(|e| format!("UDP send: {e}"))?;

    let mut dtls = Dtls::client(link.dtls_mtu())?;
    {
        let cell = Mutex::new(&mut link);
        dtls::handshake(
            &mut dtls,
            &socket,
            deadline,
            |d| lock(&cell).data(d).unwrap_or_default(),
            |d| lock(&cell).receive(d),
        )
        .await?;
    }
    let der = dtls.peer_der().ok_or("DTLS: no server certificate")?;
    if certificate_fingerprint(&der) != fingerprint {
        return Err("the lossy UDP side presented another certificate than TCP".into());
    }

    // The tunnel's create request, sent again until answered.
    let mut tunnel = RdpemtTunnel::client(tunnel);
    let request = tunnel.poll_pdu().ok_or("RDPEMT: no create request")?;
    'create: loop {
        dtls.write(&request)?;
        flush(&mut dtls, &mut link, &socket).await?;
        let resend = (Instant::now() + RETRY).min(deadline);
        loop {
            let n = match tokio::time::timeout_at(resend, socket.recv(&mut buf)).await {
                Ok(n) => n.map_err(|e| format!("UDP receive: {e}"))?,
                Err(_) if resend == deadline => return Err("no RDPEMT create response".into()),
                Err(_) => continue 'create,
            };
            let Some(payload) = link.receive(&buf[..n]) else {
                continue;
            };
            dtls.push(payload);
            for record in dtls.read()? {
                // A stray record before the answer is not fatal; a refusal is.
                if tunnel.handle_pdu(&record).is_err() {
                    continue;
                }
                match tunnel.poll_event() {
                    Some(TunnelEvent::Established) => break 'create,
                    Some(TunnelEvent::Failed { hr_response }) => {
                        return Err(format!(
                            "the server refused the tunnel (0x{hr_response:08X})"
                        ));
                    }
                    _ => {}
                }
            }
            flush(&mut dtls, &mut link, &socket).await?;
        }
    }
    info!(mtu = link.mtu, "lossy UDP transport established");

    let (in_tx, rx) = mpsc::channel(QUEUE);
    let (tx, out_rx) = mpsc::channel(QUEUE);
    let task = tokio::spawn(async move {
        if let Err(e) = run(socket, link, dtls, tunnel, in_tx, out_rx).await {
            info!(error = %e, "lossy UDP ended");
        }
    });
    Ok(LossyTransport { rx, tx, task })
}

async fn run(
    socket: UdpSocket,
    mut link: Link,
    mut dtls: Dtls,
    mut tunnel: RdpemtTunnel,
    to_session: mpsc::Sender<Vec<u8>>,
    mut from_session: mpsc::Receiver<Vec<u8>>,
) -> Result<(), String> {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut last_heard = Instant::now();
    let mut last_sent = Instant::now();
    let mut ack_at: Option<Instant> = None;
    loop {
        let keepalive = last_sent + KEEPALIVE;
        let wake = ack_at.unwrap_or(keepalive).min(keepalive);
        tokio::select! {
            r = tokio::time::timeout_at(last_heard + IDLE, socket.recv(&mut buf)) => {
                let n = r.map_err(|_| "idle".to_owned())?.map_err(|e| format!("UDP receive: {e}"))?;
                let payload = link.receive(&buf[..n]);
                // shortcut: any well-formed RDP-UDP datagram counts as life, even one DTLS then
                // rejects; tie it to a valid DTLS record if spoofed keepalives become a concern.
                if std::mem::take(&mut link.heard) {
                    last_heard = Instant::now();
                }
                let Some(payload) = payload else { continue };
                ack_at.get_or_insert(Instant::now() + ACK_DELAY);
                dtls.push(payload);
                for record in dtls.read()? {
                    if let Err(e) = tunnel.handle_pdu(&record) {
                        trace!(error = %e, "ignoring a tunnel PDU");
                        continue;
                    }
                    while let Some(event) = tunnel.poll_event() {
                        if let TunnelEvent::Data { data, .. } = event {
                            // Full: the session is behind; this is lossy anyway.
                            let _ = to_session.try_send(data);
                        }
                    }
                }
                flush(&mut dtls, &mut link, &socket).await?;
            }
            message = from_session.recv() => {
                let Some(message) = message else { return Ok(()) };
                // Lossy: a message that does not fit a record is dropped, not fatal.
                if let Err(e) = tunnel.send_data(&message) {
                    debug!(error = %e, "dropping a lossy UDP message");
                }
                while let Some(pdu) = tunnel.poll_pdu() {
                    if let Err(e) = dtls.write(&pdu) {
                        debug!(error = %e, len = pdu.len(), "dropping a lossy UDP message");
                    }
                }
                flush(&mut dtls, &mut link, &socket).await?;
                last_sent = Instant::now();
                ack_at = None; // the data carried the ACK vector
            }
            () = tokio::time::sleep_until(wake) => {
                socket.send(&link.ack()).await.map_err(|e| format!("UDP send: {e}"))?;
                last_sent = Instant::now();
                ack_at = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dtls::testing::{server, sockets};

    const ISN: u32 = 0xFFFF_FFF0;
    const SERVER_ISN: u32 = 1000;

    fn syn_ack(lossy: bool, ack: u32) -> Vec<u8> {
        let mut flags = V1Flags::SYN | V1Flags::ACK;
        if lossy {
            flags |= V1Flags::SYNLOSSY;
        }
        encode_vec(&V1Datagram {
            header: FecHeader {
                sn_source_ack: ack,
                receive_window_size: 64,
                flags,
            },
            ack_vector: None,
            ack_of_acks: None,
            syn_data: Some(SynDataPayload {
                initial_sequence_number: SERVER_ISN,
                upstream_mtu: 1200,
                downstream_mtu: 1232,
            }),
            correlation_id: None,
            syn_data_ex: None,
            data: None,
        })
        .unwrap()
    }

    fn link() -> Link {
        Link::from_syn_ack(&syn_ack(true, ISN), ISN).unwrap()
    }

    /// The server's side of [`link`]: sends from its ISN, receives ours.
    fn server_link(isn: u32) -> Link {
        let mut link = Link::from_syn_ack(&syn_ack(true, isn), isn).unwrap();
        link.next_seq = SERVER_ISN.wrapping_add(1);
        link.highest = isn;
        link
    }

    fn runs(link: &Link) -> Vec<(bool, u8)> {
        link.ack_vector()
            .elements
            .iter()
            .map(|e| (e.state.is_received(), e.length))
            .collect()
    }

    #[test]
    fn the_syn_is_lossy_and_padded() {
        let syn = Link::syn(ISN);
        assert_eq!(syn.len(), usize::from(MTU_MAX));
        let datagram: V1Datagram = decode(&syn).unwrap();
        assert!(datagram
            .header
            .flags
            .contains(V1Flags::SYN | V1Flags::SYNLOSSY));
        assert_eq!(datagram.syn_data.unwrap().initial_sequence_number, ISN);
    }

    #[test]
    fn only_a_lossy_syn_ack_for_our_isn_is_taken() {
        assert!(Link::from_syn_ack(&syn_ack(false, ISN), ISN).is_none());
        assert!(Link::from_syn_ack(&syn_ack(true, ISN + 1), ISN).is_none());
        assert!(Link::from_syn_ack(&[0xFF; 3], ISN).is_none());
        let link = link();
        assert_eq!(link.mtu, 1200);
        assert_eq!(link.highest, SERVER_ISN);
    }

    #[test]
    fn data_round_trips_and_sequence_numbers_wrap() {
        let mut a = link();
        let mut b = server_link(ISN);
        for i in 0..20u32 {
            let bytes = a.data(&[i as u8]).unwrap();
            assert_eq!(b.receive(&bytes).unwrap(), [i as u8]);
        }
        assert_eq!(b.highest, ISN.wrapping_add(20));
        // 21 received, but the 20th packet carried an AckOfAcks for our ISN.
        assert_eq!(runs(&b), [(true, 19)]);
        assert!(a.data(&vec![0; 1300]).is_none(), "larger than the MTU");
    }

    #[test]
    fn the_ack_vector_reports_gaps_newest_first() {
        let mut l = link();
        l.mark(SERVER_ISN + 1);
        l.mark(SERVER_ISN + 4);
        l.mark(SERVER_ISN + 3);
        // 1004, 1003 received; 1002 missing; 1001, 1000 received.
        assert_eq!(runs(&l), [(true, 1), (false, 0), (true, 1)]);
        // Old and far-away numbers do not panic or grow the history.
        l.mark(SERVER_ISN.wrapping_sub(5000));
        l.mark(SERVER_ISN + 4 + MAX_JUMP + 1);
        assert_eq!(runs(&l), [(true, 0)]);
        for i in 0..2000 {
            l.mark(l.highest.wrapping_add(2 + i % 3));
        }
        assert!(l.seen.len() <= ACK_HISTORY);
        assert!(l.ack_vector().elements.len() <= ACK_ELEMENTS);
        assert!(
            l.data(&[0; 1000]).is_some(),
            "a full ACK vector still leaves room"
        );
    }

    #[test]
    fn ack_of_acks_trims_the_history_and_is_sent_every_20() {
        let mut a = link();
        let mut b = server_link(ISN);
        for _ in 0..10 {
            b.receive(&a.data(b"x").unwrap());
        }
        let mut sent = 0;
        for _ in 0..ACK_OF_ACKS_EVERY {
            let ack: V1Datagram = decode(&a.ack()).unwrap();
            sent += usize::from(ack.ack_of_acks.is_some());
        }
        assert_eq!(sent, 1);
        let mut c = link();
        c.since_ack_of_acks = ACK_OF_ACKS_EVERY - 1;
        c.peer_ack = ISN.wrapping_add(8);
        b.receive(&c.ack());
        assert_eq!(b.seen.len(), 2);
    }

    #[test]
    fn a_bare_ack_is_a_sign_of_life() {
        let mut a = link();
        let mut b = server_link(ISN);
        assert!(b.receive(&a.ack()).is_none());
        assert!(std::mem::take(&mut b.heard));
        assert!(b.receive(&[0xFF; 3]).is_none());
        assert!(!b.heard);
    }

    /// A lossy server on loopback: SYN+ACK, DTLS, RDPEMT, then echoes one
    /// message back. `refuse` makes it expect another tunnel cookie.
    async fn serve(refuse: bool) -> (UdpSocket, String, JoinHandle<Option<Vec<u8>>>, TunnelConfig) {
        let (client, peer) = sockets().await;
        let (mut srv, der) = server(1100);
        let config = TunnelConfig {
            request_id: 7,
            security_cookie: [3; 16],
        };
        let srv_config = TunnelConfig {
            request_id: 7,
            security_cookie: if refuse { [4; 16] } else { [3; 16] },
        };
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            let n = peer.recv(&mut buf).await.ok()?;
            let syn: V1Datagram = decode(&buf[..n]).ok()?;
            let isn = syn.syn_data?.initial_sequence_number;
            // Lose the first SYN: the client must send it again.
            let n = peer.recv(&mut buf).await.ok()?;
            assert_eq!(n, usize::from(MTU_MAX));
            peer.send(&syn_ack(true, isn)).await.ok()?;
            let mut link = server_link(isn);
            let cell = Mutex::new(&mut link);
            dtls::handshake(
                &mut srv,
                &peer,
                Instant::now() + Duration::from_secs(10),
                |d| lock(&cell).data(d).unwrap(),
                |d| lock(&cell).receive(d),
            )
            .await
            .ok()?;
            let mut tunnel = RdpemtTunnel::server(srv_config);
            loop {
                let n = peer.recv(&mut buf).await.ok()?;
                let Some(payload) = link.receive(&buf[..n]) else {
                    continue;
                };
                srv.push(payload);
                for record in srv.read().ok()? {
                    let _ = tunnel.handle_pdu(&record);
                    while let Some(event) = tunnel.poll_event() {
                        if let TunnelEvent::Data { data, .. } = event {
                            tunnel.send_data(&data).ok()?;
                        }
                    }
                    while let Some(pdu) = tunnel.poll_pdu() {
                        srv.write(&pdu).ok()?;
                    }
                    for d in srv.take_outgoing() {
                        peer.send(&link.data(&d).unwrap()).await.ok()?;
                    }
                    if tunnel.is_failed() {
                        return None;
                    }
                }
            }
        });
        (client, certificate_fingerprint(&der), task, config)
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[tokio::test]
    async fn connects_and_carries_messages() {
        let (socket, fingerprint, _srv, config) = serve(false).await;
        let mut transport = connect(socket, &fingerprint, config, soon()).await.unwrap();
        transport.sender().send(b"hello".to_vec()).await.unwrap();
        assert_eq!(transport.recv().await.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn another_certificate_is_refused() {
        let (socket, _, _srv, config) = serve(false).await;
        let err = connect(socket, "SHA256:other", config, soon())
            .await
            .err()
            .unwrap();
        assert!(err.contains("certificate"), "{err}");
    }

    #[tokio::test]
    async fn a_refused_tunnel_is_an_error() {
        let (socket, fingerprint, _srv, config) = serve(true).await;
        let err = connect(socket, &fingerprint, config, soon())
            .await
            .err()
            .unwrap();
        assert!(err.contains("refused"), "{err}");
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        let (socket, _peer) = sockets().await;
        let config = TunnelConfig {
            request_id: 1,
            security_cookie: [0; 16],
        };
        let deadline = Instant::now() + Duration::from_millis(200);
        let err = connect(socket, "SHA256:x", config, deadline)
            .await
            .err()
            .unwrap();
        assert!(err.contains("SYN+ACK"), "{err}");
    }
}
