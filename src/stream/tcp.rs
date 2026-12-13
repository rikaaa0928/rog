use crate::consts::TCP_IO_BUFFER_SIZE;
use crate::def::{RunReadHalf, RunStream, RunWriteHalf, StreamInfo};
use bytes::{Bytes, BytesMut};
use std::any::Any;
use std::io::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub struct TcpReadHalf {
    reader: tokio::net::tcp::OwnedReadHalf,
    buf: BytesMut,
}

// TcpStream 实现的写半边
pub struct TcpWriteHalf {
    writer: tokio::net::tcp::OwnedWriteHalf,
}

// TcpStream 的包装
pub struct TcpRunStream {
    inner: TcpStream,
    info: StreamInfo,
}

#[async_trait::async_trait]
impl RunReadHalf for TcpReadHalf {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.reader.read(buf).await
    }

    async fn read_bytes(&mut self, max_len: usize) -> Result<Bytes> {
        if self.buf.capacity() < max_len {
            self.buf.reserve(max_len - self.buf.len());
        }
        let n = self.reader.read_buf(&mut self.buf).await?;
        if n == 0 {
            return Ok(Bytes::new());
        }
        if n < max_len / 2 {
            let copy = Bytes::copy_from_slice(&self.buf[..n]);
            self.buf.clear();
            return Ok(copy);
        }
        Ok(self.buf.split().freeze())
    }
}

#[async_trait::async_trait]
impl RunWriteHalf for TcpWriteHalf {
    async fn write(&mut self, buf: &[u8]) -> Result<()> {
        self.writer.write_all(buf).await
    }

    async fn write_bytes(&mut self, data: Bytes) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.writer.write_all(&data).await
    }

    async fn shutdown(&mut self) -> Result<()> {
        self.writer.shutdown().await
    }
}

impl TcpRunStream {
    pub fn new(stream: TcpStream) -> Self {
        Self {
            inner: stream,
            info: StreamInfo::default(),
        }
    }

    pub fn inner_mut(&mut self) -> &mut TcpStream {
        &mut self.inner
    }
}

#[async_trait::async_trait]
impl RunStream for TcpRunStream {
    fn get_info(&self) -> &StreamInfo {
        &self.info
    }

    fn set_info(&mut self, f: &mut dyn FnMut(&mut StreamInfo)) {
        f(&mut self.info)
    }

    fn split(self: Box<Self>) -> (Box<dyn RunReadHalf>, Box<dyn RunWriteHalf>) {
        let (reader, writer) = self.inner.into_split();
        (
            Box::new(TcpReadHalf {
                reader,
                buf: BytesMut::with_capacity(TCP_IO_BUFFER_SIZE),
            }),
            Box::new(TcpWriteHalf { writer }),
        )
    }

    async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.inner.read(buf).await
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    async fn write(&mut self, buf: &[u8]) -> Result<()> {
        self.inner.write_all(buf).await
    }
}
