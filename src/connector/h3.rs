use bytes::Bytes;
use log::{debug, error, info, warn};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::any::Any;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::connector::grpc::parse_address;
use crate::def::{RunConnector, RunStream, RunUdpReader, RunUdpWriter, StreamInfo, config};
use crate::stream::h3_client::{
    ClientRecvBody, ClientSendBody, H3ClientRunStream, H3UdpClientRunReader, H3UdpClientRunWriter,
};
use crate::util::grpc_transport::GrpcTransportOptions;
use crate::util::h3_frame::{
    H3_RAW_STREAM_PATH, H3_RAW_UDP_PATH, encode_tcp_handshake_frame, encode_udp_handshake_frame,
};

const DEFAULT_H3_STREAM_WINDOW: u32 = 8 * 1024 * 1024;
const DEFAULT_H3_CONN_WINDOW: u32 = 32 * 1024 * 1024;
const DEFAULT_H2_MAX_FRAME_SIZE: u32 = 64 * 1024;
const DEFAULT_MAX_CONCURRENT_STREAMS: u32 = 512;
const H3_STALL_FALLBACK_THRESHOLD: usize = 2;
const H3_DATA_STALL_COOLDOWN: Duration = Duration::from_secs(120);
const H3_HANDSHAKE_FAIL_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Debug)]
struct NoCertVerification;

impl ServerCertVerifier for NoCertVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Clone)]
enum ActiveClientConn {
    H3(h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>),
    H2(h2::client::SendRequest<Bytes>),
}

struct ConnKeepAlive {
    _conn: ActiveClientConn,
}

#[derive(Clone)]
struct PooledClientConn {
    id: u64,
    conn: ActiveClientConn,
    quinn_conn: Option<quinn::Connection>,
    h2_alive: Option<Arc<AtomicBool>>,
    keep_alive: Arc<ConnKeepAlive>,
    is_h3: bool,
}

impl PooledClientConn {
    fn new(
        id: u64,
        conn: ActiveClientConn,
        quinn_conn: Option<quinn::Connection>,
        h2_alive: Option<Arc<AtomicBool>>,
        is_h3: bool,
    ) -> Self {
        let keep_alive = Arc::new(ConnKeepAlive {
            _conn: conn.clone(),
        });
        Self {
            id,
            conn,
            quinn_conn,
            h2_alive,
            keep_alive,
            is_h3,
        }
    }

    fn is_alive(&self) -> bool {
        if let Some(ref alive) = self.h2_alive
            && !alive.load(Ordering::Acquire)
        {
            return false;
        }
        match self.quinn_conn {
            Some(ref qc) => qc.close_reason().is_none(),
            None => true,
        }
    }
}

fn spawn_h2_driver<T>(
    mut conn: h2::client::Connection<T>,
    authority: String,
    keep_alive_interval: Option<Duration>,
    keep_alive_timeout: Duration,
    label: &'static str,
) -> Arc<AtomicBool>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let alive = Arc::new(AtomicBool::new(true));
    let alive_clone = alive.clone();
    let ping_pong = conn.ping_pong();
    tokio::spawn(async move {
        let mut ping_fut = std::pin::pin!(async move {
            let (Some(mut pp), Some(interval_dur)) = (ping_pong, keep_alive_interval) else {
                std::future::pending::<()>().await;
                return Ok::<(), String>(());
            };
            let mut ticker = tokio::time::interval(interval_dur);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match tokio::time::timeout(keep_alive_timeout, pp.ping(h2::Ping::opaque())).await {
                    Ok(Ok(_pong)) => {}
                    Ok(Err(e)) => return Err(format!("ping failed: {e}")),
                    Err(_) => {
                        return Err(format!("ping timed out after {:?}", keep_alive_timeout));
                    }
                }
            }
        });

        tokio::select! {
            res = &mut conn => {
                if let Err(e) = res {
                    debug!("{label} connection to {authority} closed: {e}");
                }
            }
            res = &mut ping_fut => {
                if let Err(reason) = res {
                    warn!("{label} connection to {authority} {reason}");
                }
            }
        }
        alive_clone.store(false, Ordering::Release);
    });
    alive
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransportScheme {
    HttpsOrH3,
    H3Insecure,
    HttpCleartext,
}

struct H3PoolSlot {
    conn: Mutex<Option<PooledClientConn>>,
    connect_lock: Mutex<()>,
}

impl H3PoolSlot {
    fn new() -> Self {
        Self {
            conn: Mutex::new(None),
            connect_lock: Mutex::new(()),
        }
    }
}

pub struct H3RunConnector {
    host: String,
    port: u16,
    authority: String,
    scheme: TransportScheme,
    pw: String,
    force_h2: bool,
    fallback_h2: bool,
    allow_tunnel_ipv6: bool,
    connect_timeout: Duration,
    stream_window: u32,
    conn_window: u32,
    grpc_opts: GrpcTransportOptions,
    bootstrap_dns: Option<Vec<SocketAddr>>,
    quinn_ep_v4: Option<quinn::Endpoint>,
    quinn_ep_v6: Option<quinn::Endpoint>,
    tls_client_config_h2: Arc<rustls::ClientConfig>,
    pool: Vec<Arc<H3PoolSlot>>,
    rr_index: AtomicUsize,
    next_conn_id: AtomicU64,
    start_instant: Instant,
    consecutive_h3_stalls: Arc<AtomicUsize>,
    last_stalled_conn_id: Arc<AtomicU64>,
    h3_cooldown_until_ms: Arc<AtomicU64>,
}

impl H3RunConnector {
    pub async fn new(cfg: &config::Connector) -> io::Result<Self> {
        let endpoint_str = cfg.endpoint.as_ref().ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "h3 connector config is missing 'endpoint'",
            )
        })?;
        let pw = cfg.pw.clone().ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "h3 connector config is missing 'pw'",
            )
        })?;

        let mut force_h2 = false;
        let (scheme, normalized_url) = if let Some(rest) = endpoint_str.strip_prefix("h3://") {
            (TransportScheme::HttpsOrH3, format!("https://{rest}"))
        } else if let Some(rest) = endpoint_str.strip_prefix("h3c://") {
            (TransportScheme::H3Insecure, format!("https://{rest}"))
        } else if let Some(rest) = endpoint_str.strip_prefix("h2://") {
            force_h2 = true;
            (TransportScheme::HttpsOrH3, format!("https://{rest}"))
        } else if let Some(rest) = endpoint_str.strip_prefix("h2c://") {
            (TransportScheme::HttpCleartext, format!("http://{rest}"))
        } else if endpoint_str.starts_with("http://") {
            (TransportScheme::HttpCleartext, endpoint_str.clone())
        } else if endpoint_str.starts_with("https://") {
            (TransportScheme::HttpsOrH3, endpoint_str.clone())
        } else {
            (
                TransportScheme::HttpsOrH3,
                format!("https://{endpoint_str}"),
            )
        };

        let parsed_url = url::Url::parse(&normalized_url).map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("invalid h3 endpoint '{}': {}", endpoint_str, e),
            )
        })?;
        let host = parsed_url
            .host_str()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "endpoint missing host"))?
            .trim_matches(['[', ']'])
            .to_string();
        let port = parsed_url.port_or_known_default().unwrap_or(443);
        let authority = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };

        let bootstrap_dns = crate::util::bootstrap::servers(&cfg.options)?;
        let grpc_opts = GrpcTransportOptions::from_options(&cfg.options);

        let insecure = scheme == TransportScheme::H3Insecure
            || cfg
                .options
                .as_ref()
                .and_then(|o| o.get("insecure").or_else(|| o.get("skip_cert_verify")))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

        let fallback_h2 = cfg
            .options
            .as_ref()
            .and_then(|o| o.get("fallback_h2"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let use_bbr = cfg
            .options
            .as_ref()
            .and_then(|o| o.get("congestion_control"))
            .and_then(|v| v.as_str())
            .map(|s| !s.eq_ignore_ascii_case("cubic"))
            .unwrap_or(true);

        let default_pool_size = if force_h2 { 4 } else { 2 };
        let pool_size = cfg
            .options
            .as_ref()
            .and_then(|o| o.get("connections"))
            .and_then(|v| v.as_integer())
            .map(|n| (n as usize).clamp(1, 16))
            .unwrap_or(default_pool_size);

        let stream_window = grpc_opts
            .initial_stream_window_size
            .unwrap_or(DEFAULT_H3_STREAM_WINDOW);
        let conn_window = grpc_opts
            .initial_connection_window_size
            .unwrap_or(DEFAULT_H3_CONN_WINDOW);
        let connect_timeout = grpc_opts.connect_timeout.unwrap_or(Duration::from_secs(10));

        let ca_pem_path = cfg
            .options
            .as_ref()
            .and_then(|o| o.get("ca_cert").or_else(|| o.get("ca_path")))
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        let tls_h3 = Self::build_rustls_client_config(
            insecure,
            ca_pem_path.as_deref(),
            vec![b"h3".to_vec()],
        )?;
        let tls_h2 = Arc::new(Self::build_rustls_client_config(
            insecure,
            ca_pem_path.as_deref(),
            vec![b"h2".to_vec()],
        )?);

        let max_streams = grpc_opts
            .max_concurrent_streams
            .unwrap_or(DEFAULT_MAX_CONCURRENT_STREAMS);

        let quinn_client_config =
            if scheme != TransportScheme::HttpCleartext && !force_h2 {
                let quic_tls =
                    quinn::crypto::rustls::QuicClientConfig::try_from(tls_h3).map_err(|e| {
                        io::Error::new(ErrorKind::InvalidInput, format!("quic tls error: {e}"))
                    })?;
                let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_tls));
                let mut transport = quinn::TransportConfig::default();
                let idle_timeout = grpc_opts
                    .max_idle_timeout
                    .unwrap_or(Duration::from_secs(60));
                transport.max_idle_timeout(idle_timeout.try_into().ok());
                transport.keep_alive_interval(grpc_opts.effective_keep_alive_interval());
                transport.receive_window(quinn::VarInt::from_u32(conn_window));
                transport.stream_receive_window(quinn::VarInt::from_u32(stream_window));
                transport.send_window(u64::from(conn_window));
                transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(max_streams));
                transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(max_streams));
                if use_bbr {
                    transport.congestion_controller_factory(Arc::new(
                        quinn::congestion::BbrConfig::default(),
                    ));
                }
                client_cfg.transport_config(Arc::new(transport));
                Some(client_cfg)
            } else {
                None
            };

        let allow_tunnel_ipv6 = cfg.tunnel_ipv6_enabled();

        let (quinn_ep_v4, quinn_ep_v6) = if let Some(ref client_cfg) = quinn_client_config {
            let ep_v4 =
                quinn::Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
                    .ok()
                    .map(|mut ep| {
                        ep.set_default_client_config(client_cfg.clone());
                        ep
                    });
            let ep_v6 = if allow_tunnel_ipv6 {
                quinn::Endpoint::client(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))
                    .ok()
                    .map(|mut ep| {
                        ep.set_default_client_config(client_cfg.clone());
                        ep
                    })
            } else {
                None
            };
            (ep_v4, ep_v6)
        } else {
            (None, None)
        };

        let mut pool = Vec::with_capacity(pool_size);
        for _ in 0..pool_size {
            pool.push(Arc::new(H3PoolSlot::new()));
        }

        Ok(Self {
            host,
            port,
            authority,
            scheme,
            pw,
            force_h2,
            fallback_h2,
            allow_tunnel_ipv6,
            connect_timeout,
            stream_window,
            conn_window,
            grpc_opts,
            bootstrap_dns,
            quinn_ep_v4,
            quinn_ep_v6,
            tls_client_config_h2: tls_h2,
            pool,
            rr_index: AtomicUsize::new(0),
            next_conn_id: AtomicU64::new(1),
            start_instant: Instant::now(),
            consecutive_h3_stalls: Arc::new(AtomicUsize::new(0)),
            last_stalled_conn_id: Arc::new(AtomicU64::new(0)),
            h3_cooldown_until_ms: Arc::new(AtomicU64::new(0)),
        })
    }

    fn elapsed_ms(&self) -> u64 {
        self.start_instant.elapsed().as_millis() as u64
    }

    fn is_h3_in_cooldown(&self) -> bool {
        let until = self.h3_cooldown_until_ms.load(Ordering::Relaxed);
        until > 0 && self.elapsed_ms() < until
    }

    fn enter_h3_cooldown(&self, duration: Duration) {
        let until = self.elapsed_ms().saturating_add(duration.as_millis() as u64);
        self.h3_cooldown_until_ms.store(until, Ordering::Relaxed);
    }

    fn build_rustls_client_config(
        insecure: bool,
        ca_pem_path: Option<&str>,
        alpn: Vec<Vec<u8>>,
    ) -> io::Result<rustls::ClientConfig> {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = if insecure {
            rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e.to_string()))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoCertVerification))
                .with_no_client_auth()
        } else {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            if let Some(path) = ca_pem_path {
                let pem_bytes = std::fs::read(path)?;
                let mut reader = std::io::BufReader::new(pem_bytes.as_slice());
                for cert in rustls_pemfile::certs(&mut reader) {
                    let cert = cert.map_err(|e| {
                        io::Error::new(ErrorKind::InvalidData, format!("invalid CA cert: {e}"))
                    })?;
                    roots.add(cert).map_err(|e| {
                        io::Error::new(ErrorKind::InvalidData, format!("add CA cert error: {e}"))
                    })?;
                }
            }
            rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
                .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e.to_string()))?
                .with_root_certificates(roots)
                .with_no_client_auth()
        };
        cfg.alpn_protocols = alpn;
        Ok(cfg)
    }

    async fn resolve_target_addrs(&self) -> io::Result<Vec<SocketAddr>> {
        let mut addrs = if let Some(ref servers) = self.bootstrap_dns {
            crate::util::bootstrap::resolve(
                &self.host,
                self.port,
                servers,
                self.allow_tunnel_ipv6,
            )
            .await?
        } else if let Ok(ip) = self.host.parse::<IpAddr>() {
            if !self.allow_tunnel_ipv6
                && matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none())
            {
                return Err(io::Error::new(
                    ErrorKind::AddrNotAvailable,
                    format!(
                        "IPv6 tunnel endpoint '{}' is disabled by tunnel_ipv6=false",
                        self.host
                    ),
                ));
            }
            vec![SocketAddr::new(ip, self.port)]
        } else {
            let lookup = format!("{}:{}", self.host, self.port);
            let collected: Vec<SocketAddr> = tokio::net::lookup_host(lookup).await?.collect();
            if self.allow_tunnel_ipv6 {
                crate::util::bootstrap::interleave_addrs(collected)
            } else {
                collected
            }
        };
        if !self.allow_tunnel_ipv6 {
            addrs.retain(|a| a.is_ipv4());
        }
        if addrs.is_empty() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                format!("failed to resolve '{}'", self.host),
            ));
        }
        Ok(addrs)
    }

    async fn connect_single_quinn_h3(
        endpoint: quinn::Endpoint,
        remote_addr: SocketAddr,
        host: String,
        authority: String,
        connect_timeout: Duration,
    ) -> io::Result<(ActiveClientConn, quinn::Connection)> {
        let connecting = endpoint
            .connect(remote_addr, &host)
            .map_err(|e| io::Error::other(format!("quinn connect init error: {e}")))?;
        let quinn_conn = tokio::time::timeout(connect_timeout, connecting)
            .await
            .map_err(|_| {
                io::Error::new(
                    ErrorKind::TimedOut,
                    format!("quinn handshake to {} timed out", remote_addr),
                )
            })?
            .map_err(|e| io::Error::other(format!("quinn handshake to {} failed: {e}", remote_addr)))?;

        let h3_quinn_conn = h3_quinn::Connection::new(quinn_conn.clone());
        let mut h3_builder = h3::client::builder();
        h3_builder.send_grease(false);
        let (mut driver, send_request) = h3_builder
            .build(h3_quinn_conn)
            .await
            .map_err(|e| io::Error::other(format!("h3 client handshake error: {e}")))?;
        tokio::spawn(async move {
            let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
        });
        info!(
            "H3 (QUIC) connection established to {} ({})",
            authority, remote_addr
        );
        Ok((ActiveClientConn::H3(send_request), quinn_conn))
    }

    async fn establish_quinn_h3(
        &self,
        addrs: &[SocketAddr],
    ) -> io::Result<(ActiveClientConn, quinn::Connection)> {
        let mut candidates: Vec<(SocketAddr, quinn::Endpoint)> = Vec::with_capacity(addrs.len());
        for &remote_addr in addrs {
            let ep = if remote_addr.is_ipv4() {
                self.quinn_ep_v4.as_ref()
            } else {
                self.quinn_ep_v6.as_ref()
            };
            if let Some(ep) = ep {
                candidates.push((remote_addr, ep.clone()));
            }
        }
        if candidates.is_empty() {
            return Err(io::Error::other("no usable address/endpoint for QUIC H3"));
        }
        if candidates.len() == 1 {
            let (addr, ep) = candidates.pop().unwrap();
            return Self::connect_single_quinn_h3(
                ep,
                addr,
                self.host.clone(),
                self.authority.clone(),
                self.connect_timeout,
            )
            .await;
        }

        // Happy Eyeballs staggered race (150ms stagger) so an unreachable IPv6/IPv4 path
        // does not stall QUIC handshake for the full connect_timeout (10s).
        let mut join_set = tokio::task::JoinSet::new();
        let mut iter = candidates.into_iter();
        if let Some((addr, ep)) = iter.next() {
            let host = self.host.clone();
            let authority = self.authority.clone();
            let timeout = self.connect_timeout;
            join_set.spawn(Self::connect_single_quinn_h3(
                ep, addr, host, authority, timeout,
            ));
        }

        let mut last_err = None;
        let stagger = Duration::from_millis(150);
        loop {
            if let Some((next_addr, next_ep)) = iter.next() {
                tokio::select! {
                    biased;
                    res = join_set.join_next() => {
                        match res {
                            Some(Ok(Ok(ok))) => {
                                join_set.abort_all();
                                return Ok(ok);
                            }
                            Some(Ok(Err(e))) => last_err = Some(e),
                            Some(Err(e)) => last_err = Some(io::Error::other(e.to_string())),
                            None => {}
                        }
                        let host = self.host.clone();
                        let authority = self.authority.clone();
                        let timeout = self.connect_timeout;
                        join_set.spawn(Self::connect_single_quinn_h3(
                            next_ep, next_addr, host, authority, timeout,
                        ));
                    }
                    _ = tokio::time::sleep(stagger) => {
                        let host = self.host.clone();
                        let authority = self.authority.clone();
                        let timeout = self.connect_timeout;
                        join_set.spawn(Self::connect_single_quinn_h3(
                            next_ep, next_addr, host, authority, timeout,
                        ));
                    }
                }
            } else {
                match join_set.join_next().await {
                    Some(Ok(Ok(ok))) => {
                        join_set.abort_all();
                        return Ok(ok);
                    }
                    Some(Ok(Err(e))) => last_err = Some(e),
                    Some(Err(e)) => last_err = Some(io::Error::other(e.to_string())),
                    None => break,
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("no usable address for QUIC H3")))
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_single_h2(
        remote_addr: SocketAddr,
        host: String,
        authority: String,
        connect_timeout: Duration,
        stream_window: u32,
        conn_window: u32,
        tls_client_config_h2: Arc<rustls::ClientConfig>,
        grpc_opts: GrpcTransportOptions,
        use_tls: bool,
        is_fallback: bool,
    ) -> io::Result<(ActiveClientConn, Arc<AtomicBool>)> {
        let tcp = tokio::time::timeout(
            connect_timeout,
            tokio::net::TcpStream::connect(remote_addr),
        )
        .await
        .map_err(|_| {
            io::Error::new(
                ErrorKind::TimedOut,
                format!("TCP connect to {} timed out", remote_addr),
            )
        })??;

        let _ = tcp.set_nodelay(grpc_opts.tcp_nodelay);
        if let Some(tcp_keepalive) = grpc_opts.tcp_keepalive {
            let _ = crate::util::grpc_transport::apply_tcp_keepalive(
                &tcp,
                tcp_keepalive,
                grpc_opts.tcp_keepalive_interval,
                grpc_opts.tcp_keepalive_retries,
            );
        }
        if let Some(user_timeout) = grpc_opts.tcp_user_timeout {
            let _ = crate::util::grpc_transport::apply_tcp_user_timeout(&tcp, user_timeout);
        }

        let mut h2_builder = h2::client::Builder::new();
        h2_builder
            .initial_window_size(stream_window)
            .initial_connection_window_size(conn_window)
            .max_frame_size(DEFAULT_H2_MAX_FRAME_SIZE);
        let keep_alive_interval = grpc_opts.effective_keep_alive_interval();
        let keep_alive_timeout = grpc_opts.keep_alive_timeout;

        if use_tls {
            let connector = tokio_rustls::TlsConnector::from(tls_client_config_h2);
            let server_name = ServerName::try_from(host)
                .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid TLS server name"))?;
            let tls_stream = tokio::time::timeout(
                connect_timeout,
                connector.connect(server_name, tcp),
            )
            .await
            .map_err(|_| io::Error::new(ErrorKind::TimedOut, "TLS handshake timeout"))?
            .map_err(|e| io::Error::other(format!("TLS handshake error: {e}")))?;

            let (sender, conn) = h2_builder
                .handshake(tls_stream)
                .await
                .map_err(|e| io::Error::other(format!("h2 handshake error: {e}")))?;
            let driver_label = if is_fallback {
                "H2 fallback TLS"
            } else {
                "H2 TLS"
            };
            let alive = spawn_h2_driver(
                conn,
                authority.clone(),
                keep_alive_interval,
                keep_alive_timeout,
                driver_label,
            );
            if is_fallback {
                info!(
                    "H2 (TLS fallback) connection established to {} ({})",
                    authority, remote_addr
                );
            } else {
                info!(
                    "H2 (TLS) connection established to {} ({})",
                    authority, remote_addr
                );
            }
            Ok((ActiveClientConn::H2(sender), alive))
        } else {
            let (sender, conn) = h2_builder
                .handshake(tcp)
                .await
                .map_err(|e| io::Error::other(format!("h2c handshake error: {e}")))?;
            let alive = spawn_h2_driver(
                conn,
                authority.clone(),
                keep_alive_interval,
                keep_alive_timeout,
                "H2c",
            );
            info!("H2c connection established to {} ({})", authority, remote_addr);
            Ok((ActiveClientConn::H2(sender), alive))
        }
    }

    async fn establish_h2(
        &self,
        addrs: &[SocketAddr],
        use_tls: bool,
        is_fallback: bool,
    ) -> io::Result<(ActiveClientConn, Arc<AtomicBool>)> {
        if addrs.is_empty() {
            return Err(io::Error::other("no usable address for H2"));
        }
        if addrs.len() == 1 {
            return Self::connect_single_h2(
                addrs[0],
                self.host.clone(),
                self.authority.clone(),
                self.connect_timeout,
                self.stream_window,
                self.conn_window,
                self.tls_client_config_h2.clone(),
                self.grpc_opts.clone(),
                use_tls,
                is_fallback,
            )
            .await;
        }

        // Happy Eyeballs staggered race (150ms stagger) across TCP+TLS+H2 so a blackholed
        // IPv4/IPv6 family or endpoint does not stall for the full connect_timeout.
        let mut join_set = tokio::task::JoinSet::new();
        let mut iter = addrs.iter().copied();
        if let Some(addr) = iter.next() {
            join_set.spawn(Self::connect_single_h2(
                addr,
                self.host.clone(),
                self.authority.clone(),
                self.connect_timeout,
                self.stream_window,
                self.conn_window,
                self.tls_client_config_h2.clone(),
                self.grpc_opts.clone(),
                use_tls,
                is_fallback,
            ));
        }

        let mut last_err = None;
        let stagger = Duration::from_millis(150);
        loop {
            if let Some(next_addr) = iter.next() {
                tokio::select! {
                    biased;
                    res = join_set.join_next() => {
                        match res {
                            Some(Ok(Ok(ok))) => {
                                join_set.abort_all();
                                return Ok(ok);
                            }
                            Some(Ok(Err(e))) => last_err = Some(e),
                            Some(Err(e)) => last_err = Some(io::Error::other(e.to_string())),
                            None => {}
                        }
                        join_set.spawn(Self::connect_single_h2(
                            next_addr,
                            self.host.clone(),
                            self.authority.clone(),
                            self.connect_timeout,
                            self.stream_window,
                            self.conn_window,
                            self.tls_client_config_h2.clone(),
                            self.grpc_opts.clone(),
                            use_tls,
                            is_fallback,
                        ));
                    }
                    _ = tokio::time::sleep(stagger) => {
                        join_set.spawn(Self::connect_single_h2(
                            next_addr,
                            self.host.clone(),
                            self.authority.clone(),
                            self.connect_timeout,
                            self.stream_window,
                            self.conn_window,
                            self.tls_client_config_h2.clone(),
                            self.grpc_opts.clone(),
                            use_tls,
                            is_fallback,
                        ));
                    }
                }
            } else {
                match join_set.join_next().await {
                    Some(Ok(Ok(ok))) => {
                        join_set.abort_all();
                        return Ok(ok);
                    }
                    Some(Ok(Err(e))) => last_err = Some(e),
                    Some(Err(e)) => last_err = Some(io::Error::other(e.to_string())),
                    None => break,
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("no usable address for H2")))
    }

    async fn create_new_connection(&self) -> io::Result<PooledClientConn> {
        let mut addrs = self.resolve_target_addrs().await?;
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        if addrs.len() > 1 {
            let rot = (id.saturating_sub(1) as usize) % addrs.len();
            addrs.rotate_left(rot);
        }
        match self.scheme {
            TransportScheme::HttpCleartext => {
                let (conn, alive) = self.establish_h2(&addrs, false, false).await?;
                Ok(PooledClientConn::new(id, conn, None, Some(alive), false))
            }
            TransportScheme::HttpsOrH3 | TransportScheme::H3Insecure => {
                if self.force_h2 || (self.fallback_h2 && self.is_h3_in_cooldown()) {
                    let is_fallback = !self.force_h2;
                    let (conn, alive) = self.establish_h2(&addrs, true, is_fallback).await?;
                    return Ok(PooledClientConn::new(
                        id,
                        conn,
                        None,
                        Some(alive),
                        false,
                    ));
                }
                match self.establish_quinn_h3(&addrs).await {
                    Ok((conn, quinn_conn)) => Ok(PooledClientConn::new(
                        id,
                        conn,
                        Some(quinn_conn),
                        None,
                        true,
                    )),
                    Err(h3_err) => {
                        if self.fallback_h2 {
                            warn!(
                                "QUIC H3 connection to {} failed ({}), falling back to HTTP/2 over TLS",
                                self.authority, h3_err
                            );
                            let (conn, alive) = self.establish_h2(&addrs, true, true).await?;
                            self.enter_h3_cooldown(H3_HANDSHAKE_FAIL_COOLDOWN);
                            Ok(PooledClientConn::new(
                                id,
                                conn,
                                None,
                                Some(alive),
                                false,
                            ))
                        } else {
                            Err(h3_err)
                        }
                    }
                }
            }
        }
    }

    fn build_post_request(&self, path: &str) -> io::Result<http::Request<()>> {
        let scheme_str = if self.scheme == TransportScheme::HttpCleartext {
            "http"
        } else {
            "https"
        };
        let uri = format!("{scheme_str}://{}{path}", self.authority);
        http::Request::builder()
            .method(http::Method::POST)
            .uri(uri)
            .header(http::header::CONTENT_TYPE, "application/grpc")
            .header(http::header::TE, "trailers")
            .body(())
            .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e.to_string()))
    }

    async fn try_open_on_conn(
        &self,
        slot: &Arc<H3PoolSlot>,
        pooled: &mut PooledClientConn,
        path: &str,
    ) -> io::Result<(ClientRecvBody, ClientSendBody)> {
        if !pooled.is_alive() {
            return Err(io::Error::new(
                ErrorKind::ConnectionReset,
                "pooled connection already closed",
            ));
        }

        let req = self.build_post_request(path)?;
        let slot_ref = slot.clone();
        let conn_id = pooled.id;
        let is_h3 = pooled.is_h3;
        let force_h2 = self.force_h2;
        let fallback_h2 = self.fallback_h2;
        let authority = self.authority.clone();
        let start_instant = self.start_instant;
        let h3_stalls = self.consecutive_h3_stalls.clone();
        let last_stalled_conn_id = self.last_stalled_conn_id.clone();
        let h3_cooldown_until_ms = self.h3_cooldown_until_ms.clone();

        let on_headers: Arc<dyn Fn() + Send + Sync> = if is_h3 {
            let h3_stalls = h3_stalls.clone();
            Arc::new(move || {
                h3_stalls.store(0, Ordering::Relaxed);
            })
        } else {
            Arc::new(|| {})
        };

        let on_unresponsive: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            // Only evict the connection from the pool slot so new streams open a fresh
            // connection; in-flight healthy streams keep their own ConnKeepAlive guard and
            // are not terminated by a sibling stream's stall/timeout.
            if let Ok(mut guard) = slot_ref.conn.try_lock() {
                if guard.as_ref().map(|c| c.id) == Some(conn_id) {
                    *guard = None;
                }
            } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let slot_async = slot_ref.clone();
                handle.spawn(async move {
                    let mut guard = slot_async.conn.lock().await;
                    if guard.as_ref().map(|c| c.id) == Some(conn_id) {
                        *guard = None;
                    }
                });
            }

            if is_h3
                && !force_h2
                && fallback_h2
                && last_stalled_conn_id.swap(conn_id, Ordering::AcqRel) != conn_id
            {
                let stalls = h3_stalls.fetch_add(1, Ordering::Relaxed) + 1;
                if stalls >= H3_STALL_FALLBACK_THRESHOLD {
                    let until = (start_instant.elapsed().as_millis() as u64)
                        .saturating_add(H3_DATA_STALL_COOLDOWN.as_millis() as u64);
                    h3_cooldown_until_ms.store(until, Ordering::Relaxed);
                    h3_stalls.store(0, Ordering::Relaxed);
                    warn!(
                        "H3 QUIC {} stalled {} consecutive times after handshake; switching to HTTP/2 over TLS fallback for {}s",
                        authority,
                        stalls,
                        H3_DATA_STALL_COOLDOWN.as_secs()
                    );
                }
            }
        });

        let conn_guard: Arc<dyn Any + Send + Sync> = pooled.keep_alive.clone();

        match &mut pooled.conn {
            ActiveClientConn::H3(sender) => {
                let stream = sender.send_request(req).await.map_err(|e| {
                    io::Error::new(
                        ErrorKind::ConnectionReset,
                        format!("h3 send_request failed: {e}"),
                    )
                })?;
                let (send, recv) = stream.split();
                Ok((
                    ClientRecvBody::H3 {
                        stream: Some(recv),
                        headers_received: false,
                        eof_reached: false,
                        on_headers: Some(on_headers),
                        on_unresponsive: Some(on_unresponsive),
                        _conn_guard: Some(conn_guard.clone()),
                    },
                    ClientSendBody::new_h3(send, Some(conn_guard)),
                ))
            }
            ActiveClientConn::H2(sender) => {
                std::future::poll_fn(|cx| sender.poll_ready(cx))
                    .await
                    .map_err(|e| {
                        io::Error::new(
                            ErrorKind::ConnectionReset,
                            format!("h2 poll_ready failed: {e}"),
                        )
                    })?;
                let (resp_fut, send_stream) = sender.send_request(req, false).map_err(|e| {
                    io::Error::new(
                        ErrorKind::ConnectionReset,
                        format!("h2 send_request failed: {e}"),
                    )
                })?;
                Ok((
                    ClientRecvBody::H2 {
                        response_fut: Some(resp_fut),
                        body: None,
                        on_headers: Some(on_headers),
                        on_unresponsive: Some(on_unresponsive),
                        _conn_guard: Some(conn_guard.clone()),
                    },
                    ClientSendBody::new_h2(send_stream, Some(conn_guard)),
                ))
            }
        }
    }

    async fn clear_slot_if_same(&self, slot: &Arc<H3PoolSlot>, conn_id: u64) {
        let mut guard = slot.conn.lock().await;
        if guard.as_ref().map(|c| c.id) == Some(conn_id) {
            *guard = None;
        }
    }

    async fn open_bidi_stream(&self, path: &str) -> io::Result<(ClientRecvBody, ClientSendBody)> {
        let start = self.rr_index.fetch_add(1, Ordering::Relaxed) % self.pool.len();
        let slot = &self.pool[start];

        // 1. Fast path on assigned round-robin shard (`conn` lock never held across network I/O)
        let existing = {
            let mut guard = slot.conn.lock().await;
            if let Some(ref conn) = *guard {
                if conn.is_alive() {
                    Some(conn.clone())
                } else {
                    *guard = None;
                    None
                }
            } else {
                None
            }
        };
        if let Some(mut conn) = existing {
            let conn_id = conn.id;
            if let Ok(pair) = self.try_open_on_conn(slot, &mut conn, path).await {
                return Ok(pair);
            }
            self.clear_slot_if_same(slot, conn_id).await;
        }

        // 2. Per-shard connection setup (`connect_lock` serializes ONLY on this shard,
        //    so concurrent startup bursts populate all pool shards evenly rather than piling onto shard 0)
        let _connect_guard = slot.connect_lock.lock().await;
        let existing_after_lock = {
            let mut guard = slot.conn.lock().await;
            if let Some(ref conn) = *guard {
                if conn.is_alive() {
                    Some(conn.clone())
                } else {
                    *guard = None;
                    None
                }
            } else {
                None
            }
        };
        if let Some(mut conn) = existing_after_lock {
            let conn_id = conn.id;
            if let Ok(pair) = self.try_open_on_conn(slot, &mut conn, path).await {
                return Ok(pair);
            }
            self.clear_slot_if_same(slot, conn_id).await;
        }

        let mut fresh_conn = self.create_new_connection().await?;
        let pair = self.try_open_on_conn(slot, &mut fresh_conn, path).await?;
        *slot.conn.lock().await = Some(fresh_conn);
        Ok(pair)
    }
}

#[async_trait::async_trait]
impl RunConnector for H3RunConnector {
    async fn connect(&self, addr: String) -> io::Result<Box<dyn RunStream>> {
        let (dst_host, dst_port) = parse_address(&addr)?;
        let (recv, mut send) = self.open_bidi_stream(H3_RAW_STREAM_PATH).await?;

        // Send 0-RTT TCP handshake frame immediately without waiting for server 200 OK headers
        let hs_frame = encode_tcp_handshake_frame(&self.pw, &dst_host, dst_port, &[])?;
        send.send_raw_bytes(hs_frame).await.map_err(|e| {
            error!("h3 connector failed to send TCP handshake frame: {e}");
            e
        })?;

        let info = StreamInfo {
            protocol_name: "h3".to_string(),
            dst_addr: Some(dst_host),
            dst_port: Some(dst_port),
            udp: Some(false),
            ..Default::default()
        };
        Ok(Box::new(H3ClientRunStream::new(recv, send, info)))
    }

    async fn udp_tunnel(
        &self,
        src_addr: String,
    ) -> io::Result<Option<(Box<dyn RunUdpReader>, Box<dyn RunUdpWriter>)>> {
        let (src_host, src_port) = parse_address(&src_addr)?;
        let (recv, mut send) = self.open_bidi_stream(H3_RAW_UDP_PATH).await?;

        let hs_frame = encode_udp_handshake_frame(&self.pw, &src_host, src_port)?;
        send.send_raw_bytes(hs_frame).await.map_err(|e| {
            error!("h3 connector failed to send UDP handshake frame: {e}");
            e
        })?;

        Ok(Some((
            Box::new(H3UdpClientRunReader::new(recv, src_host, src_port)),
            Box::new(H3UdpClientRunWriter::new(send)),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::def::{RunAccStream, RunListener};
    use crate::listener::h3::H3Listener;
    use crate::object::config::ObjectConfig;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::time::Duration;

    fn free_port() -> u16 {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    }

    async fn spawn_test_h3_listener(port: u16) -> Arc<Box<dyn crate::def::RunAcceptor>> {
        let listener_cfg = config::Listener {
            name: "test-h3".to_string(),
            proto: "h3".to_string(),
            endpoint: format!("127.0.0.1:{port}"),
            router: "default".to_string(),
            user: None,
            pw: Some("secret123".to_string()),
            options: None,
        };
        let obj_cfg = ObjectConfig {
            server_id: "test".to_string(),
            listener: listener_cfg,
            connector: HashMap::new(),
        };
        let h3_listener = H3Listener::new(obj_cfg);
        let acceptor = Arc::new(h3_listener.listen(&format!("127.0.0.1:{port}")).await.unwrap());
        let acc_clone = acceptor.clone();
        tokio::spawn(async move {
            while let Ok((acc_stream, _)) = acc_clone.accept().await {
                let acc_inner = acc_clone.clone();
                tokio::spawn(async move {
                    if let RunAccStream::TCPStream(mut s) = acc_stream {
                        if let Ok((addr, init)) = acc_inner.handshake(s.as_mut()).await {
                            let mut buf = [0u8; 1024];
                            let n = if let Some(init_bytes) = init {
                                buf[..init_bytes.len()].copy_from_slice(&init_bytes);
                                init_bytes.len()
                            } else {
                                s.read(&mut buf).await.unwrap_or(0)
                            };
                            if n > 0 {
                                let reply = format!(
                                    "ok:{}:{}:{}",
                                    addr.addr,
                                    addr.port,
                                    String::from_utf8_lossy(&buf[..n])
                                );
                                let _ = s.write(reply.as_bytes()).await;
                            }
                            while let Ok(m) = s.read(&mut buf).await {
                                if m == 0 {
                                    break;
                                }
                                let _ = s.write(&buf[..m]).await;
                            }
                        }
                    }
                });
            }
        });
        acceptor
    }

    #[tokio::test]
    async fn test_client_abort_before_headers_preserves_pooled_quic_and_h2() {
        let port = free_port();
        let _acc = spawn_test_h3_listener(port).await;

        for endpoint in [format!("h3c://127.0.0.1:{port}"), format!("h2c://127.0.0.1:{port}")] {
            let mut opts = HashMap::new();
            opts.insert("connections".to_string(), toml::Value::Integer(1));
            let conn_cfg = config::Connector {
                name: "out".to_string(),
                proto: "h3".to_string(),
                endpoint: Some(endpoint.clone()),
                user: None,
                pw: Some("secret123".to_string()),
                dns: None,
                ipv6: None,
                tunnel_ipv6: None,
                options: Some(opts),
            };
            let connector = H3RunConnector::new(&conn_cfg).await.unwrap();

            // Establish connection with sibling stream A (not yet closed)
            let mut stream_a = connector.connect("1.1.1.1:443".to_string()).await.unwrap();
            let first_conn_id = connector.pool[0].conn.lock().await.as_ref().unwrap().id;
            assert_eq!(first_conn_id, 1);

            // Stream B starts reading (waiting for response headers) and gets aborted immediately
            let mut stream_b = connector.connect("2.2.2.2:443".to_string()).await.unwrap();
            let mut tmp = [0u8; 64];
            let _ = tokio::time::timeout(Duration::from_millis(1), stream_b.read(&mut tmp)).await;
            drop(stream_b);

            // Pooled connection ID must NOT have been evicted or incremented!
            let pooled_id_after_abort = connector.pool[0].conn.lock().await.as_ref().map(|c| c.id);
            assert_eq!(
                pooled_id_after_abort,
                Some(first_conn_id),
                "aborting stream_b before headers evicted pool for {endpoint}"
            );
            assert_eq!(connector.next_conn_id.load(Ordering::Relaxed), 2);

            // Sibling stream A must complete cleanly on the same connection
            stream_a.write(b"hello").await.unwrap();
            let mut rbuf = [0u8; 256];
            let n = stream_a.read(&mut rbuf).await.unwrap();
            assert_eq!(
                std::str::from_utf8(&rbuf[..n]).unwrap(),
                "ok:1.1.1.1:443:hello"
            );
        }
    }

    #[tokio::test]
    async fn test_unresponsive_evicts_slot_without_killing_sibling_and_triggers_h2_cooldown() {
        let port = free_port();
        let _acc = spawn_test_h3_listener(port).await;

        let mut opts = HashMap::new();
        opts.insert("connections".to_string(), toml::Value::Integer(1));
        opts.insert("fallback_h2".to_string(), toml::Value::Boolean(true));
        let conn_cfg = config::Connector {
            name: "out".to_string(),
            proto: "h3".to_string(),
            endpoint: Some(format!("h3c://127.0.0.1:{port}")),
            user: None,
            pw: Some("secret123".to_string()),
            dns: None,
            ipv6: None,
            tunnel_ipv6: None,
            options: Some(opts),
        };
        let connector = H3RunConnector::new(&conn_cfg).await.unwrap();

        // Open stream_a on conn #1 and complete initial header + first chunk exchange
        let mut stream_a = connector.connect("1.1.1.1:443".to_string()).await.unwrap();
        stream_a.write(b"first").await.unwrap();
        let mut rbuf = [0u8; 256];
        let n = stream_a.read(&mut rbuf).await.unwrap();
        assert_eq!(
            std::str::from_utf8(&rbuf[..n]).unwrap(),
            "ok:1.1.1.1:443:first"
        );

        // Simulate an unresponsive/stalled stream on conn #1 (via internal try_open_on_conn callback)
        {
            let mut conn = connector.pool[0].conn.lock().await.clone().unwrap();
            let (mut recv, _send) = connector
                .try_open_on_conn(&connector.pool[0], &mut conn, H3_RAW_STREAM_PATH)
                .await
                .unwrap();
            if let ClientRecvBody::H3 {
                ref mut on_unresponsive,
                ..
            } = recv
            {
                if let Some(cb) = on_unresponsive.take() {
                    cb();
                }
            }
        }
        // Pool slot is evicted for new streams, NOT yet in cooldown (1 strike < 2)
        assert!(connector.pool[0].conn.lock().await.is_none());
        assert!(!connector.is_h3_in_cooldown());

        // Healthy sibling stream_a on evicted conn #1 must STILL send/receive cleanly!
        stream_a.write(b"still-alive").await.unwrap();
        let n = stream_a.read(&mut rbuf).await.unwrap();
        assert_eq!(
            std::str::from_utf8(&rbuf[..n]).unwrap(),
            "still-alive"
        );

        // Next connect opens conn #2; simulate a DNS UDP tunnel timeout before headers via note_timeout() -> triggers H2 cooldown
        let (mut udp_reader, _udp_writer) = connector
            .udp_tunnel("192.168.0.48:53000".to_string())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(connector.pool[0].conn.lock().await.as_ref().unwrap().id, 2);
        udp_reader.note_timeout();
        drop(udp_reader);
        assert!(connector.pool[0].conn.lock().await.is_none());
        assert!(connector.is_h3_in_cooldown());
    }

    #[tokio::test]
    async fn test_h2_ping_watchdog_closes_unresponsive_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Simulate a half-open / blackholed peer: accept H2, send 200 OK headers on the stream,
        // then park the H2 connection task without polling it (so PINGs go unanswered and no FIN is sent).
        let server_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut h2_conn = h2::server::handshake(sock).await.unwrap();
            if let Some(Ok((_req, mut respond))) = h2_conn.accept().await {
                let resp = http::Response::builder().status(200).body(()).unwrap();
                let _send = respond.send_response(resp, false).unwrap();
                // Park h2_conn without polling to blackhole PINGs and DATA while keeping TCP open.
                tokio::time::sleep(Duration::from_secs(30)).await;
                drop(h2_conn);
            }
        });

        let mut opts = HashMap::new();
        opts.insert("connections".to_string(), toml::Value::Integer(1));
        opts.insert("keep_alive".to_string(), toml::Value::Boolean(true));
        opts.insert(
            "keep_alive_interval_secs".to_string(),
            toml::Value::Integer(1),
        );
        opts.insert(
            "keep_alive_timeout_secs".to_string(),
            toml::Value::Integer(1),
        );
        let conn_cfg = config::Connector {
            name: "out".to_string(),
            proto: "h3".to_string(),
            endpoint: Some(format!("h2c://127.0.0.1:{port}")),
            user: None,
            pw: Some("secret123".to_string()),
            dns: None,
            ipv6: None,
            tunnel_ipv6: None,
            options: Some(opts),
        };
        let connector = H3RunConnector::new(&conn_cfg).await.unwrap();
        let mut stream = connector.connect("1.1.1.1:443".to_string()).await.unwrap();
        stream.write(b"ping").await.unwrap();

        let mut buf = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .expect("h2 ping watchdog should abort stalled stream promptly");
        match res {
            Ok(0) | Err(_) => {}
            Ok(n) => panic!("unexpected bytes from blackholed h2 peer: {n}"),
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
        let pooled = connector.pool[0].conn.lock().await;
        if let Some(ref conn) = *pooled {
            assert!(!conn.is_alive(), "timed-out h2 connection should be marked dead");
        }
        server_task.abort();
    }

    #[tokio::test]
    async fn test_h3_quinn_happy_eyeballs_fast_failover() {
        let port = free_port();
        let _acc = spawn_test_h3_listener(port).await;

        let conn_cfg = config::Connector {
            name: "out".to_string(),
            proto: "h3".to_string(),
            endpoint: Some(format!("h3c://127.0.0.1:{port}")),
            user: None,
            pw: Some("secret123".to_string()),
            dns: None,
            ipv6: None,
            tunnel_ipv6: None,
            options: None,
        };
        let connector = H3RunConnector::new(&conn_cfg).await.unwrap();

        // Bind a silent UDP blackhole socket (never replies to QUIC Initial) as address #0
        let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let blackhole_addr = blackhole.local_addr().unwrap();
        let working_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        let started = Instant::now();
        let (_conn, _qconn) = connector
            .establish_quinn_h3(&[blackhole_addr, working_addr])
            .await
            .expect("Happy Eyeballs should fail over to working QUIC address");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "Happy Eyeballs failover took too long: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn test_h2_happy_eyeballs_fast_failover() {
        let port = free_port();
        let _acc = spawn_test_h3_listener(port).await;

        let conn_cfg = config::Connector {
            name: "out".to_string(),
            proto: "h3".to_string(),
            endpoint: Some(format!("h2c://127.0.0.1:{port}")),
            user: None,
            pw: Some("secret123".to_string()),
            dns: None,
            ipv6: None,
            tunnel_ipv6: None,
            options: None,
        };
        let connector = H3RunConnector::new(&conn_cfg).await.unwrap();

        // Address #0: accepts TCP then never answers H2 SETTINGS (simulates stalled/blackholed TLS/H2 peer)
        let stalled_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_addr = stalled_listener.local_addr().unwrap();
        let stall_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = stalled_listener.accept().await {
                held.push(s);
            }
        });
        let working_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        let started = Instant::now();
        let (_conn, _alive) = connector
            .establish_h2(&[stalled_addr, working_addr], false, false)
            .await
            .expect("Happy Eyeballs H2 should fail over past stalled peer");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "Happy Eyeballs H2 failover took too long: {elapsed:?}"
        );
        stall_task.abort();
    }

    #[tokio::test]
    async fn test_h3_connector_separates_exit_ipv6_and_tunnel_ipv6() {
        // 1. ipv6 = false (exit only) with tunnel_ipv6 unset -> tunnel entry STILL allows IPv6!
        let mut opts_exit_only = HashMap::new();
        opts_exit_only.insert("ipv6".to_string(), toml::Value::Boolean(false));
        let cfg_exit_v4 = config::Connector {
            name: "out".to_string(),
            proto: "h3".to_string(),
            endpoint: Some("h3c://127.0.0.1:443".to_string()),
            user: None,
            pw: Some("secret123".to_string()),
            dns: None,
            ipv6: None,
            tunnel_ipv6: None,
            options: Some(opts_exit_only),
        };
        let ctor_exit_v4 = H3RunConnector::new(&cfg_exit_v4).await.unwrap();
        assert!(ctor_exit_v4.allow_tunnel_ipv6);
        assert!(ctor_exit_v4.quinn_ep_v6.is_some());

        // 2. tunnel_ipv6 = false (tunnel entry v4 only) -> disables quinn_ep_v6 & rejects IPv6 literal endpoint
        let mut opts_tunnel_v4 = HashMap::new();
        opts_tunnel_v4.insert("tunnel_ipv6".to_string(), toml::Value::Boolean(false));
        let cfg_tunnel_v4 = config::Connector {
            name: "out".to_string(),
            proto: "h3".to_string(),
            endpoint: Some("h3c://[::1]:443".to_string()),
            user: None,
            pw: Some("secret123".to_string()),
            dns: None,
            ipv6: Some(true),
            tunnel_ipv6: None,
            options: Some(opts_tunnel_v4),
        };
        let ctor_tunnel_v4 = H3RunConnector::new(&cfg_tunnel_v4).await.unwrap();
        assert!(!ctor_tunnel_v4.allow_tunnel_ipv6);
        assert!(ctor_tunnel_v4.quinn_ep_v6.is_none());
        let err = ctor_tunnel_v4.resolve_target_addrs().await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrNotAvailable);
    }
}
