//! UDP for the session ([MS-RDPBCGR] 2.2.15 multitransport): reliable
//! (RDP-UDP-R + TLS + [MS-RDPEMT], from IronRDP) and lossy (RDP-UDP-L +
//! DTLS + MS-RDPEMT, see `lossy`), straight to the host or through the RD
//! Gateway's UDP side channel (see `gateway::udp`).
//!
//! The client offers both with Soft-Sync in its GCC data. For each Initiate
//! Multitransport Request the server sends, we open that transport to the
//! same host and port (or via the gateway) and report the outcome; the server
//! then moves the dynamic channels (graphics pipeline, display control,
//! input, audio) onto UDP with a Soft-Sync exchange. Static channels,
//! fast-path input and the control PDUs stay on TCP.
//!
//! The UDP side's TLS or DTLS must present the very certificate the user
//! trusted for the TCP connection, nothing else. `ironrdp-tls` checks the chain against
//! the system roots first and asks our pin only when that fails, so the UDP
//! TLS is given a name no CA issues for ([`PIN_ONLY_NAME`]): the chain check
//! always fails and the pin decides, as on TCP.
//!
//! Anything going wrong here is not fatal: the server is told `E_ABORT` and
//! the session stays on TCP.
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
//! [MS-RDPEMT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemt/

use crate::gateway::udp::{self as gateway_udp, GatewayUdp, Relay};
use crate::lossy::{self, LossyTransport};
use crate::tls::certificate_fingerprint;
use ironrdp_pdu::gcc::MultiTransportFlags;
use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, RequestedProtocol};
use ironrdp_rdpemt::TunnelConfig;
use ironrdp_rdpeudp_tokio::{
    connect_udp_with_socket, MultitransportBootstrap, UdpTlsConfig, UdpTransport,
    UdpTransportConfig,
};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::Instant;
use tracing::{debug, info};

/// How long the UDP handshake may take before we settle for TCP. The TCP
/// connection sequence waits meanwhile, so keep it short.
pub(crate) const UDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The TLS server name for the UDP side. `.invalid` is reserved (RFC 2606),
/// so no publicly or enterprise-trusted certificate can match it and only
/// the pinned certificate gets through. Windows does not look at SNI here.
pub(crate) const PIN_ONLY_NAME: &str = "uwurdp.invalid";

/// What the client announces when it wants UDP.
pub(crate) fn offered_flags() -> MultiTransportFlags {
    MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR
        | MultiTransportFlags::TRANSPORT_TYPE_UDP_FECL
        | MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP
}

/// How UDP reaches the host.
#[derive(Clone)]
pub(crate) enum Route {
    /// The address the TCP connection went to; RDP's UDP listens on the
    /// same port.
    Direct(SocketAddr),
    /// Through the gateway's UDP side channel.
    Gateway(GatewayUdp),
}

/// An open UDP transport of either kind.
pub(crate) enum Opened {
    Reliable(UdpTransport),
    Lossy(LossyTransport),
}

/// What was opened, and the gateway relay it runs through (dropping the
/// relay ends the transport).
pub(crate) struct Link {
    pub transport: Opened,
    pub relay: Option<Relay>,
}

/// Where and how to open UDP, known once the TCP side is trusted.
#[derive(Clone)]
pub(crate) struct Plan {
    pub route: Route,
    /// The host name, for logs (the UDP TLS itself uses [`PIN_ONLY_NAME`]).
    pub server_name: String,
    /// Fingerprint of the certificate trusted on TCP.
    pub fingerprint: String,
}

/// Whether to answer this request with a UDP attempt at all: only with
/// Soft-Sync, the way Windows moves channels onto UDP. Through a gateway only
/// lossy: channels moved onto reliable UDP can't go back to TCP, so a lost
/// relay would end the session.
pub(crate) fn wanted(request: &MultitransportRequestPdu, soft_sync: bool, route: &Route) -> bool {
    soft_sync
        && match request.requested_protocol {
            RequestedProtocol::UdpFecL => true,
            RequestedProtocol::UdpFecR => matches!(route, Route::Direct(_)),
            _ => false,
        }
}

/// Opens the UDP transport the server asked for, within [`UDP_CONNECT_TIMEOUT`].
pub(crate) async fn open(request: &MultitransportRequestPdu, plan: &Plan) -> Result<Link, String> {
    let deadline = Instant::now() + UDP_CONNECT_TIMEOUT;
    // ironrdp-tls builds its rustls config from the process-wide provider;
    // name ours so it never has to guess (tests link aws-lc too).
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let lossy = request.requested_protocol == RequestedProtocol::UdpFecL;
    let tunnel = TunnelConfig {
        request_id: request.request_id,
        security_cookie: request.security_cookie,
    };
    let opened = match (&plan.route, lossy) {
        (Route::Direct(server), false) => {
            return Ok(Link {
                transport: Opened::Reliable(open_reliable(request, plan, *server).await?),
                relay: None,
            });
        }
        (Route::Direct(server), true) => {
            let socket = bind(*server).await?;
            socket
                .connect(server)
                .await
                .map_err(|e| format!("UDP connect: {e}"))?;
            let transport = lossy::connect(socket, &plan.fingerprint, tunnel, deadline).await?;
            info!(server = %server, "lossy UDP transport established");
            return Ok(Link {
                transport: Opened::Lossy(transport),
                relay: None,
            });
        }
        (Route::Gateway(gw), lossy) => {
            // The relay stands in for the host on loopback.
            let socket = bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
            let local = socket.local_addr().map_err(|e| e.to_string())?;
            let relay = gateway_udp::open(gw, lossy, local, deadline).await?;
            socket
                .connect(relay.addr)
                .await
                .map_err(|e| format!("UDP connect: {e}"))?;
            gateway_udp::drain(&socket);
            let transport = if lossy {
                Opened::Lossy(lossy::connect(socket, &plan.fingerprint, tunnel, deadline).await?)
            } else {
                let mut config =
                    UdpTransportConfig::new(relay.addr, PIN_ONLY_NAME.to_owned(), tunnel);
                config.tls = pin(plan);
                let attempt = connect_udp_with_socket(config, socket);
                Opened::Reliable(
                    tokio::time::timeout_at(deadline, attempt)
                        .await
                        .map_err(|_| "no UDP answer through the gateway in time".to_owned())?
                        .map_err(|e| e.to_string())?,
                )
            };
            info!(lossy, "UDP transport through the gateway established");
            (transport, relay)
        }
    };
    Ok(Link {
        transport: opened.0,
        relay: Some(opened.1),
    })
}

async fn bind(like: SocketAddr) -> Result<UdpSocket, String> {
    let any: SocketAddr = match like {
        SocketAddr::V4(a) if a.ip().is_loopback() => (Ipv4Addr::LOCALHOST, 0).into(),
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    UdpSocket::bind(any)
        .await
        .map_err(|e| format!("UDP bind: {e}"))
}

/// TLS settings that let only the certificate trusted on TCP through.
fn pin(plan: &Plan) -> UdpTlsConfig {
    let pinned = plan.fingerprint.clone();
    UdpTlsConfig {
        certificate_validation: ironrdp_tls::CertificateValidation::Strict,
        certificate_validation_callback: Some(Arc::new(move |der: &[u8], _: &str, error: &str| {
            let same = certificate_fingerprint(der) == pinned;
            if !same {
                debug!(error, "the UDP side presented a different certificate");
            }
            same
        })),
        certificate_validation_endpoint: plan.server_name.clone(),
    }
}

async fn open_reliable(
    request: &MultitransportRequestPdu,
    plan: &Plan,
    server: SocketAddr,
) -> Result<UdpTransport, String> {
    let tls = pin(plan);

    let mut bootstrap = MultitransportBootstrap::new(request.clone());
    let attempt = bootstrap.connect(
        server,
        PIN_ONLY_NAME.to_owned(),
        ironrdp_rdpeudp::ConnectionConfig::default(),
        tls,
    );
    match tokio::time::timeout(UDP_CONNECT_TIMEOUT, attempt).await {
        Err(_) => Err(format!(
            "no UDP answer from {} within {} s",
            server,
            UDP_CONNECT_TIMEOUT.as_secs()
        )),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(())) => {
            info!(server = %server, "UDP transport established");
            bootstrap
                .take_transport()
                .ok_or_else(|| "the UDP transport vanished".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_pdu::rdp::headers::{BasicSecurityHeader, BasicSecurityHeaderFlags};

    fn request(protocol: RequestedProtocol) -> MultitransportRequestPdu {
        MultitransportRequestPdu {
            security_header: BasicSecurityHeader {
                flags: BasicSecurityHeaderFlags::TRANSPORT_REQ,
            },
            request_id: 1,
            requested_protocol: protocol,
            security_cookie: [0; 16],
        }
    }

    #[test]
    fn udp_is_tried_only_with_soft_sync_and_reliable_never_through_a_gateway() {
        let direct = Route::Direct(SocketAddr::from((Ipv4Addr::LOCALHOST, 3389)));
        let gateway = Route::Gateway(GatewayUdp {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 3391)),
            cookie: vec![],
            cert_der: vec![],
            target_port: 3389,
        });
        assert!(wanted(&request(RequestedProtocol::UdpFecR), true, &direct));
        assert!(wanted(&request(RequestedProtocol::UdpFecL), true, &direct));
        assert!(!wanted(
            &request(RequestedProtocol::UdpFecR),
            false,
            &direct
        ));
        assert!(!wanted(
            &request(RequestedProtocol::UdpFecL),
            false,
            &direct
        ));
        assert!(!wanted(
            &request(RequestedProtocol::UdpFecR),
            true,
            &gateway
        ));
        assert!(wanted(&request(RequestedProtocol::UdpFecL), true, &gateway));
    }

    #[test]
    fn the_offer_is_reliable_and_lossy_udp_with_soft_sync() {
        let flags = offered_flags();
        assert!(flags.contains(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
        assert!(flags.contains(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECL));
        assert!(flags.contains(MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP));
    }
}
