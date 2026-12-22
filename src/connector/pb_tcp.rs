use crate::connector::grpc::parse_address;
use crate::def::{RunConnector, RunStream, RunUdpReader, RunUdpWriter, config};
use crate::proto::v1::pb::StreamReq;
use crate::stream::pb_tcp_client::PbTcpClientRunStream;
use crate::stream::pb_tcp_udp_client::{PbTcpUdpClientReader, PbTcpUdpClientWriter};
use crate::util::crypto::encrypt_field;
use crate::util::tcp_frame::*;
use std::io;
use std::sync::Arc;
use tokio::sync::Mutex;

pub struct PbTcpRunConnector {
    cfg: config::Connector,
    tunnel_ipv6: bool,
}

impl PbTcpRunConnector {
    pub fn new(cfg: &config::Connector) -> io::Result<Self> {
        cfg.endpoint.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "pb_tcp connector config is missing 'endpoint'",
            )
        })?;
        Ok(Self {
            cfg: cfg.clone(),
            tunnel_ipv6: cfg.tunnel_ipv6_enabled(),
        })
    }
}

#[async_trait::async_trait]
impl RunConnector for PbTcpRunConnector {
    async fn connect(&self, addr: String) -> io::Result<Box<dyn RunStream>> {
        let (host, port) = parse_address(addr.as_str())?;
        let pw = self.cfg.pw.as_ref().unwrap();

        let stream = crate::util::bootstrap::connect_endpoint(
            self.cfg.endpoint.as_ref().unwrap(),
            &self.cfg.options,
            self.tunnel_ipv6,
        )
        .await?;
        let (reader, mut writer) = stream.into_split();

        write_conn_type(&mut writer, CONN_TYPE_STREAM).await?;

        let auth_req = StreamReq {
            auth: encrypt_field(pw, pw)?,
            dst_addr: Some(encrypt_field(&host, pw)?),
            dst_port: Some(port as u32),
            ..Default::default()
        };
        write_frame(&mut writer, &auth_req).await?;

        let mut stream = PbTcpClientRunStream::new(reader, writer, pw.clone(), port != 443);
        stream.set_info(&mut |x| {
            x.protocol_name = "pb_tcp".to_string();
            x.dst_port = Some(port);
            x.dst_addr = Some(host.to_string());
        });
        Ok(Box::new(stream))
    }

    async fn udp_tunnel(
        &self,
        _src_addr: String,
    ) -> io::Result<Option<(Box<dyn RunUdpReader>, Box<dyn RunUdpWriter>)>> {
        let pw = self.cfg.pw.as_ref().unwrap().clone();

        let stream = crate::util::bootstrap::connect_endpoint(
            self.cfg.endpoint.as_ref().unwrap(),
            &self.cfg.options,
            self.tunnel_ipv6,
        )
        .await?;
        let (reader, mut writer) = stream.into_split();

        write_conn_type(&mut writer, CONN_TYPE_UDP).await?;

        let reader = Arc::new(Mutex::new(reader));
        let writer = Arc::new(Mutex::new(writer));

        Ok(Some((
            Box::new(PbTcpUdpClientReader::new(Arc::clone(&reader), pw.clone()))
                as Box<dyn RunUdpReader>,
            Box::new(PbTcpUdpClientWriter::new(
                Arc::clone(&writer),
                pw.clone(),
                pw,
            )) as Box<dyn RunUdpWriter>,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pb_tcp_separates_tunnel_ipv6_from_exit_ipv6() {
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            while let Ok((_s, _)) = listener.accept().await {}
        });

        // ipv6 = false (exit only), tunnel_ipv6 unset (default true):
        // dialing IPv6 tunnel endpoint [::1]:port must succeed at TCP layer.
        let cfg_exit_v4_tunnel_dual = config::Connector {
            name: "pb".to_string(),
            proto: "pb_tcp".to_string(),
            endpoint: Some(format!("[::1]:{port}")),
            user: None,
            pw: Some("secret".to_string()),
            dns: None,
            ipv6: Some(false),
            tunnel_ipv6: None,
            options: None,
        };
        let ctor_ok = PbTcpRunConnector::new(&cfg_exit_v4_tunnel_dual).unwrap();
        assert!(ctor_ok.tunnel_ipv6);
        assert!(ctor_ok.connect("1.1.1.1:443".to_string()).await.is_ok());

        // ipv6 = true (exit dual), tunnel_ipv6 = false:
        // dialing IPv6 tunnel endpoint [::1]:port must be rejected cleanly.
        let cfg_tunnel_v4_only = config::Connector {
            name: "pb".to_string(),
            proto: "pb_tcp".to_string(),
            endpoint: Some(format!("[::1]:{port}")),
            user: None,
            pw: Some("secret".to_string()),
            dns: None,
            ipv6: Some(true),
            tunnel_ipv6: Some(false),
            options: None,
        };
        let ctor_blocked = PbTcpRunConnector::new(&cfg_tunnel_v4_only).unwrap();
        assert!(!ctor_blocked.tunnel_ipv6);
        let err = ctor_blocked
            .connect("1.1.1.1:443".to_string())
            .await
            .err()
            .expect("tunnel_ipv6=false must reject IPv6 endpoint");
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);

        accept_task.abort();
    }
}
