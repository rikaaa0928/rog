use crate::def::{RunConnector, RunStream, RunUdpReader, RunUdpWriter, config};
use crate::proto::v1::pb::rog_service_client::RogServiceClient;
use crate::proto::v1::pb::{StreamReq, UdpReq};
use crate::stream::grpc_client::GrpcClientRunStream;
use crate::stream::grpc_udp_client::{GrpcUdpClientRunReader, GrpcUdpClientRunWriter};
use crate::util::grpc_transport::{
    GrpcTransportOptions, configure_endpoint, connect_channel_with_options,
};
use log::{error, info};
use std::io;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::sleep;
use tonic::Request;
use tonic::codegen::tokio_stream;
use tonic::transport::Endpoint;

pub struct GrpcRunConnector {
    clients: Vec<RogServiceClient<tonic::transport::Channel>>,
    rr_index: AtomicUsize,
    cfg: config::Connector,
    grpc_options: GrpcTransportOptions,
}

impl GrpcRunConnector {
    async fn connect_single_client(
        endpoint_str: &str,
        grpc_options: &GrpcTransportOptions,
        bootstrap_dns: Option<Vec<std::net::SocketAddr>>,
    ) -> Result<RogServiceClient<tonic::transport::Channel>, tonic::transport::Error> {
        let endpoint = Endpoint::new(endpoint_str.to_string())?;
        let endpoint = configure_endpoint(endpoint, grpc_options);
        connect_channel_with_options(endpoint, grpc_options, bootstrap_dns)
            .await
            .map(|channel| {
                let mut client = RogServiceClient::new(channel);
                if let Some(limit) = grpc_options.max_decoding_message_size {
                    client = client.max_decoding_message_size(limit);
                }
                if let Some(limit) = grpc_options.max_encoding_message_size {
                    client = client.max_encoding_message_size(limit);
                }
                client
            })
    }

    pub async fn new(cfg: &config::Connector) -> io::Result<Self> {
        let endpoint = cfg.endpoint.as_ref().ok_or_else(|| {
            let err_msg = "gRPC connector config is missing 'endpoint'";
            error!("{}", err_msg);
            io::Error::new(ErrorKind::InvalidInput, err_msg)
        })?;
        let bootstrap_dns = crate::util::bootstrap::servers(&cfg.options)?;
        let mut grpc_options = GrpcTransportOptions::from_grpc_options(&cfg.options);
        grpc_options.tunnel_ipv6 = cfg.tunnel_ipv6_enabled();
        let pool_size = grpc_options.connections;

        let mut first_client = None;
        let mut last_err = None;
        for i in 1..=3 {
            match Self::connect_single_client(endpoint, &grpc_options, bootstrap_dns.clone()).await
            {
                Ok(client) => {
                    if last_err.is_some() {
                        info!("grpc Connector {} is established after retry", endpoint);
                    }
                    first_client = Some(client);
                    break;
                }
                Err(e) => {
                    error!("grpc connection error: {}", e);
                    last_err = Some(e);
                    sleep(Duration::from_millis(i * 100)).await;
                }
            }
        }
        let first_client = match first_client {
            Some(c) => c,
            None => return Err(io::Error::other(last_err.unwrap())),
        };

        let mut clients = Vec::with_capacity(pool_size);
        clients.push(first_client);
        for _ in 1..pool_size {
            match Self::connect_single_client(endpoint, &grpc_options, bootstrap_dns.clone()).await
            {
                Ok(c) => clients.push(c),
                Err(e) => {
                    error!("grpc secondary pool connection error (continuing with {}): {}", clients.len(), e);
                    break;
                }
            }
        }

        Ok(Self {
            clients,
            rr_index: AtomicUsize::new(0),
            cfg: cfg.clone(),
            grpc_options,
        })
    }

    fn next_client(&self) -> RogServiceClient<tonic::transport::Channel> {
        if self.clients.len() == 1 {
            return self.clients[0].clone();
        }
        let idx = self.rr_index.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        self.clients[idx].clone()
    }
}

#[async_trait::async_trait]
impl RunConnector for GrpcRunConnector {
    async fn connect(&self, addr: String) -> io::Result<Box<dyn RunStream>> {
        let (host, port) = parse_address(addr.as_str())?;
        let channel_size = self.grpc_options.stream_channel_size_or(16);
        let (tx, rx) = mpsc::channel::<StreamReq>(channel_size);
        let auth = StreamReq {
            auth: self.cfg.pw.clone().unwrap_or_default(),
            dst_port: Some(port as u32),
            dst_addr: Some(host.clone()),
            ..Default::default()
        };
        if let Err(e) = tx.send(auth).await {
            error!("gRPC connector failed to send auth request: {}", e);
            return Err(io::Error::other("failed to send auth request"));
        }

        let rx = tokio_stream::wrappers::ReceiverStream::new(rx);
        let rx = Request::new(rx);
        let mut client = self.next_client();
        let stream_timeout = self
            .grpc_options
            .connect_timeout
            .unwrap_or(Duration::from_secs(10));
        let resp = match tokio::time::timeout(stream_timeout, client.stream(rx)).await {
            Ok(Ok(r)) => r.into_inner(),
            Ok(Err(e)) => {
                error!("gRPC connector failed to open stream: {}", e);
                return Err(io::Error::other(e));
            }
            Err(_) => {
                error!("gRPC connector timed out opening stream to {}", addr);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "grpc stream open timeout",
                ));
            }
        };

        let mut stream = GrpcClientRunStream::new(resp, tx);
        stream.set_info(&mut |x| {
            x.protocol_name = "grpc".to_string();
            x.dst_port = Some(port);
            x.dst_addr = Some(host.to_string());
        });
        Ok(Box::new(stream))
    }

    async fn udp_tunnel(
        &self,
        src_addr: String,
    ) -> io::Result<Option<(Box<dyn RunUdpReader>, Box<dyn RunUdpWriter>)>> {
        let channel_size = self.grpc_options.stream_channel_size_or(16);
        let (tx, rx) = mpsc::channel::<UdpReq>(channel_size);
        let mut client = self.next_client();
        let init = tokio::spawn(async move {
            let rx = tokio_stream::wrappers::ReceiverStream::new(rx);
            let rx = Request::new(rx);
            client
                .udp(rx)
                .await
                .map(|r| r.into_inner())
                .map_err(|e| io::Error::other(format!("grpc stream error: {e}")))
        });
        let pw = self.cfg.pw.clone().unwrap_or_default();
        Ok(Some((
            Box::new(GrpcUdpClientRunReader::new(init, src_addr.clone(), pw.clone())),
            Box::new(GrpcUdpClientRunWriter::new(tx, src_addr, pw)),
        )))
    }
}

pub(crate) fn parse_address(addr: &str) -> io::Result<(String, u16)> {
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or(io::Error::new(ErrorKind::InvalidData, "addr error"))?;

    let port: u16 = port
        .parse()
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "addr port error"))?;

    let host = host.trim_matches(['[', ']']);
    if host.is_empty() {
        return Err(io::Error::new(ErrorKind::InvalidData, "host empty error"));
    }

    Ok((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::def::{RunAccStream, RunListener};
    use crate::listener::grpc::GrpcListener;
    use crate::object::config::ObjectConfig;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[tokio::test]
    async fn test_grpc_roundtrip_half_close_and_tls_https() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let grpc_port = probe.local_addr().unwrap().port();
        drop(probe);

        let listener_cfg = config::Listener {
            name: "test-grpc".to_string(),
            proto: "grpc".to_string(),
            endpoint: format!("127.0.0.1:{grpc_port}"),
            router: "default".to_string(),
            user: None,
            pw: Some("secret-grpc".to_string()),
            options: None,
        };
        let obj_cfg = ObjectConfig {
            server_id: "test".to_string(),
            listener: listener_cfg,
            connector: HashMap::new(),
        };
        let acceptor = Arc::new(GrpcListener::new(obj_cfg).listen(&format!("127.0.0.1:{grpc_port}")).await.unwrap());
        let acc_clone = acceptor.clone();
        tokio::spawn(async move {
            while let Ok((RunAccStream::TCPStream(mut s), _)) = acc_clone.accept().await {
                let acc_inner = acc_clone.clone();
                tokio::spawn(async move {
                    let (addr, _) = acc_inner.handshake(s.as_mut()).await.unwrap();
                    let (mut r, mut w) = s.split();
                    let mut received = Vec::new();
                    loop {
                        let chunk = r.read_bytes(64 * 1024).await.unwrap();
                        if chunk.is_empty() {
                            break;
                        }
                        received.extend_from_slice(&chunk);
                    }
                    let prefix = format!("echo:{}:{}:", addr.addr, addr.port);
                    w.write_bytes(bytes::Bytes::from(prefix)).await.unwrap();
                    w.write_bytes(bytes::Bytes::from(received)).await.unwrap();
                    w.shutdown().await.unwrap();
                });
            }
        });

        // Give tonic server task a moment to bind
        tokio::time::sleep(Duration::from_millis(50)).await;

        // 1. Test plaintext http:// with half-close shutdown + >64KiB payload
        let conn_cfg = config::Connector {
            name: "grpc-plain".to_string(),
            proto: "grpc".to_string(),
            endpoint: Some(format!("http://127.0.0.1:{grpc_port}")),
            user: None,
            pw: Some("secret-grpc".to_string()),
            dns: None,
            ipv6: None,
            tunnel_ipv6: None,
            options: None,
        };
        let connector = GrpcRunConnector::new(&conn_cfg).await.unwrap();
        let stream = connector.connect("9.9.9.9:8443".to_string()).await.unwrap();
        let (mut cr, mut cw) = stream.split();
        let payload: Vec<u8> = (0..180_000).map(|i| (i % 251) as u8).collect();
        cw.write_bytes(bytes::Bytes::from(payload.clone())).await.unwrap();
        cw.shutdown().await.unwrap();

        let mut got = Vec::new();
        loop {
            let chunk = cr.read_bytes(64 * 1024).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            got.extend_from_slice(&chunk);
        }
        let expected_prefix = b"echo:9.9.9.9:8443:";
        assert_eq!(&got[..expected_prefix.len()], expected_prefix);
        assert_eq!(&got[expected_prefix.len()..], &payload[..]);

        // 2. Test https:// TLS front-end in front of GrpcListener (simulating raddy TLS -> h2c)
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = certified.cert.der().clone();
        let key_der = rustls_pki_types::PrivateKeyDer::Pkcs8(
            rustls_pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()),
        );
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls_srv_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        tls_srv_cfg.alpn_protocols = vec![b"h2".to_vec()];
        let tls_acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_srv_cfg));
        let tls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_port = tls_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((client_tcp, _)) = tls_listener.accept().await {
                let tls_acc = tls_acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls_s) = tls_acc.accept(client_tcp).await
                        && let Ok(mut backend_tcp) =
                            tokio::net::TcpStream::connect(("127.0.0.1", grpc_port)).await
                    {
                        let _ = tokio::io::copy_bidirectional(&mut tls_s, &mut backend_tcp).await;
                    }
                });
            }
        });

        let mut tls_opts = HashMap::new();
        tls_opts.insert("insecure".to_string(), toml::Value::Boolean(true));
        let tls_conn_cfg = config::Connector {
            name: "grpc-tls".to_string(),
            proto: "grpc".to_string(),
            endpoint: Some(format!("https://localhost:{tls_port}")),
            user: None,
            pw: Some("secret-grpc".to_string()),
            dns: None,
            ipv6: None,
            tunnel_ipv6: None,
            options: Some(tls_opts),
        };
        let tls_connector = GrpcRunConnector::new(&tls_conn_cfg).await.unwrap();
        let tls_stream = tls_connector.connect("8.8.4.4:443".to_string()).await.unwrap();
        let (mut tr, mut tw) = tls_stream.split();
        tw.write_bytes(bytes::Bytes::from_static(b"hello-over-tls-grpc"))
            .await
            .unwrap();
        tw.shutdown().await.unwrap();

        let mut tls_got = Vec::new();
        loop {
            let chunk = tr.read_bytes(64 * 1024).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            tls_got.extend_from_slice(&chunk);
        }
        assert_eq!(tls_got, b"echo:8.8.4.4:443:hello-over-tls-grpc");
    }
}
