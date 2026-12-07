use crate::def::config::Config;
use crate::object::Object;
use crate::object::config::ObjectConfig;
use log::error;
use proxy_observe::ObserveRegistry;
use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::sync::Arc;
use tokio::{fs, spawn};
use tokio_util::sync::CancellationToken;

mod connector;
mod consts;
pub mod def;
pub mod dns;
mod listener;
mod object;
mod proto;
mod router;
mod stream;
mod test;
mod util;

#[derive(Clone)]
pub struct RunOptions {
    pub config: Config,
    pub observe_registry: ObserveRegistry,
    pub shutdown: CancellationToken,
}

pub fn load_config_str(contents: &str) -> std::io::Result<Config> {
    let mut cfg = toml::from_str::<Config>(contents)
        .map_err(|e| std::io::Error::other(format!("invalid config file: {}", e.message())))?;
    cfg.apply_defaults();
    cfg.validate()?;
    Ok(cfg)
}

pub fn load_config_file(path: impl AsRef<Path>) -> std::io::Result<Config> {
    let contents = std::fs::read_to_string(path)?;
    load_config_str(&contents)
}

pub async fn run(options: RunOptions) -> std::io::Result<()> {
    let mut cfg = options.config;
    cfg.apply_defaults();
    cfg.validate()?;
    let observe_registry = options.observe_registry;
    let shutdown = options.shutdown;

    let dns_table = cfg.dns.as_ref().map(|d| {
        Arc::new(dns::table::IpDomainTable::new(
            d.mapping_capacity,
            d.max_domains_per_ip,
            d.mapping_max_ttl_secs,
        ))
    });
    let resolver = router::resolver::Resolver::new();
    let mut router = router::DefaultRouter::new(
        cfg.router.as_slice(),
        cfg.data.as_ref().unwrap_or(&vec![]).as_slice(),
        resolver,
    )
    .await;
    router.dns_table = dns_table.clone();
    router.ebpf_direct_connectors = cfg.resolve_ebpf_direct_connectors();
    let router = Arc::new(router);

    if let Some(tproxy_listener) = cfg.listener.iter().find(|l| l.proto == "tproxy") {
        let tproxy_opts = listener::tproxy::TproxyOptions::from_listener(tproxy_listener);
        let dns_allows_ebpf = cfg
            .dns
            .as_ref()
            .map(|d| d.ebpf_direct_offload)
            .unwrap_or(true);
        if tproxy_opts.ebpf_direct_offload && dns_allows_ebpf {
            let direct_connectors = cfg.resolve_ebpf_direct_connectors();
            crate::util::ebpf::enable_ebpf_offload(
                router.clone(),
                tproxy_listener.name.clone(),
                tproxy_listener.router.clone(),
                direct_connectors,
                observe_registry.clone(),
                cfg.dns.is_some(),
                shutdown.clone(),
            );
        } else {
            crate::util::ebpf::disable_ebpf_offload();
        }
    }

    let shared_connector_cache: dns::server::ConnectorCache =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));

    // Bind before starting business listeners so failures cannot leave a partial service.
    let dns_server = if let (Some(dns_cfg), Some(table)) = (&cfg.dns, &dns_table) {
        if dns_cfg.suppress_ipv6_ra {
            crate::util::ra_suppress::enable_ra_suppression(
                std::time::Duration::from_secs(dns_cfg.suppress_ipv6_ra_ttl_secs),
                shutdown.clone(),
            );
        } else {
            crate::util::ra_suppress::disable_ra_suppression();
        }
        Some(
            dns::server::DnsServer::bind_with_cache(
                dns_cfg.clone(),
                cfg.clone(),
                router.clone(),
                table.clone(),
                shared_connector_cache.clone(),
            )
            .await?,
        )
    } else {
        None
    };

    spawn(observe_registry.sampler_task());
    if let Some(listen_addr) = proxy_observe::env_listen_addr() {
        let observe_router = dns::observe::router(
            observe_registry.clone(),
            dns_table.clone(),
            proxy_observe::env_token(),
        );
        let token = shutdown.clone();
        spawn(async move {
            if let Err(error) = dns::observe::serve(observe_router, listen_addr, token).await {
                error!("observe server failed: {error}");
            }
        });
    }

    if let Some(rev_server) = cfg.reverse_server.clone() {
        let pw_map: HashMap<String, Option<String>> = cfg
            .connector
            .iter()
            .filter(|c| c.proto == "rev_grpc")
            .map(|c| (c.name.clone(), c.pw.clone()))
            .collect();
        crate::connector::rev_grpc::start_reverse_server(
            rev_server.endpoint,
            pw_map,
            &rev_server.options,
        )
        .await;
    }

    let mut tasks = Vec::new();
    if let Some(server) = dns_server {
        let token = shutdown.clone();
        tasks.push(spawn(server.run(token)));
    }
    let server_id = cfg
        .server_id
        .clone()
        .unwrap_or(uuid::Uuid::new_v4().to_string());
    for listener in cfg.clone().listener {
        let cfg = cfg.clone();
        let router = router.clone();
        let server_id = server_id.clone();
        let connector_cache = shared_connector_cache.clone();
        let observe_registry = observe_registry.clone();
        let shutdown = shutdown.clone();
        tasks.push(spawn(async move {
            let obj_conf = Arc::new(ObjectConfig::build(listener.name.as_str(), &cfg, server_id));
            let obj = Object::new_with_cache(obj_conf, router, connector_cache, observe_registry);
            obj.start_with_shutdown(shutdown).await
        }));
    }

    let mut failure = None;
    if tasks.is_empty() {
        shutdown.cancelled().await;
    } else {
        let mut tasks_stream = futures::stream::FuturesUnordered::from_iter(tasks);
        tokio::select! {
            _ = shutdown.cancelled() => {
                log::info!("Shutdown signal received, waiting for listeners to finish...");
            }
            Some(result) = futures::StreamExt::next(&mut tasks_stream) => {
                error!(
                    "A listener task finished unexpectedly: {:?}, cancelling remaining listeners...",
                    result
                );
                match result {
                    Ok(Err(e)) => failure = Some(e),
                    Err(e) => failure = Some(std::io::Error::other(e)),
                    Ok(Ok(())) if !shutdown.is_cancelled() => failure = Some(std::io::Error::other("listener stopped unexpectedly")),
                    _ => {}
                }
                shutdown.cancel();
            }
        }

        while let Some(res) = futures::StreamExt::next(&mut tasks_stream).await {
            match res {
                Ok(Err(e)) => {
                    error!("listener failed during shutdown: {e}");
                    if failure.is_none() {
                        failure = Some(e);
                    }
                }
                Err(e) => {
                    error!("listener task error during shutdown: {e}");
                    if failure.is_none() {
                        failure = Some(std::io::Error::other(e));
                    }
                }
                _ => {}
            }
        }
    }

    match failure {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

pub async fn run_config_file(path: impl AsRef<Path>) -> std::io::Result<()> {
    let contents = fs::read_to_string(path).await?;
    let cfg = load_config_str(&contents)?;
    let observe_registry = ObserveRegistry::new();
    let shutdown = CancellationToken::new();

    let shutdown_signal = shutdown.clone();
    spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        {
            let mut sigterm =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("Failed to register SIGTERM handler: {}", e);
                        let _ = ctrl_c.await;
                        shutdown_signal.cancel();
                        return;
                    }
                };
            tokio::select! {
                _ = ctrl_c => {
                    log::info!("Received SIGINT (Ctrl-C), initiating shutdown...");
                }
                _ = sigterm.recv() => {
                    log::info!("Received SIGTERM, initiating shutdown...");
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = ctrl_c.await;
            log::info!("Received Ctrl-C, initiating shutdown...");
        }
        shutdown_signal.cancel();
    });

    run(RunOptions {
        config: cfg,
        observe_registry,
        shutdown,
    })
    .await
}

pub async fn run_from_env() -> std::io::Result<()> {
    if env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!("rog {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    if env::var("RUST_LOG").is_err() {
        unsafe {
            env::set_var("RUST_LOG", "info");
        }
    }
    env_logger::init();
    if env::var("ROG_CONFIG").is_err() {
        unsafe {
            env::set_var("ROG_CONFIG", "/etc/rog/config.toml");
        }
    }

    run_config_file(env::var("ROG_CONFIG").unwrap()).await
}

#[cfg(test)]
mod config_validation_tests {
    use super::*;

    fn config_text(protocols: &[&str]) -> String {
        let mut text = "router = []\nconnector = []\n".to_string();
        if protocols.is_empty() {
            text.push_str("listener = []\n");
        }
        for (index, proto) in protocols.iter().enumerate() {
            text.push_str(&format!(
                "\n[[listener]]\nname = \"in_{index}\"\nendpoint = \"0.0.0.0:{}\"\nproto = \"{proto}\"\nrouter = \"main\"\n",
                12345 + index
            ));
        }
        text
    }

    #[test]
    fn config_load_limits_only_tproxy_listeners() {
        for protocols in [vec![], vec!["socks5", "http"], vec!["tproxy", "socks5"]] {
            assert!(load_config_str(&config_text(&protocols)).is_ok());
        }
        let error = load_config_str(&config_text(&["tproxy", "tproxy"])).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("only one tproxy"));
    }

    #[tokio::test]
    async fn run_rejects_multiple_tproxy_before_startup() {
        // Direct deserialization bypasses load_config_str; run must still validate.
        let config = toml::from_str(&config_text(&["tproxy", "tproxy"])).unwrap();
        let error = run(RunOptions {
            config,
            observe_registry: ObserveRegistry::new(),
            shutdown: CancellationToken::new(),
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("only one tproxy"));
    }
}
