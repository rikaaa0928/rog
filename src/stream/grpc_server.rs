use crate::def::{RunReadHalf, RunStream, RunWriteHalf, StreamInfo};
use crate::proto::v1::pb::{StreamReq, StreamRes};
use crate::util::RunAddr;
use bytes::{Buf, Bytes};
use futures::StreamExt;
use std::any::Any;
use std::io::ErrorKind;
use tokio::sync::mpsc::Sender;
use tonic::{Status, Streaming};

pub struct GrpcServerReadHalf {
    reader: Streaming<StreamReq>,
    cache: Bytes,
}

pub struct GrpcServerWriteHalf {
    writer: Option<Sender<Result<StreamRes, Status>>>,
}

pub struct GrpcServerRunStream {
    reader: Streaming<StreamReq>,
    writer: Option<Sender<Result<StreamRes, Status>>>,
    cache: Bytes,
    info: StreamInfo,
}

async fn read_next_chunk(
    reader: &mut Streaming<StreamReq>,
    cache: &mut Bytes,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    loop {
        if !cache.is_empty() {
            let to_copy = cache.len().min(buf.len());
            buf[..to_copy].copy_from_slice(&cache[..to_copy]);
            cache.advance(to_copy);
            return Ok(to_copy);
        }

        match reader.next().await {
            None => return Ok(0),
            Some(Ok(data)) => {
                let payload = data.payload.unwrap_or_default();
                if payload.is_empty() {
                    continue;
                }
                if payload.len() <= buf.len() {
                    let n = payload.len();
                    buf[..n].copy_from_slice(&payload);
                    return Ok(n);
                }
                let n = buf.len();
                buf.copy_from_slice(&payload[..n]);
                *cache = payload.slice(n..);
                return Ok(n);
            }
            Some(Err(e)) => return Err(std::io::Error::new(ErrorKind::Interrupted, e.to_string())),
        }
    }
}

async fn read_next_bytes(
    reader: &mut Streaming<StreamReq>,
    cache: &mut Bytes,
) -> std::io::Result<Bytes> {
    if !cache.is_empty() {
        return Ok(std::mem::take(cache));
    }
    loop {
        match reader.next().await {
            None => return Ok(Bytes::new()),
            Some(Ok(data)) => {
                let payload = data.payload.unwrap_or_default();
                if payload.is_empty() {
                    continue;
                }
                return Ok(payload);
            }
            Some(Err(e)) => return Err(std::io::Error::new(ErrorKind::Interrupted, e.to_string())),
        }
    }
}

async fn write_payload(
    writer: &Option<Sender<Result<StreamRes, Status>>>,
    payload: Bytes,
) -> std::io::Result<()> {
    if payload.is_empty() {
        return Ok(());
    }
    let tx = writer
        .as_ref()
        .ok_or_else(|| std::io::Error::new(ErrorKind::BrokenPipe, "grpc server stream closed"))?;
    let res = StreamRes { payload };
    tx.send(Ok(res))
        .await
        .map_err(|e| std::io::Error::new(ErrorKind::Interrupted, e.to_string()))
}

#[async_trait::async_trait]
impl RunReadHalf for GrpcServerReadHalf {
    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        read_next_chunk(&mut self.reader, &mut self.cache, buf).await
    }

    async fn read_bytes(&mut self, _max_len: usize) -> std::io::Result<Bytes> {
        read_next_bytes(&mut self.reader, &mut self.cache).await
    }
}

#[async_trait::async_trait]
impl RunWriteHalf for GrpcServerWriteHalf {
    async fn write(&mut self, buf: &[u8]) -> std::io::Result<()> {
        write_payload(&self.writer, Bytes::copy_from_slice(buf)).await
    }

    async fn write_bytes(&mut self, data: Bytes) -> std::io::Result<()> {
        write_payload(&self.writer, data).await
    }

    async fn shutdown(&mut self) -> std::io::Result<()> {
        self.writer.take();
        Ok(())
    }
}

impl GrpcServerRunStream {
    pub fn new(reader: Streaming<StreamReq>, writer: Sender<Result<StreamRes, Status>>) -> Self {
        Self {
            reader,
            writer: Some(writer),
            cache: Bytes::new(),
            info: StreamInfo::default(),
        }
    }

    pub async fn handshake(&mut self) -> std::io::Result<Option<(RunAddr, String)>> {
        match self.reader.next().await {
            Some(Ok(a)) => {
                let pw = a.auth;
                let ra = RunAddr {
                    addr: a.dst_addr.unwrap_or_default(),
                    port: a.dst_port.unwrap_or(0) as u16,
                    udp: false,
                };
                if let Some(initial) = a.payload
                    && !initial.is_empty()
                {
                    self.cache = initial;
                }
                Ok(Some((ra, pw)))
            }
            Some(Err(err)) => Err(std::io::Error::new(ErrorKind::Interrupted, err.to_string())),
            None => Err(std::io::Error::new(ErrorKind::Interrupted, "interrupted")),
        }
    }
}

#[async_trait::async_trait]
impl RunStream for GrpcServerRunStream {
    fn get_info(&self) -> &StreamInfo {
        &self.info
    }

    fn set_info(&mut self, f: &mut dyn FnMut(&mut StreamInfo)) {
        f(&mut self.info)
    }

    fn split(self: Box<Self>) -> (Box<dyn RunReadHalf>, Box<dyn RunWriteHalf>) {
        (
            Box::new(GrpcServerReadHalf {
                reader: self.reader,
                cache: self.cache,
            }),
            Box::new(GrpcServerWriteHalf {
                writer: self.writer,
            }),
        )
    }

    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        read_next_chunk(&mut self.reader, &mut self.cache, buf).await
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    async fn write(&mut self, buf: &[u8]) -> std::io::Result<()> {
        write_payload(&self.writer, Bytes::copy_from_slice(buf)).await
    }
}
