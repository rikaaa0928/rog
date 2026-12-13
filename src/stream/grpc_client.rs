use crate::def::{RunReadHalf, RunStream, RunWriteHalf, StreamInfo};
use crate::proto::v1::pb::{StreamReq, StreamRes};
use bytes::{Buf, Bytes};
use futures::StreamExt;
use std::any::Any;
use std::io::ErrorKind;
use tokio::sync::mpsc::Sender;
use tonic::Streaming;

pub struct GrpcClientReadHalf {
    reader: Streaming<StreamRes>,
    cache: Bytes,
}

pub struct GrpcClientWriteHalf {
    writer: Option<Sender<StreamReq>>,
}

pub struct GrpcClientRunStream {
    reader: Streaming<StreamRes>,
    writer: Option<Sender<StreamReq>>,
    cache: Bytes,
    info: StreamInfo,
}

async fn read_next_chunk(
    reader: &mut Streaming<StreamRes>,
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
                if data.payload.is_empty() {
                    continue;
                }
                if data.payload.len() <= buf.len() {
                    let n = data.payload.len();
                    buf[..n].copy_from_slice(&data.payload);
                    return Ok(n);
                }
                let n = buf.len();
                buf.copy_from_slice(&data.payload[..n]);
                *cache = data.payload.slice(n..);
                return Ok(n);
            }
            Some(Err(e)) => return Err(std::io::Error::new(ErrorKind::Interrupted, e.to_string())),
        }
    }
}

async fn read_next_bytes(
    reader: &mut Streaming<StreamRes>,
    cache: &mut Bytes,
) -> std::io::Result<Bytes> {
    if !cache.is_empty() {
        return Ok(std::mem::take(cache));
    }
    loop {
        match reader.next().await {
            None => return Ok(Bytes::new()),
            Some(Ok(data)) => {
                if data.payload.is_empty() {
                    continue;
                }
                return Ok(data.payload);
            }
            Some(Err(e)) => return Err(std::io::Error::new(ErrorKind::Interrupted, e.to_string())),
        }
    }
}

async fn write_payload(
    writer: &Option<Sender<StreamReq>>,
    payload: Bytes,
) -> std::io::Result<()> {
    if payload.is_empty() {
        return Ok(());
    }
    let tx = writer
        .as_ref()
        .ok_or_else(|| std::io::Error::new(ErrorKind::BrokenPipe, "grpc client stream closed"))?;
    let req = StreamReq {
        payload: Some(payload),
        ..Default::default()
    };
    tx.send(req)
        .await
        .map_err(|e| std::io::Error::new(ErrorKind::Interrupted, e.to_string()))
}

#[async_trait::async_trait]
impl RunReadHalf for GrpcClientReadHalf {
    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        read_next_chunk(&mut self.reader, &mut self.cache, buf).await
    }

    async fn read_bytes(&mut self, _max_len: usize) -> std::io::Result<Bytes> {
        read_next_bytes(&mut self.reader, &mut self.cache).await
    }
}

#[async_trait::async_trait]
impl RunWriteHalf for GrpcClientWriteHalf {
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

impl GrpcClientRunStream {
    pub fn new(reader: Streaming<StreamRes>, writer: Sender<StreamReq>) -> Self {
        Self {
            reader,
            writer: Some(writer),
            cache: Bytes::new(),
            info: StreamInfo::default(),
        }
    }
}

#[async_trait::async_trait]
impl RunStream for GrpcClientRunStream {
    fn get_info(&self) -> &StreamInfo {
        &self.info
    }

    fn set_info(&mut self, f: &mut dyn FnMut(&mut StreamInfo)) {
        f(&mut self.info)
    }

    fn split(self: Box<Self>) -> (Box<dyn RunReadHalf>, Box<dyn RunWriteHalf>) {
        (
            Box::new(GrpcClientReadHalf {
                reader: self.reader,
                cache: self.cache,
            }),
            Box::new(GrpcClientWriteHalf {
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
