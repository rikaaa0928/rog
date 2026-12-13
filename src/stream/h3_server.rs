use bytes::{Buf, Bytes, BytesMut};
use std::any::Any;
use std::io::{self, ErrorKind};
use tokio::sync::Mutex;

use crate::consts::TCP_IO_BUFFER_SIZE;
use crate::def::{
    RunReadHalf, RunStream, RunUdpReader, RunUdpWriter, RunWriteHalf, StreamInfo, UDPPacket,
};
use crate::util::RunAddr;
use crate::util::h3_frame::{
    LpmDecoder, decode_tcp_handshake_frame, decode_udp_handshake_frame, decode_udp_packet_frame,
    encode_lpm_frame_into, encode_udp_packet_frame,
};

pub enum ServerSendBodyInner {
    H3(h3::server::RequestStream<h3_quinn::SendStream<Bytes>, Bytes>),
    H2(h2::SendStream<Bytes>),
}

pub struct ServerSendBody {
    inner: Option<ServerSendBodyInner>,
    errored: bool,
}

fn build_grpc_ok_trailers() -> http::HeaderMap {
    let mut trailers = http::HeaderMap::new();
    trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
    trailers
}

impl ServerSendBody {
    pub fn new_h3(stream: h3::server::RequestStream<h3_quinn::SendStream<Bytes>, Bytes>) -> Self {
        Self {
            inner: Some(ServerSendBodyInner::H3(stream)),
            errored: false,
        }
    }

    pub fn new_h2(stream: h2::SendStream<Bytes>) -> Self {
        Self {
            inner: Some(ServerSendBodyInner::H2(stream)),
            errored: false,
        }
    }

    pub async fn send_raw_bytes(&mut self, mut data: Bytes) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        match self.inner.as_mut() {
            Some(ServerSendBodyInner::H3(stream)) => stream.send_data(data).await.map_err(|e| {
                self.errored = true;
                io::Error::new(ErrorKind::BrokenPipe, format!("h3 server send error: {e}"))
            }),
            Some(ServerSendBodyInner::H2(stream)) => {
                while !data.is_empty() {
                    let want = data.len();
                    stream.reserve_capacity(want);
                    match std::future::poll_fn(|cx| stream.poll_capacity(cx)).await {
                        Some(Ok(cap)) => {
                            let chunk = data.split_to(want.min(cap));
                            stream.send_data(chunk, false).map_err(|e| {
                                self.errored = true;
                                io::Error::new(
                                    ErrorKind::BrokenPipe,
                                    format!("h2 server send error: {e}"),
                                )
                            })?;
                        }
                        Some(Err(e)) => {
                            self.errored = true;
                            return Err(io::Error::new(
                                ErrorKind::BrokenPipe,
                                format!("h2 server poll_capacity error: {e}"),
                            ));
                        }
                        None => {
                            self.errored = true;
                            return Err(io::Error::new(
                                ErrorKind::BrokenPipe,
                                "h2 server send stream closed",
                            ));
                        }
                    }
                }
                Ok(())
            }
            None => Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "server send stream already finished",
            )),
        }
    }

    pub async fn send_lpm_payload_with_scratch(
        &mut self,
        scratch: &mut BytesMut,
        payload: &[u8],
    ) -> io::Result<()> {
        if payload.is_empty() {
            return Ok(());
        }
        let frame = encode_lpm_frame_into(scratch, payload);
        self.send_raw_bytes(frame).await
    }

    pub async fn finish(&mut self) -> io::Result<()> {
        if let Some(inner) = self.inner.take() {
            let trailers = build_grpc_ok_trailers();
            match inner {
                ServerSendBodyInner::H3(mut stream) => {
                    let _ = stream.send_trailers(trailers).await;
                    let _ = stream.finish().await;
                }
                ServerSendBodyInner::H2(mut stream) => {
                    let _ = stream.send_trailers(trailers);
                }
            }
        }
        Ok(())
    }
}

impl Drop for ServerSendBody {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            if self.errored {
                match inner {
                    ServerSendBodyInner::H3(mut stream) => {
                        stream.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
                    }
                    ServerSendBodyInner::H2(mut stream) => {
                        stream.send_reset(h2::Reason::CANCEL);
                    }
                }
            } else {
                let trailers = build_grpc_ok_trailers();
                match inner {
                    ServerSendBodyInner::H3(mut stream) => {
                        if let Ok(handle) = tokio::runtime::Handle::try_current() {
                            handle.spawn(async move {
                                let _ = stream.send_trailers(trailers).await;
                                let _ = stream.finish().await;
                            });
                        }
                    }
                    ServerSendBodyInner::H2(mut stream) => {
                        let _ = stream.send_trailers(trailers);
                    }
                }
            }
        }
    }
}

pub enum ServerRecvBodyInner {
    H3(h3::server::RequestStream<h3_quinn::RecvStream, Bytes>),
    H2(h2::RecvStream),
}

pub struct ServerRecvBody {
    inner: Option<ServerRecvBodyInner>,
}

impl ServerRecvBody {
    pub fn new_h3(stream: h3::server::RequestStream<h3_quinn::RecvStream, Bytes>) -> Self {
        Self {
            inner: Some(ServerRecvBodyInner::H3(stream)),
        }
    }

    pub fn new_h2(stream: h2::RecvStream) -> Self {
        Self {
            inner: Some(ServerRecvBodyInner::H2(stream)),
        }
    }

    pub async fn recv_chunk(&mut self) -> io::Result<Option<Bytes>> {
        match self.inner.as_mut() {
            Some(ServerRecvBodyInner::H3(stream)) => match stream.recv_data().await {
                Ok(Some(mut buf)) => {
                    let len = buf.remaining();
                    if len == 0 {
                        Ok(Some(Bytes::new()))
                    } else {
                        Ok(Some(buf.copy_to_bytes(len)))
                    }
                }
                Ok(None) => Ok(None),
                Err(e) => Err(io::Error::new(
                    ErrorKind::ConnectionReset,
                    format!("h3 server recv_data error: {e}"),
                )),
            },
            Some(ServerRecvBodyInner::H2(stream)) => match stream.data().await {
                Some(Ok(chunk)) => {
                    let _ = stream.flow_control().release_capacity(chunk.len());
                    Ok(Some(chunk))
                }
                Some(Err(e)) => Err(io::Error::new(
                    ErrorKind::ConnectionReset,
                    format!("h2 server recv data error: {e}"),
                )),
                None => Ok(None),
            },
            None => Ok(None),
        }
    }
}

impl Drop for ServerRecvBody {
    fn drop(&mut self) {
        match self.inner.take() {
            Some(ServerRecvBodyInner::H3(mut stream)) => {
                stream.stop_sending(h3::error::Code::H3_REQUEST_CANCELLED);
            }
            Some(ServerRecvBodyInner::H2(mut stream)) => {
                if !stream.is_end_stream()
                    && let Ok(handle) = tokio::runtime::Handle::try_current()
                {
                    handle.spawn(async move {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_millis(200),
                            async move {
                                let mut drained = 0usize;
                                while let Some(Ok(chunk)) = stream.data().await {
                                    let _ = stream.flow_control().release_capacity(chunk.len());
                                    drained += chunk.len();
                                    if drained > 16 * 1024 {
                                        break;
                                    }
                                }
                            },
                        )
                        .await;
                    });
                }
            }
            None => {}
        }
    }
}

pub struct H3ServerReadHalf {
    recv: ServerRecvBody,
    decoder: LpmDecoder,
    current_frame: Bytes,
}

impl H3ServerReadHalf {
    pub fn new(recv: ServerRecvBody) -> Self {
        Self {
            recv,
            decoder: LpmDecoder::new(),
            current_frame: Bytes::new(),
        }
    }

    pub async fn read_next_lpm_frame(&mut self) -> io::Result<Option<Bytes>> {
        loop {
            if let Some(frame) = self.decoder.next_frame()? {
                return Ok(Some(frame));
            }
            match self.recv.recv_chunk().await? {
                Some(chunk) => {
                    if !chunk.is_empty() {
                        self.decoder.push_bytes(chunk);
                    }
                }
                None => return Ok(None),
            }
        }
    }

    async fn next_non_empty_frame(&mut self) -> io::Result<Option<Bytes>> {
        loop {
            if !self.current_frame.is_empty() {
                return Ok(Some(std::mem::take(&mut self.current_frame)));
            }
            match self.read_next_lpm_frame().await? {
                Some(frame) if frame.is_empty() => continue,
                other => return Ok(other),
            }
        }
    }
}

#[async_trait::async_trait]
impl RunReadHalf for H3ServerReadHalf {
    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.current_frame.is_empty() {
                let to_copy = buf.len().min(self.current_frame.len());
                buf[..to_copy].copy_from_slice(&self.current_frame[..to_copy]);
                self.current_frame.advance(to_copy);
                return Ok(to_copy);
            }

            match self.read_next_lpm_frame().await? {
                Some(frame) => {
                    if frame.is_empty() {
                        continue;
                    }
                    self.current_frame = frame;
                }
                None => return Ok(0),
            }
        }
    }

    async fn read_bytes(&mut self, _max_len: usize) -> io::Result<Bytes> {
        Ok(self.next_non_empty_frame().await?.unwrap_or_default())
    }
}

pub struct H3ServerWriteHalf {
    send: ServerSendBody,
    scratch: BytesMut,
}

impl H3ServerWriteHalf {
    pub fn new(send: ServerSendBody) -> Self {
        Self {
            send,
            scratch: BytesMut::with_capacity(TCP_IO_BUFFER_SIZE + 5),
        }
    }
}

#[async_trait::async_trait]
impl RunWriteHalf for H3ServerWriteHalf {
    async fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        self.send
            .send_lpm_payload_with_scratch(&mut self.scratch, buf)
            .await
    }

    async fn write_bytes(&mut self, data: Bytes) -> io::Result<()> {
        self.send
            .send_lpm_payload_with_scratch(&mut self.scratch, &data)
            .await
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        self.send.finish().await
    }
}

pub struct H3ServerRunStream {
    read_half: H3ServerReadHalf,
    write_half: H3ServerWriteHalf,
    info: StreamInfo,
}

impl H3ServerRunStream {
    pub fn new(recv: ServerRecvBody, send: ServerSendBody) -> Self {
        Self {
            read_half: H3ServerReadHalf::new(recv),
            write_half: H3ServerWriteHalf::new(send),
            info: StreamInfo::default(),
        }
    }

    pub async fn handshake(&mut self) -> io::Result<(RunAddr, String, Option<Vec<u8>>)> {
        let frame = self.read_half.read_next_lpm_frame().await?.ok_or_else(|| {
            io::Error::new(
                ErrorKind::UnexpectedEof,
                "EOF before H3 TCP handshake frame",
            )
        })?;
        let (auth, addr, initial_payload) = decode_tcp_handshake_frame(frame)?;
        Ok((addr, auth, initial_payload))
    }
}

#[async_trait::async_trait]
impl RunStream for H3ServerRunStream {
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_info(&self) -> &StreamInfo {
        &self.info
    }

    fn set_info(&mut self, f: &mut dyn FnMut(&mut StreamInfo)) {
        f(&mut self.info)
    }

    fn split(self: Box<Self>) -> (Box<dyn RunReadHalf>, Box<dyn RunWriteHalf>) {
        (Box::new(self.read_half), Box::new(self.write_half))
    }

    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_half.read(buf).await
    }

    async fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        self.write_half.write(buf).await
    }
}

struct ServerUdpWriteState {
    send: ServerSendBody,
    last_dst: Option<(String, u16)>,
}

pub struct H3UdpServerWriteHalf {
    state: Mutex<ServerUdpWriteState>,
}

impl H3UdpServerWriteHalf {
    pub fn new(send: ServerSendBody) -> Self {
        Self {
            state: Mutex::new(ServerUdpWriteState {
                send,
                last_dst: None,
            }),
        }
    }
}

#[async_trait::async_trait]
impl RunUdpWriter for H3UdpServerWriteHalf {
    async fn write(&self, packet: UDPPacket) -> io::Result<()> {
        let mut guard = self.state.lock().await;
        let frame = encode_udp_packet_frame(
            &packet.meta.dst_addr,
            packet.meta.dst_port,
            &mut guard.last_dst,
            &packet.data,
        )?;
        guard.send.send_raw_bytes(frame).await
    }
}

pub struct H3UdpServerReadHalf {
    recv: ServerRecvBody,
    decoder: LpmDecoder,
    expected_auth: String,
    src_endpoint: Option<(String, u16)>,
    last_dst: Option<(String, u16)>,
}

impl H3UdpServerReadHalf {
    pub fn new(recv: ServerRecvBody, expected_auth: String) -> Self {
        Self {
            recv,
            decoder: LpmDecoder::new(),
            expected_auth,
            src_endpoint: None,
            last_dst: None,
        }
    }

    async fn read_next_lpm_frame(&mut self) -> io::Result<Bytes> {
        loop {
            if let Some(frame) = self.decoder.next_frame()? {
                return Ok(frame);
            }
            match self.recv.recv_chunk().await? {
                Some(chunk) => {
                    if !chunk.is_empty() {
                        self.decoder.push_bytes(chunk);
                    }
                }
                None => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "H3 UDP server stream closed",
                    ));
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl RunUdpReader for H3UdpServerReadHalf {
    async fn read(&mut self) -> io::Result<UDPPacket> {
        if self.src_endpoint.is_none() {
            let hs_frame = self.read_next_lpm_frame().await?;
            let (auth, src_host, src_port) = decode_udp_handshake_frame(hs_frame)?;
            if auth != self.expected_auth {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "invalid H3 UDP auth",
                ));
            }
            self.src_endpoint = Some((src_host, src_port));
        }
        let (src_host, src_port) = self.src_endpoint.as_ref().unwrap().clone();
        let pkt_frame = self.read_next_lpm_frame().await?;
        decode_udp_packet_frame(pkt_frame, &mut self.last_dst, &src_host, src_port)
    }
}
