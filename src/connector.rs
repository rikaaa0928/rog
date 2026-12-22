use crate::connector::grpc::GrpcRunConnector;
use crate::connector::h3::H3RunConnector;
use crate::connector::pb_tcp::PbTcpRunConnector;
use crate::connector::rev_grpc::RevGrpcRunConnector;
use crate::connector::tcp::TcpRunConnector;
use crate::def::{RunConnector, config};

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::Mutex;

pub(crate) type ConnectorCache = Arc<Mutex<HashMap<String, Arc<Box<dyn RunConnector>>>>>;

pub(crate) mod block;
pub(crate) mod grpc;
pub(crate) mod h3;
pub(crate) mod pb_tcp;
pub(crate) mod rev_grpc;
pub(crate) mod tcp;

pub(crate) async fn get_or_create(
    cache: &ConnectorCache,
    name: &str,
    cfg: &config::Connector,
) -> std::io::Result<Arc<Box<dyn RunConnector>>> {
    get_or_create_with(cache, name, || create(cfg)).await
}

async fn get_or_create_with<F, Fut>(
    cache: &ConnectorCache,
    name: &str,
    create_fn: F,
) -> std::io::Result<Arc<Box<dyn RunConnector>>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = std::io::Result<Box<dyn RunConnector>>>,
{
    if let Some(cached) = cache.lock().await.get(name).cloned() {
        log::debug!("Reusing cached connector: {}", name);
        return Ok(cached);
    }
    log::debug!("Creating new connector: {}", name);
    let fresh = Arc::new(create_fn().await?);
    let mut guard = cache.lock().await;
    Ok(guard.entry(name.to_string()).or_insert(fresh).clone())
}

pub async fn create(cfg: &config::Connector) -> std::io::Result<Box<dyn RunConnector>> {
    match cfg.proto.as_str() {
        "tcp" => {
            let res = TcpRunConnector::new(cfg);
            Ok(Box::new(res))
        }
        "grpc" => {
            let res = GrpcRunConnector::new(cfg).await?;
            Ok(Box::new(res))
        }
        "h3" => {
            let res = H3RunConnector::new(cfg).await?;
            Ok(Box::new(res))
        }
        "rev_grpc" => {
            let res = RevGrpcRunConnector::new(cfg).await?;
            Ok(Box::new(res))
        }
        "pb_tcp" => {
            let res = PbTcpRunConnector::new(cfg)?;
            Ok(Box::new(res))
        }
        "block" => {
            let res = crate::connector::block::BlockRunConnector::new();
            Ok(Box::new(res))
        }
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("connector proto {} not found", cfg.proto.as_str()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn get_or_create_does_not_hold_cache_lock_across_create() {
        let cache: ConnectorCache = Arc::new(Mutex::new(HashMap::new()));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let slow_cache = cache.clone();
        let entered_task = entered.clone();
        let release_task = release.clone();
        let slow_task = tokio::spawn(async move {
            get_or_create_with(&slow_cache, "slow", || async move {
                entered_task.notify_one();
                release_task.notified().await;
                Ok(Box::new(block::BlockRunConnector::new()) as Box<dyn RunConnector>)
            })
            .await
        });

        entered.notified().await;

        let fast_cfg = config::Connector {
            dns: None,
            name: "fast".to_string(),
            proto: "block".to_string(),
            endpoint: None,
            user: None,
            pw: None,
            ipv6: Some(true),
            tunnel_ipv6: Some(true),
            options: None,
        };
        let fast_res = timeout(
            Duration::from_millis(200),
            get_or_create(&cache, "fast", &fast_cfg),
        )
        .await
        .expect("fast connector lookup must not block behind slow connector creation")
        .unwrap();
        assert!(Arc::strong_count(&fast_res) >= 2);

        release.notify_one();
        let slow_res = slow_task.await.unwrap().unwrap();
        assert!(Arc::strong_count(&slow_res) >= 2);
    }
}
