use crate::def::{RunConnector, RunStream, RunUdpReader, RunUdpWriter, config};
use crate::stream::tcp::TcpRunStream;
use crate::stream::udp::UdpRunStream;
use crate::util::grpc_transport::{
    TcpSocketOptions, apply_tcp_socket_options, option_duration_secs_opt_public,
};
use log::error;
use std::io::{self, Result};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

const DEFAULT_TCP_CONNECT_TIMEOUT_SECS: u64 = 10;

pub struct TcpRunConnector {
    connect_timeout: Duration,
    tcp_opts: TcpSocketOptions,
    allow_ipv6: bool,
}

impl TcpRunConnector {
    pub fn new(cfg: &config::Connector) -> Self {
        let connect_timeout = option_duration_secs_opt_public(&cfg.options, &["connect_timeout_secs"])
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_TCP_CONNECT_TIMEOUT_SECS));
        let tcp_opts = TcpSocketOptions::from_options_with_defaults(&cfg.options);
        TcpRunConnector {
            connect_timeout,
            tcp_opts,
            allow_ipv6: cfg.ipv6_enabled(),
        }
    }
}

#[async_trait::async_trait]
impl RunConnector for TcpRunConnector {
    async fn connect(&self, addr: String) -> Result<Box<dyn RunStream>> {
        let connect_fut = async {
            if let Ok(sock_addr) = crate::util::parse_socket_addr(&addr) {
                if !self.allow_ipv6 && crate::util::is_true_ipv6_endpoint(&addr) {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        format!("IPv6 destination '{addr}' disabled on connector"),
                    ));
                }
                return TcpStream::connect(sock_addr).await;
            }
            if !self.allow_ipv6 {
                let (host, port) = crate::connector::grpc::parse_address(&addr)?;
                let mut resolved: Vec<std::net::SocketAddr> =
                    tokio::net::lookup_host((host.as_str(), port))
                        .await?
                        .filter(|a| a.is_ipv4())
                        .collect();
                if resolved.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        format!("no IPv4 address resolved for '{addr}'"),
                    ));
                }
                if resolved.len() == 1 {
                    return TcpStream::connect(resolved.pop().unwrap()).await;
                }
                return crate::util::bootstrap::connect_addrs_happy_eyeballs(
                    &resolved,
                    self.connect_timeout,
                )
                .await;
            }
            TcpStream::connect(&addr).await
        };
        let tcp_stream = match timeout(self.connect_timeout, connect_fut).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                error!("Tcp connector failed to connect to {}: {}", addr, e);
                return Err(e);
            }
            Err(_) => {
                let e = io::Error::new(io::ErrorKind::TimedOut, "tcp connect timeout");
                error!("Tcp connector failed to connect to {}: {}", addr, e);
                return Err(e);
            }
        };
        apply_tcp_socket_options(&tcp_stream, &self.tcp_opts);
        let mut stream = TcpRunStream::new(tcp_stream);
        stream.set_info(&mut |x| x.protocol_name = "tcp".to_string());
        Ok(Box::new(stream))
    }

    async fn udp_tunnel(
        &self,
        src_addr: String,
    ) -> Result<Option<(Box<dyn RunUdpReader>, Box<dyn RunUdpWriter>)>> {
        let socket = if self.allow_ipv6 {
            match socket2::Socket::new(
                socket2::Domain::IPV6,
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )
            .and_then(|sock| {
                let _ = sock.set_only_v6(false);
                sock.set_nonblocking(true)?;
                let unspec: std::net::SocketAddr = "[::]:0".parse().unwrap();
                sock.bind(&unspec.into())?;
                UdpSocket::from_std(sock.into())
            }) {
                Ok(s) => s,
                Err(_) => UdpSocket::bind("0.0.0.0:0").await?,
            }
        } else {
            UdpSocket::bind("0.0.0.0:0").await?
        };
        let inner = Arc::new(socket);
        let (reader, writer) = UdpRunStream::new_pair_with_ipv6(inner, src_addr, self.allow_ipv6);
        Ok(Some((Box::new(reader), Box::new(writer))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tcp_connector_rejects_ipv6_exit_when_ipv6_false() {
        let cfg = config::Connector {
            name: "direct_v4".to_string(),
            proto: "tcp".to_string(),
            endpoint: None,
            user: None,
            pw: None,
            dns: None,
            ipv6: Some(false),
            tunnel_ipv6: Some(true),
            options: None,
        };
        let ctor = TcpRunConnector::new(&cfg);
        let err = ctor
            .connect("[::1]:443".to_string())
            .await
            .err()
            .expect("ipv6=false must reject IPv6 TCP target");
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
    }
}
