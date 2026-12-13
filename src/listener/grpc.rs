use crate::def::{RunAccStream, RunAcceptor, RunListener, RunStream};
use crate::object::config::ObjectConfig;
use crate::proto::v1::pb::rog_service_server::{RogService, RogServiceServer};
use crate::proto::v1::pb::{StreamReq, StreamRes, UdpReq, UdpRes};
use crate::stream::grpc_server::{self, GrpcServerRunStream};
use crate::stream::grpc_udp_server::{GrpcUdpServerReadHalf, GrpcUdpServerWriteHalf};
use crate::util::RunAddr;
use crate::util::grpc_transport::{GrpcTransportOptions, configure_server};
use futures::Stream;
use std::io::Error;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::{Mutex, mpsc};
use tokio::{select, spawn};
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Server;
use tonic::{Code, Request, Response, Status, Streaming};

pub struct GrpcListener {
    cfg: ObjectConfig,
}

impl GrpcListener {
    pub fn new(cfg: ObjectConfig) -> GrpcListener {
        GrpcListener { cfg }
    }
}

struct GrpcServer {
    sender: Sender<GrpcServerRunStream>,
    udp_sender: Sender<(Streaming<UdpReq>, Sender<Result<UdpRes, Status>>, String)>,
    cfg: ObjectConfig,
    grpc_options: GrpcTransportOptions,
}
type ResponseStream = Pin<Box<dyn Stream<Item = Result<StreamRes, Status>> + Send>>;
type ResponseUdp = Pin<Box<dyn Stream<Item = Result<UdpRes, Status>> + Send>>;

#[tonic::async_trait]
impl RogService for GrpcServer {
    type streamStream = ResponseStream;

    async fn stream(
        &self,
        request: Request<Streaming<StreamReq>>,
    ) -> Result<Response<Self::streamStream>, Status> {
        let (tx, rx) = mpsc::channel(self.grpc_options.stream_channel_size_or(16));
        let request = request.into_inner();
        let stream = GrpcServerRunStream::new(request, tx);
        if let Err(err) = self.sender.send(stream).await {
            return Err(Status::new(Code::Internal, format!("{}", err)));
        }
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    type udpStream = ResponseUdp;

    async fn udp(
        &self,
        request: Request<Streaming<UdpReq>>,
    ) -> Result<Response<Self::udpStream>, Status> {
        let (tx, rx) =
            mpsc::channel::<Result<UdpRes, Status>>(self.grpc_options.stream_channel_size_or(16));
        let request = request.into_inner();
        let stream = (request, tx, self.cfg.listener.pw.clone().unwrap_or_default());
        if let Err(err) = self.udp_sender.send(stream).await {
            return Err(Status::new(Code::Internal, format!("{}", err)));
        }
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

pub struct GrpcRunListener {
    receiver: Arc<Mutex<Receiver<GrpcServerRunStream>>>,
    udp_receiver: Arc<Mutex<Receiver<(Streaming<UdpReq>, Sender<Result<UdpRes, Status>>, String)>>>,
    auth: String,
}

#[async_trait::async_trait]
impl RunListener for GrpcListener {
    async fn listen(&self, addr: &str) -> std::io::Result<Box<dyn RunAcceptor>> {
        let grpc_options = GrpcTransportOptions::from_grpc_options(&self.cfg.listener.options);
        let channel_size = grpc_options.stream_channel_size_or(64);
        let (tx, rx) = mpsc::channel(channel_size);
        let (udp_tx, udp_rx) = mpsc::channel(channel_size);
        let rog = GrpcServer {
            sender: tx,
            udp_sender: udp_tx,
            cfg: self.cfg.clone(),
            grpc_options: grpc_options.clone(),
        };
        let addr = addr.to_owned();
        spawn(async move {
            let mut builder = configure_server(Server::builder(), &grpc_options);
            let mut service = RogServiceServer::new(rog);
            if let Some(limit) = grpc_options.max_decoding_message_size {
                service = service.max_decoding_message_size(limit);
            }
            if let Some(limit) = grpc_options.max_encoding_message_size {
                service = service.max_encoding_message_size(limit);
            }
            let _ = builder
                .add_service(service)
                .serve(addr.parse().unwrap())
                .await;
        });
        Ok(Box::new(GrpcRunListener {
            receiver: Arc::new(Mutex::new(rx)),
            udp_receiver: Arc::new(Mutex::new(udp_rx)),
            auth: self.cfg.listener.pw.clone().unwrap_or_default(),
        }))
    }
}

#[async_trait::async_trait]
impl RunAcceptor for GrpcRunListener {
    async fn accept(&self) -> std::io::Result<(RunAccStream, SocketAddr)> {
        let mut receiver = self.receiver.lock().await;
        let mut udp_receiver = self.udp_receiver.lock().await;
        select! {
            r = udp_receiver.recv() => {
                match r {
                    None => Err(Error::other("receiver closed")),
                    Some((r, w, a)) => Ok((
                        RunAccStream::UDPSocket((
                            Box::new(GrpcUdpServerReadHalf::new(r, a)),
                            Box::new(GrpcUdpServerWriteHalf::new(w)),
                        )),
                        "127.0.9.28:2809".parse().unwrap(),
                    )),
                }
            }
            r = receiver.recv() => {
                match r {
                    None => Err(Error::other("receiver closed")),
                    Some(stream) => Ok((RunAccStream::TCPStream(Box::new(stream)), "127.0.0.1:2809".parse().unwrap())),
                }
            }
        }
    }

    async fn handshake(
        &self,
        stream: &mut dyn RunStream,
    ) -> std::io::Result<(RunAddr, Option<Vec<u8>>)> {
        stream.set_info(&mut |x| x.protocol_name = "grpc".to_string());
        let stream = stream
            .as_any_mut()
            .downcast_mut::<grpc_server::GrpcServerRunStream>()
            .unwrap();
        match stream.handshake().await? {
            Some((addr, auth)) => {
                if auth != self.auth {
                    return Err(Error::other("invalid auth"));
                }
                Ok((addr, None))
            }
            None => Err(Error::other("handshake failed")),
        }
    }
}
