//! Proxy-node DNS bootstrap uses explicit direct DNS, never the routed DNS service.
use hickory_resolver::{
    config::{NameServerConfig, ResolverConfig},
    name_server::TokioConnectionProvider,
    proto::xfer::Protocol,
};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;

type BootstrapCacheKey = (String, Vec<SocketAddr>, bool);
type BootstrapCacheMap = HashMap<BootstrapCacheKey, (Vec<IpAddr>, Instant)>;

static BOOTSTRAP_DNS_CACHE: OnceLock<Mutex<BootstrapCacheMap>> = OnceLock::new();
const BOOTSTRAP_CACHE_TTL: Duration = Duration::from_secs(60);
const HAPPY_EYEBALLS_STAGGER: Duration = Duration::from_millis(150);

fn dns_cache() -> &'static Mutex<BootstrapCacheMap> {
    BOOTSTRAP_DNS_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn interleave_ips(v6: Vec<IpAddr>, v4: Vec<IpAddr>) -> Vec<IpAddr> {
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    let mut i6 = v6.into_iter();
    let mut i4 = v4.into_iter();
    loop {
        let a = i6.next();
        let b = i4.next();
        match (a, b) {
            (Some(x), Some(y)) => {
                if !out.contains(&x) {
                    out.push(x);
                }
                if !out.contains(&y) {
                    out.push(y);
                }
            }
            (Some(x), None) => {
                if !out.contains(&x) {
                    out.push(x);
                }
            }
            (None, Some(y)) => {
                if !out.contains(&y) {
                    out.push(y);
                }
            }
            (None, None) => break,
        }
    }
    out
}

pub(crate) fn interleave_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut v6 = Vec::new();
    let mut v4 = Vec::new();
    for addr in addrs {
        if addr.is_ipv6() {
            if !v6.contains(&addr) {
                v6.push(addr);
            }
        } else if !v4.contains(&addr) {
            v4.push(addr);
        }
    }
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    let mut i6 = v6.into_iter();
    let mut i4 = v4.into_iter();
    loop {
        match (i6.next(), i4.next()) {
            (Some(a), Some(b)) => {
                out.push(a);
                out.push(b);
            }
            (Some(a), None) => out.push(a),
            (None, Some(b)) => out.push(b),
            (None, None) => break,
        }
    }
    out
}
pub(crate) fn servers(
    options: &Option<HashMap<String, toml::Value>>,
) -> io::Result<Option<Vec<SocketAddr>>> {
    let Some(value) = options.as_ref().and_then(|o| o.get("bootstrap_dns")) else {
        return Ok(None);
    };
    let values = value.as_array().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "bootstrap_dns must be a nonempty server array",
        )
    })?;
    let names = values
        .iter()
        .map(|v| {
            v.as_str().map(str::to_owned).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid bootstrap DNS server")
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let parsed = crate::dns::config::servers(&names)?;
    if parsed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bootstrap_dns must not be empty",
        ));
    }
    Ok(Some(parsed))
}
pub(crate) async fn resolve(
    host: &str,
    port: u16,
    servers: &[SocketAddr],
    allow_ipv6: bool,
) -> io::Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if !allow_ipv6 && ip.is_ipv6() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("IPv6 address '{host}' is disabled by tunnel_ipv6=false"),
            ));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let cache_key = (host.to_ascii_lowercase(), servers.to_vec(), allow_ipv6);
    let mut stale_ips: Option<Vec<IpAddr>> = None;
    if let Ok(guard) = dns_cache().lock()
        && let Some((ips, ts)) = guard.get(&cache_key)
    {
        if ts.elapsed() < BOOTSTRAP_CACHE_TTL {
            return Ok(ips.iter().map(|&ip| SocketAddr::new(ip, port)).collect());
        }
        stale_ips = Some(ips.clone());
    }

    for server in servers {
        let mut cfg = ResolverConfig::new();
        cfg.add_name_server(NameServerConfig {
            socket_addr: *server,
            protocol: Protocol::Udp,
            tls_dns_name: None,
            http_endpoint: None,
            trust_negative_responses: false,
            bind_addr: None,
        });
        let mut builder = hickory_resolver::Resolver::builder_with_config(
            cfg,
            TokioConnectionProvider::default(),
        );
        builder.options_mut().use_hosts_file = hickory_resolver::config::ResolveHosts::Never;
        builder.options_mut().timeout = Duration::from_secs(2);
        builder.options_mut().attempts = 1;
        let resolver = builder.build();
        let ips = if allow_ipv6 {
            let (v4_res, v6_res) =
                tokio::join!(resolver.ipv4_lookup(host), resolver.ipv6_lookup(host));
            let v6: Vec<IpAddr> = v6_res
                .ok()
                .map(|l| l.iter().map(|ip| IpAddr::V6(ip.0)).collect())
                .unwrap_or_default();
            let v4: Vec<IpAddr> = v4_res
                .ok()
                .map(|l| l.iter().map(|ip| IpAddr::V4(ip.0)).collect())
                .unwrap_or_default();
            interleave_ips(v6, v4)
        } else if let Ok(lookup) = resolver.ipv4_lookup(host).await {
            lookup.iter().map(|ip| IpAddr::V4(ip.0)).collect()
        } else {
            Vec::new()
        };
        if !ips.is_empty() {
            if let Ok(mut guard) = dns_cache().lock() {
                guard.insert(cache_key, (ips.clone(), Instant::now()));
            }
            return Ok(ips
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect());
        }
    }

    if let Some(ips) = stale_ips {
        return Ok(ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect());
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "proxy endpoint bootstrap DNS failed",
    ))
}

async fn connect_single_tcp(address: SocketAddr, connect_timeout: Duration) -> io::Result<TcpStream> {
    let stream = timeout(connect_timeout, TcpStream::connect(address))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy endpoint connect timeout"))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

pub(crate) async fn connect_addrs_happy_eyeballs(
    addrs: &[SocketAddr],
    connect_timeout: Duration,
) -> io::Result<TcpStream> {
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no proxy endpoint address",
        ));
    }
    if addrs.len() == 1 {
        return connect_single_tcp(addrs[0], connect_timeout).await;
    }

    let mut join_set = JoinSet::new();
    let mut iter = addrs.iter().copied();
    if let Some(addr) = iter.next() {
        join_set.spawn(connect_single_tcp(addr, connect_timeout));
    }

    let mut last_err = None;
    loop {
        if let Some(next_addr) = iter.next() {
            tokio::select! {
                biased;
                res = join_set.join_next() => {
                    match res {
                        Some(Ok(Ok(stream))) => {
                            join_set.abort_all();
                            return Ok(stream);
                        }
                        Some(Ok(Err(e))) => last_err = Some(e),
                        Some(Err(e)) => last_err = Some(io::Error::other(e.to_string())),
                        None => {}
                    }
                    join_set.spawn(connect_single_tcp(next_addr, connect_timeout));
                }
                _ = tokio::time::sleep(HAPPY_EYEBALLS_STAGGER) => {
                    join_set.spawn(connect_single_tcp(next_addr, connect_timeout));
                }
            }
        } else {
            match join_set.join_next().await {
                Some(Ok(Ok(stream))) => {
                    join_set.abort_all();
                    return Ok(stream);
                }
                Some(Ok(Err(e))) => last_err = Some(e),
                Some(Err(e)) => last_err = Some(io::Error::other(e.to_string())),
                None => break,
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no proxy endpoint address")))
}

pub(crate) async fn connect(
    host: &str,
    port: u16,
    servers: Option<&[SocketAddr]>,
    connect_timeout: Duration,
    allow_ipv6: bool,
) -> io::Result<TcpStream> {
    let addrs = if let Some(servers) = servers {
        resolve(host, port, servers, allow_ipv6).await?
    } else if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if !allow_ipv6 && ip.is_ipv6() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("IPv6 address '{host}' is disabled by tunnel_ipv6=false"),
            ));
        }
        vec![SocketAddr::new(ip, port)]
    } else {
        let mut resolved: Vec<SocketAddr> =
            timeout(connect_timeout, tokio::net::lookup_host((host, port)))
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "proxy endpoint lookup timeout")
                })??
                .collect();
        if !allow_ipv6 {
            resolved.retain(|a| a.is_ipv4());
        } else {
            resolved = interleave_addrs(resolved);
        }
        if resolved.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no usable address resolved for '{host}'"),
            ));
        }
        resolved
    };
    connect_addrs_happy_eyeballs(&addrs, connect_timeout).await
}

pub(crate) async fn connect_endpoint(
    endpoint: &str,
    options: &Option<HashMap<String, toml::Value>>,
    allow_ipv6: bool,
) -> io::Result<TcpStream> {
    let connect_timeout = options
        .as_ref()
        .and_then(|o| o.get("connect_timeout_secs"))
        .and_then(|v| v.as_integer())
        .filter(|&v| v > 0)
        .map(|v| Duration::from_secs(v as u64))
        .unwrap_or(Duration::from_secs(5));
    let tcp_opts = crate::util::grpc_transport::TcpSocketOptions::from_options_with_defaults(
        options,
    );
    let servers = servers(options)?;
    if let Ok(address) = crate::util::parse_socket_addr(endpoint) {
        if !allow_ipv6 && address.is_ipv6() && address.ip().to_canonical().is_ipv6() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("IPv6 tunnel endpoint '{endpoint}' is disabled by tunnel_ipv6=false"),
            ));
        }
        let stream = connect_single_tcp(address, connect_timeout).await?;
        crate::util::grpc_transport::apply_tcp_socket_options(&stream, &tcp_opts);
        return Ok(stream);
    }
    let (host, port) = crate::connector::grpc::parse_address(endpoint)?;
    let stream = timeout(
        connect_timeout + Duration::from_secs(4),
        connect(&host, port, servers.as_deref(), connect_timeout, allow_ipv6),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy endpoint connect timeout"))??;
    crate::util::grpc_transport::apply_tcp_socket_options(&stream, &tcp_opts);
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::{
        op::{Message, MessageType},
        rr::{
            RData, Record, RecordType,
            rdata::{A, AAAA},
        },
    };
    #[tokio::test]
    async fn explicit_direct_dns_resolves_and_connects_without_system_lookup() {
        let dns = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dns_addr = dns.local_addr().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let mut buffer = vec![0; 65535];
            loop {
                let (n, client) = dns.recv_from(&mut buffer).await.unwrap();
                let query = Message::from_vec(&buffer[..n]).unwrap();
                let mut response = Message::new();
                response
                    .set_id(query.id())
                    .set_message_type(MessageType::Response)
                    .set_recursion_available(true)
                    .set_recursion_desired(true)
                    .add_query(query.queries()[0].clone());
                if query.queries()[0].query_type() == RecordType::A {
                    response.add_answer(Record::from_rdata(
                        query.queries()[0].name().clone(),
                        60,
                        RData::A(A("127.0.0.1".parse().unwrap())),
                    ));
                }
                dns.send_to(&response.to_vec().unwrap(), client)
                    .await
                    .unwrap();
            }
        });
        let options = toml::from_str::<HashMap<String, toml::Value>>(&format!(
            "bootstrap_dns=['{dns_addr}']"
        ))
        .unwrap();
        let stream = connect_endpoint(
            &format!("node.bootstrap.example.com:{port}"),
            &Some(options),
            true,
        )
        .await
        .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), listener.local_addr().unwrap());
        task.abort();
    }

    #[tokio::test]
    async fn resolve_queries_aaaa_when_enabled_and_skips_when_disabled() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dns = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dns_addr = dns.local_addr().unwrap();
        let aaaa_hits = Arc::new(AtomicUsize::new(0));
        let aaaa_hits_srv = aaaa_hits.clone();
        let task = tokio::spawn(async move {
            let mut buffer = vec![0; 65535];
            loop {
                let (n, client) = dns.recv_from(&mut buffer).await.unwrap();
                let query = Message::from_vec(&buffer[..n]).unwrap();
                let mut response = Message::new();
                response
                    .set_id(query.id())
                    .set_message_type(MessageType::Response)
                    .set_recursion_available(true)
                    .set_recursion_desired(true)
                    .add_query(query.queries()[0].clone());
                match query.queries()[0].query_type() {
                    RecordType::A => {
                        response.add_answer(Record::from_rdata(
                            query.queries()[0].name().clone(),
                            60,
                            RData::A(A("203.0.113.10".parse().unwrap())),
                        ));
                    }
                    RecordType::AAAA => {
                        aaaa_hits_srv.fetch_add(1, Ordering::Relaxed);
                        response.add_answer(Record::from_rdata(
                            query.queries()[0].name().clone(),
                            60,
                            RData::AAAA(AAAA("2001:db8::10".parse().unwrap())),
                        ));
                    }
                    _ => {}
                }
                dns.send_to(&response.to_vec().unwrap(), client)
                    .await
                    .unwrap();
            }
        });

        let v4_only = resolve("dual.bootstrap.example", 443, &[dns_addr], false)
            .await
            .unwrap();
        assert_eq!(v4_only, vec!["203.0.113.10:443".parse().unwrap()]);
        assert_eq!(aaaa_hits.load(Ordering::Relaxed), 0);

        let dual = resolve("dual.bootstrap.example", 443, &[dns_addr], true)
            .await
            .unwrap();
        assert_eq!(
            dual,
            vec![
                "[2001:db8::10]:443".parse().unwrap(),
                "203.0.113.10:443".parse().unwrap(),
            ]
        );
        assert_eq!(aaaa_hits.load(Ordering::Relaxed), 1);

        let v6_literal_err = resolve("2001:db8::1", 443, &[dns_addr], false)
            .await
            .unwrap_err();
        assert_eq!(v6_literal_err.kind(), io::ErrorKind::AddrNotAvailable);
        task.abort();
    }

    #[tokio::test]
    async fn happy_eyeballs_connect_fails_over_past_unreachable_address() {
        let closed_probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_probe.local_addr().unwrap();
        drop(closed_probe);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_addr = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let started = Instant::now();
        let stream = connect_addrs_happy_eyeballs(&[closed_addr, ok_addr], Duration::from_secs(5))
            .await
            .expect("Happy Eyeballs should connect to ok_addr promptly");
        assert_eq!(stream.peer_addr().unwrap(), ok_addr);
        assert!(started.elapsed() < Duration::from_secs(2));
        accept_task.abort();
    }

    #[test]
    fn invalid_bootstrap_is_rejected() {
        let opts = toml::from_str::<HashMap<String, toml::Value>>("bootstrap_dns=[]").unwrap();
        assert!(servers(&Some(opts)).is_err());
    }
}
