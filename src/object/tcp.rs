use crate::consts::TCP_IO_BUFFER_SIZE;
use crate::def::RunStream;
use crate::util::RunAddr;
use bytes::Bytes;
use log::debug;
use proxy_observe::ObserveConnection;
use std::io::Result;
use tokio::select;
use tokio_util::sync::CancellationToken;

pub async fn handle_tcp_connection(
    addr: RunAddr,
    cache: Option<Vec<u8>>,
    mut client_stream: Box<dyn RunStream>,
    mut server_stream: Box<dyn RunStream>,
    observe: Option<ObserveConnection>,
) -> Result<()> {
    debug!("Post Handshake successful {:?}", addr);
    if let (Some(c_tcp), Some(s_tcp)) = (
        client_stream
            .as_any_mut()
            .downcast_mut::<crate::stream::tcp::TcpRunStream>(),
        server_stream
            .as_any_mut()
            .downcast_mut::<crate::stream::tcp::TcpRunStream>(),
    ) {
        if let Some(c) = cache {
            use tokio::io::AsyncWriteExt;
            c_tcp.inner_mut().write_all(c.as_slice()).await?;
            if let Some(obs) = &observe {
                obs.add_tx(c.len() as u64);
            }
        }
        return crate::util::ebpf::relay_tcp_streams(c_tcp.inner_mut(), s_tcp.inner_mut(), observe)
            .await;
    }

    let (mut client_r, mut client_w) = client_stream.split();
    let (mut server_r, mut server_w) = server_stream.split();
    let cancel_token = CancellationToken::new();

    if let Some(c) = cache {
        let len = c.len() as u64;
        client_w.write_bytes(Bytes::from(c)).await?;
        if let Some(observe) = &observe {
            observe.add_tx(len);
        }
    }

    debug!("start loop");
    let token_reader = cancel_token.clone();
    let observe_tx = observe.clone();
    let s2c = tokio::spawn(async move {
        let mut cancel_peer = true;
        loop {
            select! {
                chunk = server_r.read_bytes(TCP_IO_BUFFER_SIZE) => {
                    match chunk {
                        Err(e) => {
                            debug!("Reader task s2c error: {:?}", e);
                            break;
                        }
                        Ok(data) if data.is_empty() => {
                            debug!("Reader task s2c: EOF");
                            let _ = client_w.shutdown().await;
                            cancel_peer = false;
                            break;
                        }
                        Ok(data) => {
                            let n = data.len() as u64;
                            if let Err(e) = client_w.write_bytes(data).await {
                                debug!("Reader task s2c: w.write_bytes() error: {:?}", e);
                                break;
                            }
                            if let Some(observe) = &observe_tx {
                                observe.add_tx(n);
                            }
                        }
                    }
                }
                _ = token_reader.cancelled() => {
                    debug!("Reader task s2c interrupted by cancellation.");
                    let _ = client_w.shutdown().await;
                    break;
                }
            }
        }
        debug!("Reader task s2c finished.");
        if cancel_peer {
            token_reader.cancel();
        }
    });

    let token_writer = cancel_token.clone();
    let observe_rx = observe.clone();
    let c2s = tokio::spawn(async move {
        let mut cancel_peer = true;
        loop {
            select! {
                chunk = client_r.read_bytes(TCP_IO_BUFFER_SIZE) => {
                    match chunk {
                        Err(e) => {
                            debug!("Writer task c2s error: {:?}", e);
                            break;
                        }
                        Ok(data) if data.is_empty() => {
                            debug!("Writer task c2s: EOF");
                            let _ = server_w.shutdown().await;
                            cancel_peer = false;
                            break;
                        }
                        Ok(data) => {
                            let n = data.len() as u64;
                            if let Err(e) = server_w.write_bytes(data).await {
                                debug!("Writer task c2s: w.write_bytes() error: {:?}", e);
                                break;
                            }
                            if let Some(observe) = &observe_rx {
                                observe.add_rx(n);
                            }
                        }
                    }
                }
                _ = token_writer.cancelled() => {
                    debug!("Writer task c2s interrupted by cancellation.");
                    let _ = server_w.shutdown().await;
                    break;
                }
            }
        }
        debug!("Writer task c2s finished.");
        if cancel_peer {
            token_writer.cancel();
        }
    });

    if let Err(e) = s2c.await {
        debug!("Reader task s2c panicked or was cancelled: {:?}", e);
    }
    if let Err(e) = c2s.await {
        debug!("Writer task c2s panicked or was cancelled: {:?}", e);
    }
    debug!("end loop");
    Ok(())
}
