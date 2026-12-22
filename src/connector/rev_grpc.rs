use crate::connector::grpc::parse_address;
use crate::def::{RunConnector, RunStream, RunUdpReader, RunUdpWriter, config};
use crate::proto::v1::pb::rog_reverse_service_server::{
    RogReverseService, RogReverseServiceServer,
};
use crate::proto::v1::pb::{
    AddrInfo, ManagerReq, ManagerRes, RevStreamReq, RevStreamRes, RevUdpReq, RevUdpRes,
};
use crate::stream::rev_grpc_server::RevGrpcServerRunStream;
use crate::stream::rev_grpc_udp_server::{RevGrpcUdpServerReader, RevGrpcUdpServerWriter};
use crate::util::grpc_transport::{GrpcTransportOptions, configure_server};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use futures::Stream;
use log::{error, info, warn};
use std::collections::HashMap;
use std::io;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::spawn;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};

// The state shared between the gRPC Server handlers and the RunConnector
pub struct PendingConn {
    pub tx: oneshot::Sender<RevGrpcServerRunStream>,
    pub host: String,
    pub port: u16,
    pub pw: Option<String>,
}

pub struct PendingUdpConn {
    pub tx: oneshot::Sender<(Box<dyn RunUdpReader>, Box<dyn RunUdpWriter>)>,
    pub pw: Option<String>,
}

// DNS uses a shorter outer request timeout than the reverse handshake. Clean
// pending entries even when that timeout drops the handshake future.
struct PendingUdpGuard {
    state: Arc<RevGrpcState>,
    id: String,
}
impl Drop for PendingUdpGuard {
    fn drop(&mut self) {
        self.state.pending_udp.remove(&self.id);
    }
}

pub struct RevGrpcState {
    pub managers: DashMap<String, mpsc::Sender<Result<ManagerRes, Status>>>,
    pub pending_streams: DashMap<String, PendingConn>,
    pub pending_udp: DashMap<String, PendingUdpConn>,
}

impl RevGrpcState {
    pub fn new() -> Self {
        Self {
            managers: DashMap::new(),
            pending_streams: DashMap::new(),
            pending_udp: DashMap::new(),
        }
    }
}

static REV_GRPC_STATE: OnceLock<Arc<RevGrpcState>> = OnceLock::new();

pub fn get_global_rev_grpc_state() -> Arc<RevGrpcState> {
    REV_GRPC_STATE
        .get_or_init(|| Arc::new(RevGrpcState::new()))
        .clone()
}

pub async fn start_reverse_server(
    endpoint: String,
    pw_map: HashMap<String, Option<String>>,
    options: &Option<HashMap<String, toml::Value>>,
) {
    let state = get_global_rev_grpc_state();
    let grpc_options = GrpcTransportOptions::from_grpc_options(options);
    let rog = RevGrpcServer {
        pw_map,
        state,
        grpc_options: grpc_options.clone(),
    };

    spawn(async move {
        let mut builder = configure_server(Server::builder(), &grpc_options);
        let mut service = RogReverseServiceServer::new(rog);
        if let Some(limit) = grpc_options.max_decoding_message_size {
            service = service.max_decoding_message_size(limit);
        }
        if let Some(limit) = grpc_options.max_encoding_message_size {
            service = service.max_encoding_message_size(limit);
        }
        match builder
            .add_service(service)
            .serve(endpoint.parse().unwrap())
            .await
        {
            Ok(_) => info!("Reverse grpc server stopped"),
            Err(e) => error!("Reverse grpc server err: {}", e),
        }
    });
}

pub struct RevGrpcRunConnector {
    cfg: config::Connector,
    state: Arc<RevGrpcState>,
}

impl RevGrpcRunConnector {
    pub async fn new(cfg: &config::Connector) -> io::Result<Self> {
        let state = get_global_rev_grpc_state();

        Ok(Self {
            cfg: cfg.clone(),
            state,
        })
    }
}

#[async_trait::async_trait]
impl RunConnector for RevGrpcRunConnector {
    async fn connect(&self, addr: String) -> io::Result<Box<dyn RunStream>> {
        let (host, port) = parse_address(addr.as_str())?;

        let manager_tx = {
            let tag = &self.cfg.name;
            self.state
                .managers
                .get(tag)
                .map(|m| m.value().clone())
                .ok_or_else(|| {
                    io::Error::new(
                        ErrorKind::NotConnected,
                        format!("reverse client '{}' offline", tag),
                    )
                })?
        };

        let conn_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();

        self.state.pending_streams.insert(
            conn_id.clone(),
            PendingConn {
                tx,
                host: host.clone(),
                port: port as u16,
                pw: self.cfg.pw.clone(),
            },
        );

        let req = ManagerRes {
            addr_info: Some(AddrInfo {
                dst_addr: host,
                dst_port: port as u32,
                src_addr: "".to_string(),
                src_port: 0,
            }),
            udp: Some(0),
            conn_id: Some(conn_id.clone()),
        };

        if let Err(e) = manager_tx.send(Ok(req)).await {
            self.state.pending_streams.remove(&conn_id);
            return Err(io::Error::new(
                ErrorKind::ConnectionAborted,
                format!("failed to send to manager: {}", e),
            ));
        }

        match timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(stream)) => Ok(Box::new(stream)),
            Ok(Err(_)) => {
                self.state.pending_streams.remove(&conn_id);
                Err(io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "stream channel closed",
                ))
            }
            Err(_) => {
                self.state.pending_streams.remove(&conn_id);
                Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "timeout waiting for reverse stream",
                ))
            }
        }
    }

    async fn udp_tunnel(
        &self,
        _src_addr: String,
    ) -> io::Result<Option<(Box<dyn RunUdpReader>, Box<dyn RunUdpWriter>)>> {
        let manager_tx = {
            let tag = &self.cfg.name;
            self.state
                .managers
                .get(tag)
                .map(|m| m.value().clone())
                .ok_or_else(|| {
                    io::Error::new(
                        ErrorKind::NotConnected,
                        format!("reverse client '{}' offline", tag),
                    )
                })?
        };

        let conn_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();

        self.state.pending_udp.insert(
            conn_id.clone(),
            PendingUdpConn {
                tx,
                pw: self.cfg.pw.clone(),
            },
        );

        let _pending_guard = PendingUdpGuard {
            state: self.state.clone(),
            id: conn_id.clone(),
        };

        let req = ManagerRes {
            addr_info: None,
            udp: Some(1),
            conn_id: Some(conn_id.clone()),
        };

        if let Err(e) = manager_tx.send(Ok(req)).await {
            self.state.pending_udp.remove(&conn_id);
            return Err(io::Error::new(
                ErrorKind::ConnectionAborted,
                format!("failed to send udp manager req: {}", e),
            ));
        }

        match timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(pair)) => Ok(Some(pair)),
            Ok(Err(_)) => {
                self.state.pending_udp.remove(&conn_id);
                Err(io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "udp channel closed before listener connected",
                ))
            }
            Err(_) => {
                self.state.pending_udp.remove(&conn_id);
                Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "timeout waiting for reverse udp stream",
                ))
            }
        }
    }
}

struct RevGrpcServer {
    pw_map: HashMap<String, Option<String>>,
    state: Arc<RevGrpcState>,
    grpc_options: GrpcTransportOptions,
}

type ResponseStream = Pin<Box<dyn Stream<Item = Result<RevStreamRes, Status>> + Send>>;
type ResponseUdp = Pin<Box<dyn Stream<Item = Result<RevUdpRes, Status>> + Send>>;
type ResponseManager = Pin<Box<dyn Stream<Item = Result<ManagerRes, Status>> + Send>>;

#[tonic::async_trait]
impl RogReverseService for RevGrpcServer {
    type managerStream = ResponseManager;

    async fn manager(
        &self,
        request: Request<Streaming<ManagerReq>>,
    ) -> Result<Response<Self::managerStream>, Status> {
        let mut in_stream = request.into_inner();

        let first_msg = match in_stream.message().await {
            Ok(Some(msg)) => msg,
            Ok(None) => {
                warn!("grpc rev client manager missing first auth message");
                return Err(Status::invalid_argument("missing first auth message"));
            }
            Err(e) => {
                warn!("grpc rev client manager first_msg: {}", e);
                return Err(e);
            }
        };

        if let Some(expected_pw) = self.pw_map.get(&first_msg.tag).and_then(|p| p.as_ref()) {
            if first_msg.auth != *expected_pw {
                return Err(Status::unauthenticated("invalid auth"));
            }
        }

        let tag = first_msg.tag.clone();

        let rx = match self.state.managers.entry(tag.clone()) {
            Entry::Occupied(_) => {
                return Err(Status::already_exists(format!(
                    "client with tag '{}' is already connected",
                    tag
                )));
            }
            Entry::Vacant(entry) => {
                let (tx, rx) = mpsc::channel(self.grpc_options.stream_channel_size_or(16));
                entry.insert(tx);
                rx
            }
        };
        info!("server with tag {} connected", tag);

        let state_clone = self.state.clone();
        let tag_clone = tag.clone();
        spawn(async move {
            while let Ok(Some(_)) = in_stream.message().await {}
            info!("server with tag {} disconnected", tag_clone);
            state_clone.managers.remove(&tag_clone);
        });

        let out_stream = ReceiverStream::new(rx);
        Ok(Response::new(Box::pin(out_stream) as Self::managerStream))
    }

    type streamStream = ResponseStream;

    async fn stream(
        &self,
        request: Request<Streaming<RevStreamReq>>,
    ) -> Result<Response<Self::streamStream>, Status> {
        let mut in_stream = request.into_inner();

        let first_msg = match in_stream.message().await {
            Ok(Some(msg)) => msg,
            Ok(None) => return Err(Status::invalid_argument("missing first stream message")),
            Err(e) => return Err(e),
        };

        let conn_id = first_msg.conn_id.unwrap_or_default();
        if conn_id.is_empty() {
            return Err(Status::invalid_argument("missing conn_id"));
        }

        if let Some((_, pending)) = self.state.pending_streams.remove(&conn_id) {
            if let Some(expected_pw) = pending.pw.as_ref() {
                if first_msg.auth != *expected_pw {
                    return Err(Status::unauthenticated("invalid auth"));
                }
            }

            let (tx, rx) = mpsc::channel::<Result<RevStreamRes, Status>>(
                self.grpc_options.stream_channel_size_or(16),
            );
            let out_stream = ReceiverStream::new(rx);

            let run_stream =
                RevGrpcServerRunStream::new(in_stream, tx, pending.host, pending.port);

            if pending.tx.send(run_stream).is_err() {
                warn!("failed to send connected stream to connector");
            }
            Ok(Response::new(Box::pin(out_stream) as Self::streamStream))
        } else {
            Err(Status::not_found("conn_id not found or expired"))
        }
    }

    type udpStream = ResponseUdp;

    async fn udp(
        &self,
        request: Request<Streaming<RevUdpReq>>,
    ) -> Result<Response<Self::udpStream>, Status> {
        let mut in_stream = request.into_inner();

        // 第一个消息用于验证身份并携带 conn_id
        let first_msg = match in_stream.message().await {
            Ok(Some(msg)) => msg,
            Ok(None) => return Err(Status::invalid_argument("missing first udp message")),
            Err(e) => return Err(e),
        };

        let conn_id = first_msg.conn_id.clone().unwrap_or_default();
        if conn_id.is_empty() {
            return Err(Status::invalid_argument("missing conn_id in udp"));
        }

        if let Some((_, pending)) = self.state.pending_udp.remove(&conn_id) {
            // 验证密码（如果配置了的话）
            if let Some(expected_pw) = pending.pw.as_ref() {
                if first_msg.auth != *expected_pw {
                    return Err(Status::unauthenticated("invalid udp auth"));
                }
            }

            let (res_tx, res_rx) = mpsc::channel::<Result<RevUdpRes, Status>>(
                self.grpc_options.stream_channel_size_or(16),
            );
            let out_stream = ReceiverStream::new(res_rx);

            let auth = first_msg.auth.clone();

            // 将第一个包重新放回（如果有 payload 的话），或直接构建 reader
            // 由于第一个消息仅作为握手（conn_id+auth），实际数据从后续消息开始
            let reader =
                Box::new(RevGrpcUdpServerReader::new(in_stream, auth)) as Box<dyn RunUdpReader>;
            let writer = Box::new(RevGrpcUdpServerWriter::new(res_tx)) as Box<dyn RunUdpWriter>;

            if pending.tx.send((reader, writer)).is_err() {
                return Err(Status::internal("failed to deliver udp pair to connector"));
            }

            Ok(Response::new(Box::pin(out_stream) as Self::udpStream))
        } else {
            Err(Status::not_found("udp conn_id not found or expired"))
        }
    }
}

#[cfg(test)]
mod dns_cancel_tests {
    use super::*;
    #[tokio::test]
    async fn outer_timeout_removes_pending_udp() {
        let state = Arc::new(RevGrpcState::new());
        let (tx, mut rx) = mpsc::channel(1);
        state.managers.insert("reverse".into(), tx);
        let cfg: config::Connector = toml::from_str("name='reverse'\nproto='rev_grpc'\n").unwrap();
        let connector = RevGrpcRunConnector {
            cfg,
            state: state.clone(),
        };
        let result = timeout(
            Duration::from_millis(10),
            connector.udp_tunnel("127.0.0.1:12345".into()),
        )
        .await;
        assert!(result.is_err());
        assert!(rx.try_recv().is_ok());
        assert!(state.pending_udp.is_empty());
    }

    #[tokio::test]
    async fn rev_grpc_roundtrip_and_half_close() {
        use crate::object::config::ObjectConfig;

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let rev_port = probe.local_addr().unwrap().port();
        drop(probe);

        let mut pw_map = HashMap::new();
        pw_map.insert("rev-agent".to_string(), Some("rev-secret".to_string()));
        start_reverse_server(format!("127.0.0.1:{rev_port}"), pw_map, &None).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let listener_cfg = config::Listener {
            name: "rev-agent".to_string(),
            proto: "rev_grpc".to_string(),
            endpoint: format!("http://127.0.0.1:{rev_port}"),
            router: "default".to_string(),
            user: None,
            pw: Some("rev-secret".to_string()),
            options: None,
        };
        let obj_cfg = ObjectConfig {
            server_id: "test".to_string(),
            listener: listener_cfg,
            connector: HashMap::new(),
        };
        let acceptor = Arc::new(
            crate::listener::create(&obj_cfg, tokio_util::sync::CancellationToken::new())
                .await
                .unwrap(),
        );
        let acc_clone = acceptor.clone();
        tokio::spawn(async move {
            while let Ok((crate::def::RunAccStream::TCPStream(mut s), _)) = acc_clone.accept().await {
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
                    w.write_bytes(bytes::Bytes::from(format!("rev:{}:{}:", addr.addr, addr.port)))
                        .await
                        .unwrap();
                    w.write_bytes(bytes::Bytes::from(received)).await.unwrap();
                    w.shutdown().await.unwrap();
                });
            }
        });

        let conn_cfg = config::Connector {
            name: "rev-agent".to_string(),
            proto: "rev_grpc".to_string(),
            endpoint: None,
            user: None,
            pw: Some("rev-secret".to_string()),
            dns: None,
            ipv6: None,
            tunnel_ipv6: None,
            options: None,
        };
        let connector = RevGrpcRunConnector::new(&conn_cfg).await.unwrap();
        // Wait briefly for manager registration
        for _ in 0..30 {
            if connector.state.managers.contains_key("rev-agent") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let stream = connector.connect("1.2.3.4:8080".to_string()).await.unwrap();
        let (mut cr, mut cw) = stream.split();
        cw.write_bytes(bytes::Bytes::from_static(b"reverse-zero-copy-payload"))
            .await
            .unwrap();
        cw.shutdown().await.unwrap();

        let mut got = Vec::new();
        loop {
            let chunk = cr.read_bytes(64 * 1024).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            got.extend_from_slice(&chunk);
        }
        assert_eq!(got, b"rev:1.2.3.4:8080:reverse-zero-copy-payload");
    }
}
